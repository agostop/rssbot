use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atomicwrites::{AtomicFile, OverwriteBehavior};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::feed;

#[derive(Error, Debug)]
pub enum DataError {
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error("json error")]
    Json(#[from] serde_json::Error),
}

fn gen_hash<T: Hash>(t: &T) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::default();
    t.hash(&mut hasher);
    hasher.finish()
}

type FeedId = u64;
type SubscriberId = i64;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Feed {
    pub link: String,
    pub title: String,
    pub down_time: Option<SystemTime>,
    pub subscribers: HashSet<SubscriberId, Size64>,
    pub ttl: Option<u32>,
    hash_list: Vec<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Hub {
    pub callback: String,
    pub secret: String,
}

#[derive(Debug)]
pub struct Database {
    path: Option<PathBuf>,
    feeds: HashMap<FeedId, Feed, Size64>,
    subscribers: HashMap<SubscriberId, HashSet<FeedId, Size64>, Size64>,
}

impl Database {
    pub fn create(path: PathBuf) -> Result<Database, DataError> {
        let result = Database {
            path: Some(path),
            feeds: HashMap::with_hasher(Size64::default()),
            subscribers: HashMap::with_hasher(Size64::default()),
        };

        result.save()?;

        Ok(result)
    }

    pub fn open(path: PathBuf) -> Result<Database, DataError> {
        if path.exists() {
            let f = File::open(&path)?;
            let feeds_list: Vec<Feed> = serde_json::from_reader(&f)?;
            Ok(Database::from_feeds(Some(path), feeds_list))
        } else {
            Database::create(path)
        }
    }

    pub fn from_json(json: &[u8]) -> Result<Database, DataError> {
        let feeds_list = serde_json::from_slice(json)?;
        Ok(Database::from_feeds(None, feeds_list))
    }

    fn from_feeds(path: Option<PathBuf>, feeds_list: Vec<Feed>) -> Database {
        let mut feeds = HashMap::with_capacity_and_hasher(feeds_list.len(), Size64::default());
        let mut subscribers: HashMap<SubscriberId, HashSet<FeedId, Size64>, Size64> =
            HashMap::with_hasher(Size64::default());

        for feed in feeds_list {
            let feed_id = gen_hash(&feed.link);
            for subscriber in &feed.subscribers {
                let subscribed_feeds = subscribers.entry(*subscriber).or_default();
                subscribed_feeds.insert(feed_id);
            }
            feeds.insert(feed_id, feed);
        }

        Database {
            path,
            feeds,
            subscribers,
        }
    }

    pub fn to_json(&self) -> Result<Vec<u8>, DataError> {
        let feeds_list: Vec<&Feed> = self.feeds.values().collect();
        Ok(serde_json::to_vec(&feeds_list)?)
    }

    pub fn all_feeds(&self) -> Vec<Feed> {
        self.feeds.values().cloned().collect()
    }

    pub fn feeds_due_at(
        &self,
        now: SystemTime,
        min_interval: u32,
        max_interval: u32,
        tick_interval: u32,
    ) -> Vec<Feed> {
        let now = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let tick_interval = u64::from(tick_interval.max(1));

        self.feeds
            .values()
            .filter(|feed| {
                let interval = feed
                    .ttl
                    .unwrap_or_default()
                    .saturating_mul(60)
                    .max(min_interval)
                    .min(max_interval)
                    .max(1);
                let slots = u64::from(interval)
                    .saturating_add(tick_interval - 1)
                    / tick_interval;
                let current_slot = (now / tick_interval) % slots;
                current_slot == gen_hash(&feed.link) % slots
            })
            .cloned()
            .collect()
    }

    pub fn all_subscribers(&self) -> Vec<SubscriberId> {
        self.subscribers.keys().copied().collect()
    }

    pub fn subscribed_feeds(&self, subscriber: SubscriberId) -> Option<Vec<Feed>> {
        self.subscribers.get(&subscriber).map(|feeds| {
            feeds
                .iter()
                .map(|feed_id| &self.feeds[feed_id])
                .cloned()
                .collect()
        })
    }

    /// Return `None` if feed not found
    pub fn get_or_update_down_time(&mut self, rss_link: &str) -> Option<Duration> {
        let feed_id = gen_hash(&rss_link);
        let feed = self.feeds.get_mut(&feed_id)?;
        let now = SystemTime::now();
        if let Some(t) = feed.down_time {
            Some(now.duration_since(t).unwrap_or_default())
        } else {
            feed.down_time = Some(now);
            Some(Duration::default())
        }
    }

    pub fn reset_down_time(&mut self, rss_link: &str) -> bool {
        let feed_id = gen_hash(&rss_link);
        self.feeds
            .get_mut(&feed_id)
            .map(|feed| {
                feed.down_time = None;
            })
            .is_some()
    }

    pub fn is_subscribed(&self, subscriber: SubscriberId, rss_link: &str) -> bool {
        self.subscribers
            .get(&subscriber)
            .map(|feeds| feeds.contains(&gen_hash(&rss_link)))
            .unwrap_or(false)
    }

    pub fn subscribe(&mut self, subscriber: SubscriberId, rss_link: &str, rss: &feed::Rss) -> bool {
        let feed_id = gen_hash(&rss_link);
        {
            let subscribed_feeds = self.subscribers.entry(subscriber).or_default();
            if !subscribed_feeds.insert(feed_id) {
                return false;
            }
        }
        {
            let feed = self.feeds.entry(feed_id).or_insert_with(|| Feed {
                link: rss_link.to_owned(),
                title: rss.title.to_owned(),
                down_time: None,
                ttl: rss.ttl,
                hash_list: rss.items.iter().map(gen_item_hash).collect(),
                subscribers: HashSet::default(),
            });
            feed.subscribers.insert(subscriber);
        }
        self.save().unwrap_or_default();
        true
    }

    pub fn unsubscribe(&mut self, subscriber: SubscriberId, rss_link: &str) -> Option<Feed> {
        let feed_id = gen_hash(&rss_link);

        let clear_subscriber;
        if let Some(subscribed_feeds) = self.subscribers.get_mut(&subscriber) {
            if subscribed_feeds.remove(&feed_id) {
                clear_subscriber = subscribed_feeds.is_empty();
            } else {
                return None;
            }
        } else {
            return None;
        }
        if clear_subscriber {
            self.subscribers.remove(&subscriber);
        }

        let result;
        let clear_feed;
        if let Some(feed) = self.feeds.get_mut(&feed_id) {
            if feed.subscribers.remove(&subscriber) {
                clear_feed = feed.subscribers.is_empty();
                result = feed.clone();
            } else {
                return None;
            }
        } else {
            return None;
        };
        if clear_feed {
            self.feeds.remove(&feed_id);
        }
        self.save().unwrap_or_default();
        Some(result)
    }

    pub fn delete_subscriber(&mut self, subscriber: SubscriberId) -> bool {
        self.subscribed_feeds(subscriber)
            .map(|feeds| {
                for feed in feeds {
                    let _ = self.unsubscribe(subscriber, &feed.link);
                }
            })
            .is_some()
    }

    pub fn update_subscriber(&mut self, from: SubscriberId, to: SubscriberId) -> bool {
        self.subscribers
            .remove(&from)
            .map(|feeds| {
                for feed_id in &feeds {
                    let feed = self.feeds.get_mut(feed_id).unwrap();
                    feed.subscribers.remove(&from);
                    feed.subscribers.insert(to);
                }
                self.subscribers.insert(to, feeds);
            })
            .is_some()
    }

    /// Update the feed in database, return updates
    pub fn update(&mut self, rss_link: &str, new_feed: feed::Rss) -> Vec<FeedUpdate> {
        let feed_id = gen_hash(&rss_link);
        if !self.feeds.contains_key(&feed_id) {
            return Vec::new();
        }

        self.reset_down_time(rss_link);
        let feed = self.feeds.get_mut(&feed_id).unwrap();

        let mut updates = Vec::new();
        let mut new_items = Vec::new();
        let mut new_hash_list = Vec::new();
        let items_len = new_feed.items.len();
        for item in new_feed.items {
            let hash = gen_item_hash(&item);
            if !feed.hash_list.contains(&hash) {
                new_hash_list.push(hash);
                new_items.push(item);
            }
        }
        if !new_items.is_empty() {
            updates.push(FeedUpdate::Items(new_items));

            let max_size = items_len * 2;
            let mut append: Vec<u64> = feed
                .hash_list
                .iter()
                .take(max_size - new_hash_list.len())
                .cloned()
                .collect();
            new_hash_list.append(&mut append);
            feed.hash_list = new_hash_list;
        }
        if new_feed.title != feed.title {
            updates.push(FeedUpdate::Title(new_feed.title.clone()));
            feed.title = new_feed.title;
        }
        let ttl_changed = feed.ttl != new_feed.ttl;
        feed.ttl = new_feed.ttl;
        if !updates.is_empty() || ttl_changed {
            self.save().unwrap_or_default();
        }
        updates
    }

    pub fn save(&self) -> Result<(), DataError> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        let feeds_list: Vec<&Feed> = self.feeds.values().collect();
        let file = AtomicFile::new(path, OverwriteBehavior::AllowOverwrite);
        file.write(|file| serde_json::to_writer(file, &feeds_list))
            .map_err(|e| match e {
                atomicwrites::Error::Internal(e) => DataError::Io(e),
                atomicwrites::Error::User(e) => {
                    assert!(!e.is_io(), "unreachable code");
                    DataError::Io(e.into())
                }
            })?;
        Ok(())
    }
}

