//! The relay check: timed reads, which tell a node from a provider that
//! forwards requests to a public endpoint. A node answers an entity read
//! from its own state; a relay's answer waits on the endpoint it
//! forwards to.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use alloy_primitives::hex;
use tokio::sync::watch;

use crate::{
    chain::{
        reader::{ReadError, Reader},
        records::EntityKey,
    },
    config::{self, TIMED_READ_TIMEOUT},
    denylist::contains_ignore_case,
    integrity::RESPONSE_CAP,
    pool::{Pool, Provider},
    sample_keys::SampleKeys,
};

/// The keys of the timed reads under way, each with the provider it was
/// sent to. A key is in flight at one provider at most, so a key seen
/// again names one provider.
#[derive(Debug, Default)]
pub struct InFlight {
    reads: Mutex<HashMap<EntityKey, Arc<Provider>>>,
}

impl InFlight {
    fn reads(&self) -> MutexGuard<'_, HashMap<EntityKey, Arc<Provider>>> {
        self.reads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A key from the page for a timed read at `provider`, one not in
    /// flight already; `None` when the page has no such key.
    pub fn claim(self: &Arc<Self>, keys: &SampleKeys, provider: Arc<Provider>) -> Option<Claim> {
        // Picked and taken under one lock, so two claims at once never
        // get the same key.
        let mut reads = self.reads();
        let key = keys.pick(|sample| !reads.contains_key(&sample.key))?;
        reads.insert(key, provider.clone());
        Some(Claim {
            in_flight: self.clone(),
            key,
            provider,
        })
    }

    /// Whether a timed read of `key` is under way.
    pub fn contains(&self, key: &EntityKey) -> bool {
        self.reads().contains_key(key)
    }

    /// The provider whose timed read a request body names, if any: the
    /// body asks for an entity and holds a key in flight. A provider
    /// that sends its timed read on to this LB sends such a body.
    pub fn provider_named_in(&self, body: &[u8]) -> Option<Arc<Provider>> {
        // Most requests end at one of these two checks: no timed read
        // is under way, or the body is no entity read.
        if self.reads().is_empty() || !contains_ignore_case(body, ENTITY_READ) {
            return None;
        }
        // Copied out, so the lock is not held over the search: a large
        // body takes a while, and every request waits on this lock.
        let reads: Vec<(EntityKey, Arc<Provider>)> = self
            .reads()
            .iter()
            .map(|(key, provider)| (*key, provider.clone()))
            .collect();
        // The body is searched as bytes and not parsed, so a key is
        // found in a batch, in any spacing, in either case, and with
        // or without its `0x`.
        reads
            .into_iter()
            .find(|(key, _)| {
                let mut digits = [0u8; 64];
                hex::encode_to_slice(key, &mut digits).expect("64 digits for 32 bytes");
                contains_ignore_case(body, &digits)
            })
            .map(|(_, provider)| provider)
    }
}

/// The method of a timed read, as it is looked for in a request body.
const ENTITY_READ: &[u8] = b"arkiv_getentity";

/// A key in flight at one provider. Dropping it takes the key out of
/// flight, however the read ended, a cancelled read included.
pub struct Claim {
    in_flight: Arc<InFlight>,
    key: EntityKey,
    provider: Arc<Provider>,
}

impl Claim {
    pub fn key(&self) -> EntityKey {
        self.key
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.in_flight.reads().remove(&self.key);
    }
}

/// Reads the claimed key from its provider and says how long the answer
/// took; `None` when the provider did not answer. The key leaves flight
/// when the read ends.
pub async fn timed_read(client: &reqwest::Client, claim: Claim) -> Option<Duration> {
    let reader = Reader::new(
        client.clone(),
        claim.provider.url.clone(),
        None,
        TIMED_READ_TIMEOUT,
    )
    .with_response_cap(RESPONSE_CAP);
    let started = Instant::now();
    let result = reader.entity(claim.key).await;
    let took = started.elapsed();
    let time = match result {
        Ok(_) => Some(took),
        Err(error) => {
            tracing::debug!(
                provider = %claim.provider.id,
                %error,
                "relay check: a timed read failed"
            );
            match error {
                // An answer that would come later still is a slow
                // answer, so a provider cannot stay unjudged by never
                // answering in time.
                ReadError::Transport(error) if error.is_timeout() => Some(TIMED_READ_TIMEOUT),
                // Nothing answered, or the tunnel did in place of the
                // node.
                ReadError::Transport(_) | ReadError::Status(_) => None,
                // Any answer counts by its time: whether it is right is
                // for the integrity check to say.
                ReadError::Rpc { .. } | ReadError::Unexpected(_) | ReadError::TooLarge { .. } => {
                    Some(took)
                }
            }
        }
    };
    if let Some(time) = time {
        tracing::debug!(
            provider = %claim.provider.id,
            time_ms = time.as_millis() as u64,
            "relay check: a timed read is counted"
        );
    }
    time
}

