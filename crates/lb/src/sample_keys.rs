//! The page of keys the checks sample from: live entities of any
//! writer, read from the reference once a day.

use std::{
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use crate::chain::{
    ChainReader,
    reader::{PAGE_LIMIT, Query},
    records::EntityKey,
};

/// How often the page of keys to sample from is read again. A page
/// read costs the reference as much as a sample, a page goes stale
/// only as its entities expire, which the pick already skips, and a
/// hundred keys hold long-lived records enough for a day.
const KEY_PAGE_INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// A key on the page, with the heights of its entity's creation and
/// last write, and its expiry.
pub struct SampleKey {
    pub key: EntityKey,
    pub created_at: u64,
    pub updated_at: u64,
    pub expires_at: u64,
}

/// The keys to sample from and when the page was read; `read_at` is
/// `None` before the first read.
#[derive(Default)]
struct Page {
    keys: Vec<SampleKey>,
    read_at: Option<Instant>,
}

/// The page of live entities read from the reference, and when it was
/// read.
pub struct SampleKeys {
    /// Never held across a read of the reference.
    page: Mutex<Page>,
    /// Held for a whole load, the read of the reference included, so
    /// checks that start together read the page once.
    loading: tokio::sync::Mutex<()>,
    /// How long a page is kept before it is read again: a day, unless
    /// a test shortens it.
    interval: Duration,
}

impl Default for SampleKeys {
    fn default() -> Self {
        Self::new(KEY_PAGE_INTERVAL)
    }
}

impl SampleKeys {
    /// A page read again every `interval` instead of daily. For tests,
    /// which cannot wait a day.
    pub fn new(interval: Duration) -> Self {
        Self {
            page: Mutex::new(Page::default()),
            loading: tokio::sync::Mutex::new(()),
            interval,
        }
    }

    fn page(&self) -> MutexGuard<'_, Page> {
        self.page.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a page has been read yet.
    pub fn loaded(&self) -> bool {
        self.page().read_at.is_some()
    }

    /// Reads one page of entities alive past `height`, from a random
    /// start in key order, and keeps their
    /// keys with their creation, last-write and expiry heights, at the
    /// first call, once the page is `interval` old, and once no key on
    /// it lives past `until`, the bound the caller's pick uses. A read
    /// that fails keeps the page as it was and is tried again at the
    /// next call.
    pub async fn load_if_due(&self, reader: &impl ChainReader, height: u64, until: u64) {
        // A caller that waited here finds the page read and not due.
        let _loading = self.loading.lock().await;
        let due = {
            let page = self.page();
            // A page of short-lived entities has none left long before
            // the day is over, and the chain has others by then. A key
            // expiring by `until` can never be picked again, so it does
            // not count.
            let none_left = !page.keys.iter().any(|key| key.expires_at > until);
            none_left || page.read_at.is_none_or(|at| at.elapsed() >= self.interval)
        };
        if !due {
            return;
        }
        // The page starts at a random point of the key space, so it
        // differs from one read to the next and a provider cannot
        // learn which entities are sampled. Keys are hashes, so every
        // live entity is as likely to be on it as any other.
        let start = EntityKey::from(rand::random::<[u8; 32]>());
        let mut page = reader
            .query(&Query::live_by_key(height).key_after(start))
            .await;
        // Not full: few keys follow the start, as on a chain with few
        // entities. The page from the lowest key is taken instead,
        // which on such a chain holds them all.
        if page
            .as_ref()
            .is_ok_and(|page| (page.entities.len() as u64) < PAGE_LIMIT)
        {
            page = reader.query(&Query::live_by_key(height)).await;
        }
        match page {
            Ok(page) => {
                let keys: Vec<SampleKey> = page
                    .entities
                    .iter()
                    .map(|entity| SampleKey {
                        key: entity.key,
                        created_at: entity.created_at,
                        updated_at: entity.updated_at,
                        expires_at: entity.expires_at,
                    })
                    .collect();
                tracing::info!(
                    keys = keys.len(),
                    height,
                    last_expiry = keys.iter().map(|key| key.expires_at).max(),
                    "the page of live entities was read"
                );
                *self.page() = Page {
                    keys,
                    read_at: Some(Instant::now()),
                };
            }
            Err(error) => {
                tracing::warn!(%error, "the page of live entities could not be read");
            }
        }
    }

    /// The keys on the page, in the order the node returned them.
    pub fn keys(&self) -> Vec<EntityKey> {
        self.page().keys.iter().map(|key| key.key).collect()
    }

    /// One key at random among those on the page that `keep` accepts.
    pub fn pick(&self, keep: impl Fn(&SampleKey) -> bool) -> Option<EntityKey> {
        let page = self.page();
        let kept: Vec<EntityKey> = page
            .keys
            .iter()
            .filter(|key| keep(key))
            .map(|key| key.key)
            .collect();
        if kept.is_empty() {
            return None;
        }
        Some(kept[rand::random_range(0..kept.len())])
    }
}
