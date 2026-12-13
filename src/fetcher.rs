use std::sync::Arc;

use tbot::{types::parameters, Bot};
use tokio::{
    self,
    sync::{Mutex, Semaphore},
    time::{self, Duration},
};

use crate::client::pull_feed;
use crate::data::{Database, Feed, FeedUpdate};
use crate::messages::{format_large_msg, Escape};

pub struct PendingUpdate {
    pub feed: Feed,
    pub updates: Vec<FeedUpdate>,
}

pub async fn fetch_due_feeds(
    feeds: Vec<Feed>,
    db: &Mutex<Database>,
) -> (Vec<PendingUpdate>, usize) {
    let semaphore = Arc::new(Semaphore::new(8));
    let mut tasks = tokio::task::JoinSet::new();

    for feed in feeds {
        let semaphore = semaphore.clone();
        tasks.spawn(async move {
            let result = match semaphore.acquire_owned().await {
                Ok(_permit) => {
                    match time::timeout(Duration::from_secs(12), pull_feed(&feed.link)).await {
                        Ok(Ok(new_feed)) => Ok(new_feed),
                        Ok(Err(error)) => Err(error.to_user_friendly()),
                        Err(_) => Err("feed request timed out".to_owned()),
                    }
                },
                Err(error) => Err(format!("feed semaphore failed: {error}")),
            };
            (feed, result)
        });
    }

    let mut pending = Vec::new();
    let mut failed = 0;
    while let Some(result) = tasks.join_next().await {
        let (feed, new_feed) = match result {
            Ok(result) => result,
            Err(error) => {
                failed += 1;
                eprintln!("RSS fetch task failed: {error}");
                continue;
            }
        };
        match new_feed {
            Ok(new_feed) => {
                let updates = db.lock().await.update(&feed.link, new_feed);
                if !updates.is_empty() {
                    pending.push(PendingUpdate { feed, updates });
                }
            }
            Err(error) => {
                failed += 1;
                eprintln!("RSS fetch failed for {}: {error}", feed.link);
            }
        }
    }

    (pending, failed)
}

pub async fn deliver_pending(
    bot: &Bot,
    db: &Arc<Mutex<Database>>,
    pending: PendingUpdate,
) -> Result<usize, tbot::errors::MethodCall> {
    let mut sent = 0;
    for update in pending.updates {
        match update {
            FeedUpdate::Items(items) => {
                let msgs = format_large_msg(
                    format!("<b>{}</b>", Escape(&pending.feed.title)),
                    &items,
                    |item| {
                        let title = item.title.as_deref().unwrap_or(&pending.feed.title);
                        let link = item.link.as_deref().unwrap_or(&pending.feed.link);
                        format!("<a href=\"{}\">{}</a>", Escape(link), Escape(title))
                    },
                );
                for msg in msgs {
                    push_updates(
                        bot,
                        db,
                        pending.feed.subscribers.iter().copied(),
                        parameters::Text::with_html(&msg),
                    )
                    .await?;
                    sent += 1;
                }
            }
            FeedUpdate::Title(new_title) => {
                let msg = tr!(
                    "feed_renamed",
                    link = Escape(&pending.feed.link),
                    title = Escape(&pending.feed.title),
                    new_title = Escape(&new_title)
                );
                push_updates(
                    bot,
                    db,
                    pending.feed.subscribers.iter().copied(),
                    parameters::Text::with_html(&msg),
                )
                .await?;
                sent += 1;
            }
        }
    }
    Ok(sent)
}

async fn push_updates<I: IntoIterator<Item = i64>>(
    bot: &Bot,
    db: &Arc<Mutex<Database>>,
    subscribers: I,
    msg: parameters::Text,
) -> Result<(), tbot::errors::MethodCall> {
    use tbot::errors::MethodCall;
    for mut subscriber in subscribers {
        'retry: for _ in 0..3 {
            match bot
                .send_message(tbot::types::chat::Id(subscriber), msg.clone())
                .is_web_page_preview_disabled(true)
                .call()
                .await
            {
                Err(MethodCall::RequestError { description, .. })
                    if chat_is_unavailable(&description) =>
                {
                    db.lock().await.delete_subscriber(subscriber);
                }
                Err(MethodCall::RequestError {
                    migrate_to_chat_id: Some(new_chat_id),
                    ..
                }) => {
                    db.lock().await.update_subscriber(subscriber, new_chat_id.0);
                    subscriber = new_chat_id.0;
                    continue 'retry;
                }
                Err(MethodCall::RequestError {
                    retry_after: Some(delay),
                    ..
                }) => {
                    time::sleep(Duration::from_secs(delay)).await;
                    continue 'retry;
                }
                other => {
                    other?;
                }
            }
            break 'retry;
        }
    }
    Ok(())
}

pub fn chat_is_unavailable(s: &str) -> bool {
    s.contains("Forbidden")
        || s.contains("chat not found")
        || s.contains("have no rights")
        || s.contains("need administrator rights")
}