/// One provider's burst on demand: what the marketplace agent holds to
/// time a newcomer at its admission.
pub trait RelayCheck: Send + Sync {
    /// Boxed for the reason `IntegrityCheck::check` is.
    fn burst(&self, provider: Arc<Provider>) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl RelayCheck for RelayChecker {
    fn burst(&self, provider: Arc<Provider>) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(RelayChecker::burst(self, provider))
    }
}

/// How often the task looks for providers whose timed read is due.
const TICK: Duration = Duration::from_millis(200);

/// The relay check's task: a timed read to every healthy provider, each
/// on its own schedule.
pub struct RelayChecker {
    pool: Arc<Pool>,
    /// The client the Proxy and the probes use, so a timed read goes
    /// over a connection that is already open, as a client's read does.
    client: reqwest::Client,
    keys: Arc<SampleKeys>,
    in_flight: Arc<InFlight>,
    config: config::RelayCheck,
}

impl RelayChecker {
    pub fn new(
        pool: Arc<Pool>,
        client: reqwest::Client,
        keys: Arc<SampleKeys>,
        in_flight: Arc<InFlight>,
        config: config::RelayCheck,
    ) -> Self {
        Self {
            pool,
            client,
            keys,
            in_flight,
            config,
        }
    }

    /// Timed reads until shutdown.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(TICK);
        let mut schedule = Schedule::new(self.config.interval);
        let mut started = false;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.changed() => return,
            }
            // The integrity check reads the page, in its first round
            // after the boot window. Until then there is no key to ask
            // for, and no provider gets a place in the schedule.
            if !self.keys.loaded() {
                continue;
            }
            // A start forgets the windows, and filling them at the
            // schedule's pace would leave every provider unjudged for
            // `window` intervals.
            if !started {
                started = true;
                for provider in self.healthy() {
                    let checker = self.clone();
                    tokio::spawn(async move { checker.burst(provider).await });
                }
            }
            self.send_due(&mut schedule);
        }
    }

    /// The providers that get timed reads. Health alone decides: a
    /// provider out on a relay verdict has no other way back, and one
    /// out on an integrity verdict keeps its window current for its
    /// return.
    fn healthy(&self) -> Vec<Arc<Provider>> {
        self.pool
            .snapshot()
            .iter()
            .filter(|provider| provider.is_healthy())
            .cloned()
            .collect()
    }

    /// A whole window of timed reads for one provider, one after the
    /// other, `admission_interval` apart: what fills a window that is
    /// empty. With no page read yet it sends nothing.
    pub async fn burst(&self, provider: Arc<Provider>) {
        if !self.keys.loaded() {
            return;
        }
        for read in 0..self.config.window {
            if read > 0 {
                tokio::time::sleep(self.config.admission_interval).await;
            }
            // With no key free this read is left out, like a read that
            // got no answer.
            let Some(claim) = self.in_flight.claim(&self.keys, provider.clone()) else {
                continue;
            };
            if let Some(time) = timed_read(&self.client, claim).await {
                provider.record_timed_read(time, self.config.window, self.config.delay);
            }
        }
    }

    /// Sends a timed read to every provider that is due one.
    fn send_due(&self, schedule: &mut Schedule) {
        let providers = self.pool.snapshot();
        let ids: Vec<&str> = providers
            .iter()
            .map(|provider| provider.id.as_str())
            .collect();
        let now = Instant::now();
        schedule.set_providers(now, &ids);
        for id in schedule.due(now) {
            let Some(provider) = providers.iter().find(|provider| provider.id == id) else {
                continue;
            };
            // An unhealthy provider keeps its place and stays due. If
            // it lost its place, a provider could avoid every timed
            // read by failing its probes now and then.
            if !provider.is_healthy() {
                continue;
            }
            // With no key free the provider stays due, and the next
            // tick tries again.
            let Some(claim) = self.in_flight.claim(&self.keys, provider.clone()) else {
                continue;
            };
            schedule.read_sent(&id, now);
            // A task of its own, so a slow provider holds up nobody
            // else's read.
            let client = self.client.clone();
            let provider = provider.clone();
            let window = self.config.window;
            let delay = self.config.delay;
            tokio::spawn(async move {
                if let Some(time) = timed_read(&client, claim).await {
                    provider.record_timed_read(time, window, delay);
                }
            });
        }
    }
}

