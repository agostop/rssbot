use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context};
use hyper::service::{make_service_fn, service_fn};
use hyper::{body::HttpBody, Body, Method, Request, Response, Server, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tbot::Bot;

use crate::commands;
use crate::data::Database;

#[derive(Clone)]
struct GcsStore {
    bucket: String,
    object: String,
    client: reqwest::Client,
    token: Arc<Mutex<Option<CachedToken>>>,
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

struct AppState {
    bot: Bot,
    store: GcsStore,
    db: Arc<Mutex<Database>>,
    persisted: Mutex<PersistedState>,
    operation_lock: Arc<Mutex<()>>,
    webhook_request_lock: Mutex<()>,
    command_activity: Arc<commands::CommandActivity>,
    bot_name: String,
    min_interval: u32,
    max_interval: u32,
    tick_interval: u32,
    cron_token: String,
    webhook_path: Option<String>,
    webhook_port: u16,
    webhook_proxy: reqwest::Client,
}

struct PersistedState {
    body: Vec<u8>,
    generation: Option<u64>,
}

#[derive(Serialize)]
struct TickSummary {
    feeds_due: usize,
    feeds_failed: usize,
    feeds_updated: usize,
    notification_batches_sent: usize,
    notification_batches_failed: usize,
    state_changed: bool,
    skipped_overlap: bool,
    duration_ms: u128,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Deserialize)]
struct MetadataToken {
    access_token: String,
    expires_in: u64,
}

#[derive(Deserialize)]
struct ObjectGeneration {
    generation: String,
}

impl GcsStore {
    fn new(bucket: String, object: String) -> anyhow::Result<Self> {
        if bucket.trim().is_empty() || object.trim().is_empty() {
            bail!("GCS_BUCKET and GCS_OBJECT must not be empty");
        }

        Ok(Self {
            bucket,
            object,
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(20))
                .build()?,
            token: Arc::new(Mutex::new(None)),
        })
    }

    async fn access_token(&self) -> anyhow::Result<String> {
        let mut cached = self.token.lock().await;
        if let Some(token) = cached.as_ref() {
            if token.expires_at > Instant::now() + Duration::from_secs(60) {
                return Ok(token.value.clone());
            }
        }

        let metadata_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        let response = metadata_client
            .get(
                "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token",
            )
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .context("requesting a Cloud Run service-account token")?
            .error_for_status()
            .context("Cloud Run metadata server rejected the token request")?;
        let token: MetadataToken = response
            .json()
            .await
            .context("decoding the Cloud Run service-account token")?;
        if token.access_token.is_empty() {
            bail!("Cloud Run metadata server returned an empty access token");
        }

        let expires_at = Instant::now() + Duration::from_secs(token.expires_in);
        *cached = Some(CachedToken {
            value: token.access_token.clone(),
            expires_at,
        });
        Ok(token.access_token)
    }

    async fn load(&self) -> anyhow::Result<(Vec<u8>, Option<u64>)> {
        let token = self.access_token().await?;
        let url = download_url(&self.bucket, &self.object)?;

        let response = self
            .client
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .context("downloading the Cloud Storage state object")?;
        if response.status() == StatusCode::NOT_FOUND {
            let body = response
                .text()
                .await
                .context("reading the Cloud Storage not-found response")?;
            if body.to_ascii_lowercase().contains("bucket does not exist") {
                bail!("Cloud Storage bucket {} does not exist", self.bucket);
            }
            return Ok((b"[]".to_vec(), None));
        }
        let response = response
            .error_for_status()
            .context("Cloud Storage rejected the state download")?;
        let generation = response
            .headers()
            .get("x-goog-generation")
            .context("Cloud Storage response did not include the object generation")?
            .to_str()
            .context("Cloud Storage returned an invalid object generation")?
            .parse::<u64>()
            .context("Cloud Storage returned an invalid object generation")?;
        let body = response
            .bytes()
            .await
            .context("reading the Cloud Storage state object")?
            .to_vec();
        Ok((body, Some(generation)))
    }

    async fn save(&self, body: Vec<u8>, generation: Option<u64>) -> anyhow::Result<u64> {
        let token = self.access_token().await?;
        let url = upload_url(&self.bucket, &self.object, generation)?;

        let response = self
            .client
            .post(url)
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .context("uploading the Cloud Storage state object")?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            bail!("Cloud Storage state generation changed during this tick");
        }
        let response = response
            .error_for_status()
            .context("Cloud Storage rejected the state upload")?;
        let object: ObjectGeneration = response
            .json()
            .await
            .context("decoding the Cloud Storage upload response")?;
        object
            .generation
            .parse::<u64>()
            .context("Cloud Storage returned an invalid object generation")
    }
}