pub enum FeedUpdate {
    Items(Vec<feed::Item>),
    Title(String),
}

fn gen_item_hash(item: &feed::Item) -> u64 {
    item.id.as_ref().map(|id| gen_hash(&id)).unwrap_or_else(|| {
        let title = item.title.as_deref().unwrap_or_default();
        let link = item.link.as_deref().unwrap_or_default();
        gen_hash(&format!("{}{}", title, link))
    })
}

pub type Size64 = BuildHasherDefault<Size64Hasher>;

/// A specialized hasher for u64 and i64
///
/// WARNING: Do not use it for user-controlled input
#[derive(Default)]
pub struct Size64Hasher {
    finished: bool,
    value: u64,
}

impl Hasher for Size64Hasher {
    fn finish(&self) -> u64 {
        self.value
    }

    fn write(&mut self, _bytes: &[u8]) {
        panic!("only support u64 and i64");
    }

    fn write_u64(&mut self, i: u64) {
        assert!(
            !self.finished,
            "this is a special hasher, do not write twice"
        );
        self.value = i;
        self.finished = true;
    }

    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn size64hasher() {
        let mut h = Size64Hasher::default();
        h.write_i64(-42);
        assert_eq!(h.finish(), -42i64 as u64);
    }

    #[test]
    #[should_panic(expected = "this is a special hasher, do not write twice")]
    fn size64hasher_write_twice() {
        let mut h = Size64Hasher::default();
        h.write_u64(42);
        h.write_u64(42);
    }

