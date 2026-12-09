//! The relay check: timed reads, which tell a node from a provider that
//! forwards requests to a public endpoint. A node answers an entity read
//! from its own state; a relay's answer waits on the endpoint it
//! forwards to.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use crate::{
    chain::{
        reader::{ReadError, Reader},
        records::EntityKey,
    },
    config::TIMED_READ_TIMEOUT,
    integrity::RESPONSE_CAP,
    pool::Provider,
    sample_keys::SampleKeys,
};

/// The keys of the timed reads under way, each with the provider it was
/// sent to. A key is in flight at one provider at most, so a key seen
/// again names one provider.
#[derive(Default)]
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
}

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
    let error = match result {
        Ok(_) => return Some(took),
        Err(error) => error,
    };
    tracing::debug!(provider = %claim.provider.id, %error, "relay check: a timed read failed");
    match error {
        // An answer that would come later still is a slow answer, so a
        // provider cannot stay unjudged by never answering in time.
        ReadError::Transport(error) if error.is_timeout() => Some(TIMED_READ_TIMEOUT),
        // Nothing answered, or the tunnel did in place of the node.
        ReadError::Transport(_) | ReadError::Status(_) => None,
        // Any answer counts by its time: whether it is right is for the
        // integrity check to say.
        ReadError::Rpc { .. } | ReadError::Unexpected(_) | ReadError::TooLarge { .. } => Some(took),
    }
}