fn download_url(bucket: &str, object: &str) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse("https://storage.googleapis.com/")?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("could not construct the Cloud Storage object URL"))?;
        segments.extend(["storage", "v1", "b", bucket, "o", object]);
    }
    url.query_pairs_mut().append_pair("alt", "media");
    Ok(url)
}

fn upload_url(
    bucket: &str,
    object: &str,
    generation: Option<u64>,
) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!(
        "https://storage.googleapis.com/upload/storage/v1/b/{bucket}/o"
    ))?;
    url.query_pairs_mut()
        .append_pair("uploadType", "media")
        .append_pair("name", object)
        .append_pair(
            "ifGenerationMatch",
            &generation.unwrap_or(0).to_string(),
        );
    Ok(url)
}

pub async fn serve(
    bot: Bot,
    bucket: String,
    object: String,
    min_interval: u32,
    max_interval: u32,
    tick_interval: u32,
    opt: Arc<crate::Opt>,
    bot_name: String,
    public_url: Option<String>,
    webhook_url: Option<String>,
    cron_token: String,
) -> anyhow::Result<()> {
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".to_owned())
        .parse::<u16>()
        .context("PORT must be a valid TCP port")?;
    if cron_token.is_empty() {
        bail!("RSSBOT_CRON_TOKEN must not be empty");
    }
    let webhook_port = port
        .checked_add(1)
        .context("PORT leaves no available local webhook proxy port")?;
    let webhook_path = match (public_url.as_deref(), webhook_url.as_deref()) {
        (Some(public_url), Some(webhook_url)) => {
            Some(validate_webhook_url(public_url, webhook_url)?)
        }
        (None, Some(_)) => {
            bail!("RSSBOT_PUBLIC_URL is required when RSSBOT_WEBHOOK_URL is set")
        }
        _ => None,
    };
    let store = GcsStore::new(bucket, object)?;
    let (stored_json, generation) = store.load().await?;
    let db = Arc::new(Mutex::new(Database::from_json(&stored_json)?));
    let persisted_body = db.lock().await.to_json()?;
    let state = Arc::new(AppState {
        bot,
        store,
        db: db.clone(),
        persisted: Mutex::new(PersistedState {
            body: persisted_body,
            generation,
        }),
        operation_lock: Arc::new(Mutex::new(())),
        webhook_request_lock: Mutex::new(()),
        command_activity: Arc::new(commands::CommandActivity::default()),
        bot_name: bot_name.clone(),
        min_interval,
        max_interval,
        tick_interval: tick_interval.max(1),
        cron_token,
        webhook_path: webhook_path.clone(),
        webhook_port,
        webhook_proxy: reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()?,
    });

    let webhook_task: Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> =
        if let (Some(webhook_url), Some(webhook_path)) = (webhook_url, webhook_path) {
            let mut event_loop = state.bot.clone().event_loop();
            event_loop.username(bot_name);
            let state_for_persistence = state.clone();
            let persist: commands::CommandPersister = Arc::new(move || {
                let state = state_for_persistence.clone();
                Box::pin(async move {
                    state.commit_database().await?;
                    Ok(())
                })
            });
            commands::register_commands_with_persistence(
                &mut event_loop,
                opt,
                db,
                persist,
                state.operation_lock.clone(),
                state.command_activity.clone(),
            );
            Box::pin(run_telegram_webhook(
                event_loop,
                webhook_url,
                webhook_path,
                webhook_port,
            ))
        } else {
            eprintln!("Telegram webhook disabled; set RSSBOT_WEBHOOK_URL to enable commands");
            Box::pin(async {
                std::future::pending::<()>().await;
                Ok(())
            })
        };

    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    let service = make_service_fn(move |_| {
        let state = state.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |request| {
                handle_request(request, state.clone())
            }))
        }
    });

    eprintln!("Cloud Run HTTP service listening on {address}");
    let server = Server::bind(&address).serve(service);
    tokio::select! {
        result = server => {
            result?;
            Ok(())
        }
        result = webhook_task => result
    }
}