    #[test]
    fn in_memory_database_round_trips_json() {
        let mut db = Database::from_json(b"[]").unwrap();
        let rss = feed::Rss {
            title: "Example".to_owned(),
            ..feed::Rss::default()
        };
        assert!(db.subscribe(123, "https://example.com/feed.xml", &rss));

        let reopened = Database::from_json(&db.to_json().unwrap()).unwrap();
        assert!(reopened.is_subscribed(123, "https://example.com/feed.xml"));
        assert_eq!(reopened.all_feeds().len(), 1);
    }

    #[test]
    fn update_only_emits_items_that_have_not_been_seen() {
        let mut db = Database::from_json(b"[]").unwrap();
        let original = feed::Rss {
            title: "Example".to_owned(),
            items: vec![feed::Item {
                id: Some("item-1".to_owned()),
                title: Some("First".to_owned()),
                link: Some("https://example.com/1".to_owned()),
            }],
            ..feed::Rss::default()
        };
        let link = "https://example.com/feed.xml";
        assert!(db.subscribe(123, link, &original));

        assert!(db.update(link, original.clone()).is_empty());

        let with_new_item = feed::Rss {
            items: vec![
                original.items[0].clone(),
                feed::Item {
                    id: Some("item-2".to_owned()),
                    title: Some("Second".to_owned()),
                    link: Some("https://example.com/2".to_owned()),
                },
            ],
            ..original
        };
        let updates = db.update(link, with_new_item.clone());
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            FeedUpdate::Items(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].id.as_deref(), Some("item-2"));
            }
            FeedUpdate::Title(_) => panic!("expected an item update"),
        }
        assert!(db.update(link, with_new_item).is_empty());
    }

    #[test]
    fn update_persists_title_and_ttl_changes_without_new_items() {
        let mut db = Database::from_json(b"[]").unwrap();
        let original = feed::Rss {
            title: "Old title".to_owned(),
            ttl: Some(10),
            ..feed::Rss::default()
        };
        let link = "https://example.com/feed.xml";
        assert!(db.subscribe(123, link, &original));
        let original_json = db.to_json().unwrap();

        let changed = feed::Rss {
            title: "New title".to_owned(),
            ttl: Some(20),
            ..original
        };
        let updates = db.update(link, changed);

        assert_eq!(updates.len(), 1);
        assert!(matches!(
            &updates[0],
            FeedUpdate::Title(title) if title == "New title"
        ));
        assert_ne!(db.to_json().unwrap(), original_json);
    }

    #[test]
    fn due_feed_slots_are_stable_across_ticks() {
        let mut db = Database::from_json(b"[]").unwrap();
        let rss = feed::Rss {
            title: "Example".to_owned(),
            ttl: Some(30),
            ..feed::Rss::default()
        };
        let link = "https://example.com/feed.xml";
        assert!(db.subscribe(123, link, &rss));

        let slots = 6;
        let due_slot = gen_hash(&link) % slots;
        let due_at = UNIX_EPOCH + Duration::from_secs(due_slot * 300);
        assert_eq!(db.feeds_due_at(due_at, 300, 43_200, 300).len(), 1);

        let next_slot = (due_slot + 1) % slots;
        let not_due_at = UNIX_EPOCH + Duration::from_secs(next_slot * 300);
        assert!(db
            .feeds_due_at(not_due_at, 300, 43_200, 300)
            .is_empty());
    }

    #[test]
    fn feeds_without_ttl_are_due_every_scheduler_tick() {
        let mut db = Database::from_json(b"[]").unwrap();
        let rss = feed::Rss {
            title: "Example".to_owned(),
            ..feed::Rss::default()
        };
        assert!(db.subscribe(123, "https://example.com/feed.xml", &rss));

        for tick in 0..10 {
            let now = UNIX_EPOCH + Duration::from_secs(tick * 300);
            assert_eq!(db.feeds_due_at(now, 300, 43_200, 300).len(), 1);
        }
    }

    #[test]
    #[should_panic(expected = "only support u64 and i64")]
    fn size64hasher_other_types() {
        let mut h = Size64Hasher::default();
        h.write_u8(0);
    }
}
