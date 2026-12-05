use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context};
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Method, Request, Response, Server, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tbot::Bot;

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
    min_interval: u32,
    max_interval: u32,
    tick_interval: u32,
    tick_lock: Mutex<()>,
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
) -> anyhow::Result<()> {
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".to_owned())
        .parse::<u16>()
        .context("PORT must be a valid TCP port")?;
    let state = Arc::new(AppState {
        bot,
        store: GcsStore::new(bucket, object)?,
        min_interval,
        max_interval,
        tick_interval: tick_interval.max(1),
        tick_lock: Mutex::new(()),
    });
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
    Server::bind(&address).serve(service).await?;
    Ok(())
}

async fn handle_request(
    request: Request<Body>,
    state: Arc<AppState>,
) -> Result<Response<Body>, Infallible> {
    let response = match (request.method(), request.uri().path()) {
        (&Method::GET, "/health") => {
            json_response(StatusCode::OK, &serde_json::json!({"status": "ok"}))
        }
        (&Method::POST, "/cron/tick") => {
            match tokio::time::timeout(Duration::from_secs(210), run_tick(&state)).await {
                Ok(Ok(summary)) => {
                    match serde_json::to_string(&summary) {
                        Ok(summary_json) => eprintln!("Cloud Run tick completed: {summary_json}"),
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
        _ => json_response(
            StatusCode::NOT_FOUND,
            &ErrorResponse {
                error: "not found".to_owned(),
            },
        ),
    };
    Ok(response)
}

async fn run_tick(state: &AppState) -> anyhow::Result<TickSummary> {
    let started_at = Instant::now();
    let _guard = match state.tick_lock.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            return Ok(TickSummary {
                feeds_due: 0,
                feeds_failed: 0,
                feeds_updated: 0,
                notification_batches_sent: 0,
                notification_batches_failed: 0,
                state_changed: false,
                skipped_overlap: true,
                duration_ms: started_at.elapsed().as_millis(),
            });
        }
    };

    let (stored_json, generation) = state.store.load().await?;
    let db = Arc::new(Mutex::new(Database::from_json(&stored_json)?));
    let initial_state = db.lock().await.to_json()?;
    let due_feeds = db.lock().await.feeds_due_at(
        SystemTime::now(),
        state.min_interval,
        state.max_interval,
        state.tick_interval,
    );
    let feeds_due = due_feeds.len();
    let (pending, feeds_failed) = crate::fetcher::fetch_due_feeds(due_feeds, &db).await;
    let feeds_updated = pending.len();

    let updated_state = db.lock().await.to_json()?;
    let state_changed = updated_state != initial_state;
    let mut generation = generation;
    if state_changed {
        generation = Some(
            state
                .store
                .save(updated_state.clone(), generation)
                .await?,
        );
    }

    let state_before_delivery = updated_state;
    let mut notification_batches_sent = 0;
    let mut notification_batches_failed = 0;
    for update in pending {
        match crate::fetcher::deliver_pending(&state.bot, &db, update).await {
            Ok(sent) => notification_batches_sent += sent,
            Err(error) => {
                notification_batches_failed += 1;
                eprintln!("Telegram notification failed: {error}");
            }
        }
    }

    let state_after_delivery = db.lock().await.to_json()?;
    if state_after_delivery != state_before_delivery {
        let generation = generation.context(
            "subscriber state changed after delivery without a committed GCS generation",
        )?;
        state
            .store
            .save(state_after_delivery, Some(generation))
            .await?;
    }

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
}