fn validate_webhook_url(public_url: &str, webhook_url: &str) -> anyhow::Result<String> {
    let public = reqwest::Url::parse(public_url)
        .context("RSSBOT_PUBLIC_URL must be an absolute URL")?;
    let webhook = reqwest::Url::parse(webhook_url)
        .context("RSSBOT_WEBHOOK_URL must be an absolute URL")?;
    if public.scheme() != "https"
        || public.host_str().is_none()
        || !public.username().is_empty()
        || public.password().is_some()
        || public.path() != "/"
        || public.query().is_some()
        || public.fragment().is_some()
    {
        bail!("RSSBOT_PUBLIC_URL must be an HTTPS origin URL");
    }
    if webhook.scheme() != "https"
        || webhook.origin() != public.origin()
        || !webhook.username().is_empty()
        || webhook.password().is_some()
        || webhook.query().is_some()
        || webhook.fragment().is_some()
    {
        bail!("RSSBOT_WEBHOOK_URL must use the configured public HTTPS origin");
    }
    let secret = webhook
        .path()
        .strip_prefix("/telegram/")
        .context("RSSBOT_WEBHOOK_URL path must be /telegram/<64-character-hex-secret>")?;
    if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("RSSBOT_WEBHOOK_URL path must contain a 64-character hexadecimal secret");
    }
    Ok(webhook.path().to_owned())
}

async fn run_telegram_webhook(
    event_loop: tbot::EventLoop,
    webhook_url: String,
    webhook_path: String,
    port: u16,
) -> anyhow::Result<()> {
    match event_loop
        .webhook(&webhook_url, port)
        .bind_to(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .accept_updates_on(webhook_path)
        .http()
        .start()
        .await
    {
        Err(error) => Err(error.into()),
        Ok(never) => match never {},
    }
}

async fn handle_request(
    request: Request<Body>,
    state: Arc<AppState>,
) -> Result<Response<Body>, Infallible> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = match (method, path.as_str()) {
        (Method::GET, "/health") => {
            json_response(StatusCode::OK, &serde_json::json!({"status": "ok"}))
        }
        (Method::POST, "/cron/tick") => {
            if !is_authorized_cron(request.headers(), &state.cron_token) {
                json_response(
                    StatusCode::UNAUTHORIZED,
                    &ErrorResponse {
                        error: "unauthorized".to_owned(),
                    },
                )
            } else {
                match tokio::time::timeout(Duration::from_secs(210), run_tick(&state)).await {
                    Ok(Ok(summary)) => {
                        match serde_json::to_string(&summary) {
                            Ok(summary_json) => {
                                eprintln!("Cloud Run tick completed: {summary_json}")
                            }
                            Err(error) => {
                                eprintln!("Could not format tick summary for logs: {error}")
                            }
                        }
                        json_response(StatusCode::OK, &summary)
                    }
                    Ok(Err(error)) => {
                        eprintln!("Cloud Run tick failed: {error:#}");
                        json_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            &ErrorResponse {
                                error: error.to_string(),
                            },
                        )
                    }
                    Err(_) => {
                        eprintln!("Cloud Run tick exceeded the 210-second execution budget");
                        json_response(
                            StatusCode::GATEWAY_TIMEOUT,
                            &ErrorResponse {
                                error: "tick execution exceeded its time budget".to_owned(),
                            },
                        )
                    }
                }
            }
        }
        (Method::POST, path) if state.webhook_path.as_deref() == Some(path) => {
            proxy_webhook(request, &state).await
        }
        _ => json_response(
            StatusCode::NOT_FOUND,
            &ErrorResponse {
                error: "not found".to_owned(),
            },
        ),
    };
    Ok(response)
}

fn is_authorized_cron(headers: &hyper::HeaderMap, token: &str) -> bool {
    headers
        .get("X-RSSBot-Cron-Token")
        .and_then(|value| value.to_str().ok())
        == Some(token)
}