/// When each provider's next timed read is due.
struct Schedule {
    interval: Duration,
    /// When each provider's next timed read goes out, by provider id.
    next_read: HashMap<String, Instant>,
}

impl Schedule {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            next_read: HashMap::new(),
        }
    }

    /// Makes the schedule match the pool, whose members are `ids`: a
    /// provider gone from it is forgotten, and a new one gets its first
    /// time.
    fn set_providers(&mut self, now: Instant, ids: &[&str]) {
        self.next_read.retain(|id, _| ids.contains(&id.as_str()));
        for id in ids {
            if !self.next_read.contains_key(*id) {
                // A new provider waits like any other, so the first
                // reads of providers that came together do not go out
                // together.
                let at = now + self.wait();
                self.next_read.insert((*id).to_string(), at);
            }
        }
    }

    /// The providers whose timed read is due. A provider stays due
    /// until `read_sent`.
    fn due(&self, now: Instant) -> Vec<String> {
        self.next_read
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// A timed read went out to `id` at `now`: the next is one wait
    /// later.
    fn read_sent(&mut self, id: &str, now: Instant) {
        let at = now + self.wait();
        if let Some(next_read) = self.next_read.get_mut(id) {
            *next_read = at;
        }
    }

    /// The interval times a random factor between 0.5 and 1.5: a
    /// provider cannot tell when its next timed read comes.
    fn wait(&self) -> Duration {
        self.interval.mul_f64(rand::random_range(0.5..1.5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(600);

    #[test]
    fn a_new_provider_is_due_after_half_to_one_and_a_half_intervals() {
        for _ in 0..100 {
            let mut schedule = Schedule::new(INTERVAL);
            let start = Instant::now();
            schedule.set_providers(start, &["a"]);
            assert!(schedule.due(start).is_empty(), "not at once");
            let early = start + INTERVAL / 2 - Duration::from_secs(1);
            assert!(schedule.due(early).is_empty());
            let late = start + INTERVAL * 3 / 2;
            assert_eq!(schedule.due(late), ["a"]);
        }
    }

    #[test]
    fn a_provider_stays_due_until_its_read_is_sent() {
        let mut schedule = Schedule::new(INTERVAL);
        let start = Instant::now();
        schedule.set_providers(start, &["a"]);
        let late = start + INTERVAL * 3 / 2;
        assert_eq!(schedule.due(late), ["a"]);
        schedule.set_providers(late, &["a"]);
        assert_eq!(schedule.due(late), ["a"], "its time is kept");
        schedule.read_sent("a", late);
        assert!(schedule.due(late).is_empty());
        let early = late + INTERVAL / 2 - Duration::from_secs(1);
        assert!(schedule.due(early).is_empty());
        assert_eq!(schedule.due(late + INTERVAL * 3 / 2), ["a"]);
    }

    #[test]
    fn a_provider_gone_from_the_pool_leaves_the_schedule() {
        let mut schedule = Schedule::new(INTERVAL);
        let start = Instant::now();
        schedule.set_providers(start, &["a", "b"]);
        let late = start + INTERVAL * 3 / 2;
        schedule.set_providers(late, &["b"]);
        assert_eq!(schedule.due(late), ["b"]);
        // Back in the pool, "a" is new again and waits.
        schedule.set_providers(late, &["a", "b"]);
        assert_eq!(schedule.due(late), ["b"]);
    }
}