async fn proxy_webhook(request: Request<Body>, state: &AppState) -> Response<Body> {
    if request.uri().query().is_some() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorResponse {
                error: "query parameters are not accepted".to_owned(),
            },
        );
    }
    let _guard = state.webhook_request_lock.lock().await;

    let (parts, mut body) = request.into_parts();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        match chunk {
            Ok(chunk) => {
                if bytes.len().saturating_add(chunk.len()) > 1_048_576 {
                    return json_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        &ErrorResponse {
                            error: "webhook request body is too large".to_owned(),
                        },
                    );
                }
                bytes.extend_from_slice(&chunk);
            }
            Err(error) => {
                eprintln!("Could not read Telegram webhook request: {error}");
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &ErrorResponse {
                        error: "could not read webhook request".to_owned(),
                    },
                );
            }
        }
    }
    let wait_for_command = is_registered_command(&bytes, &state.bot_name);
    let command_sequence = if wait_for_command {
        state.command_activity.completed().await
    } else {
        0
    };

    let Some(webhook_path) = state.webhook_path.as_deref() else {
        return json_response(
            StatusCode::NOT_FOUND,
            &ErrorResponse {
                error: "Telegram webhook is not configured".to_owned(),
            },
        );
    };
    let url = format!("http://127.0.0.1:{}{}", state.webhook_port, webhook_path);
    let response = state
        .webhook_proxy
        .post(url)
        .header(
            reqwest::header::CONTENT_TYPE,
            parts
                .headers
                .get(hyper::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("application/json"),
        )
        .body(bytes)
        .send()
        .await;

    match response {
        Ok(response) => {
            let status = response.status();
            match response.bytes().await {
                Ok(bytes) => {
                    if wait_for_command {
                        if tokio::time::timeout(
                            Duration::from_secs(50),
                            state.command_activity.wait_after(command_sequence),
                        )
                        .await
                        .is_err()
                        {
                            eprintln!("Telegram command handler exceeded its request budget");
                            return json_response(
                                StatusCode::GATEWAY_TIMEOUT,
                                &ErrorResponse {
                                    error: "command handler exceeded its request budget".to_owned(),
                                },
                            );
                        }
                    }
                    let mut proxy_response = Response::new(Body::from(bytes));
                    *proxy_response.status_mut() = StatusCode::from_u16(status.as_u16())
                        .unwrap_or(StatusCode::BAD_GATEWAY);
                    proxy_response
                }
                Err(error) => {
                    eprintln!("Could not read Telegram webhook response: {error}");
                    json_response(
                        StatusCode::BAD_GATEWAY,
                        &ErrorResponse {
                            error: "could not read webhook response".to_owned(),
                        },
                    )
                }
            }
        }
        Err(error) => {
            eprintln!("Could not forward Telegram webhook request: {error}");
            json_response(
                StatusCode::BAD_GATEWAY,
                &ErrorResponse {
                    error: "webhook handler is unavailable".to_owned(),
                },
            )
        }
    }
}

fn is_registered_command(body: &[u8], bot_name: &str) -> bool {
    let Ok(update) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let Some(message) = update
        .get("message")
        .or_else(|| update.get("channel_post"))
    else {
        return false;
    };
    let Some(text) = message.get("text").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(entity) = message
        .get("entities")
        .and_then(serde_json::Value::as_array)
        .and_then(|entities| entities.first())
    else {
        return false;
    };
    if entity.get("type").and_then(serde_json::Value::as_str) != Some("bot_command")
        || entity.get("offset").and_then(serde_json::Value::as_u64) != Some(0)
    {
        return false;
    }

    let Some(token) = text.split_whitespace().next() else {
        return false;
    };
    let Some(token) = token.strip_prefix('/') else {
        return false;
    };
    let command = match token.split_once('@') {
        Some((command, username)) if username == bot_name => command,
        Some(_) => return false,
        None => token,
    };
    matches!(command, "start" | "rss" | "sub" | "unsub" | "export")
}

impl AppState {
    async fn commit_database(&self) -> anyhow::Result<bool> {
        let body = self.db.lock().await.to_json()?;
        let mut persisted = self.persisted.lock().await;
        if body == persisted.body {
            return Ok(false);
        }

        let generation = match self
            .store
            .save(body.clone(), persisted.generation)
            .await
        {
            Ok(generation) => generation,
            Err(save_error) => {
                match self.store.load().await {
                    Ok((latest_body, generation)) => {
                        let latest_db = Database::from_json(&latest_body)?;
                        persisted.body = latest_db.to_json()?;
                        persisted.generation = generation;
                        *self.db.lock().await = latest_db;
                        return Err(save_error.context(
                            "saving state to Cloud Storage failed; in-memory state was refreshed",
                        ));
                    }
                    Err(refresh_error) => {
                        return Err(anyhow!(
                            "saving state failed ({save_error:#}) and reloading state failed ({refresh_error:#})"
                        ));
                    }
                }
            }
        };
        persisted.body = body;
        persisted.generation = Some(generation);
        Ok(true)
    }
}

async fn run_tick(state: &AppState) -> anyhow::Result<TickSummary> {
    let started_at = Instant::now();
    let _guard = state.operation_lock.lock().await;
    let due_feeds = state.db.lock().await.feeds_due_at(
        SystemTime::now(),
        state.min_interval,
        state.max_interval,
        state.tick_interval,
    );
    let feeds_due = due_feeds.len();
    let (pending, feeds_failed) = crate::fetcher::fetch_due_feeds(due_feeds, &state.db).await;
    let feeds_updated = pending.len();

    let mut state_changed = state.commit_database().await?;
    let mut notification_batches_sent = 0;
    let mut notification_batches_failed = 0;
    for update in pending {
        match crate::fetcher::deliver_pending(&state.bot, &state.db, update).await {
            Ok(sent) => notification_batches_sent += sent,
            Err(error) => {
                notification_batches_failed += 1;
                eprintln!("Telegram notification failed: {error}");
            }
        }
    }

    state_changed |= state.commit_database().await?;

    Ok(TickSummary {
        feeds_due,
        feeds_failed,
        feeds_updated,
        notification_batches_sent,
        notification_batches_failed,
        state_changed,
        skipped_overlap: false,
        duration_ms: started_at.elapsed().as_millis(),
    })
}

fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<Body> {
    let (status, body) = match serde_json::to_vec(value) {
        Ok(body) => (status, body),
        Err(error) => {
            eprintln!("Could not serialize HTTP response: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                b"{\"error\":\"response serialization failed\"}".to_vec(),
            )
        }
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_update(text: &str) -> Vec<u8> {
        let command_length = text
            .split_whitespace()
            .next()
            .unwrap()
            .chars()
            .count();
        serde_json::json!({
            "message": {
                "text": text,
                "entities": [{
                    "type": "bot_command",
                    "offset": 0,
                    "length": command_length
                }]
            }
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn download_url_encodes_object_path_and_requests_media() {
        let url = download_url("test-bucket", "feeds/a feed.json").unwrap();

        assert_eq!(
            url.path(),
            "/storage/v1/b/test-bucket/o/feeds%2Fa%20feed.json"
        );
        assert_eq!(
            url.query_pairs().find(|(key, _)| key == "alt").unwrap().1,
            "media"
        );
    }

    #[test]
    fn upload_url_requires_absent_object_when_generation_is_missing() {
        let url = upload_url("test-bucket", "rssbot.json", None).unwrap();
        let query = url.query_pairs().collect::<Vec<_>>();

        assert!(query.iter().any(|(key, value)| {
            key == "ifGenerationMatch" && value == "0"
        }));
        assert!(query
            .iter()
            .any(|(key, value)| key == "name" && value == "rssbot.json"));
    }

    #[test]
    fn upload_url_matches_the_generation_loaded_for_existing_object() {
        let url = upload_url("test-bucket", "rssbot.json", Some(42)).unwrap();
        let generation = url
            .query_pairs()
            .find(|(key, _)| key == "ifGenerationMatch")
            .unwrap()
            .1;

        assert_eq!(generation, "42");
    }

    #[test]
    fn webhook_url_requires_public_origin_and_unpredictable_path() {
        let secret = "a".repeat(64);
        let webhook_url = format!("https://rssbot.example.com/telegram/{secret}");

        assert_eq!(
            validate_webhook_url("https://rssbot.example.com/", &webhook_url).unwrap(),
            format!("/telegram/{secret}")
        );
        assert!(validate_webhook_url("http://rssbot.example.com/", &webhook_url).is_err());
        assert!(validate_webhook_url(
            "https://other.example.com/",
            &webhook_url
        )
        .is_err());
        assert!(validate_webhook_url(
            "https://rssbot.example.com/",
            "https://rssbot.example.com/telegram/short"
        )
        .is_err());
    }

    #[test]
    fn webhook_waits_only_for_commands_this_bot_handles() {
        let update = command_update("/sub https://example.com/feed.xml");

        assert!(is_registered_command(&update, "rssbot"));
        assert!(is_registered_command(
            &command_update("/sub@rssbot https://example.com/feed.xml"),
            "rssbot"
        ));
        assert!(!is_registered_command(
            &command_update("/sub@otherbot https://example.com/feed.xml"),
            "rssbot"
        ));
        assert!(!is_registered_command(
            &command_update("/sub@ https://example.com/feed.xml"),
            "rssbot"
        ));
        assert!(!is_registered_command(
            &command_update("/unknown"),
            "rssbot"
        ));
    }

    #[test]
    fn cron_endpoint_requires_the_configured_token() {
        let mut headers = hyper::HeaderMap::new();
        assert!(!is_authorized_cron(&headers, "secret"));

        headers.insert(
            "X-RSSBot-Cron-Token",
            hyper::header::HeaderValue::from_static("wrong"),
        );
        assert!(!is_authorized_cron(&headers, "secret"));

        headers.insert(
            "X-RSSBot-Cron-Token",
            hyper::header::HeaderValue::from_static("secret"),
        );
        assert!(is_authorized_cron(&headers, "secret"));
    }
}
