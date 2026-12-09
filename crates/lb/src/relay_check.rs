//! The relay check: timed reads, which tell a node from a provider that
//! forwards requests to a public endpoint. A node answers an entity read
//! from its own state; a relay's answer waits on the endpoint it
//! forwards to.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::{chain::records::EntityKey, pool::Provider, sample_keys::SampleKeys};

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
        reads.insert(key, provider);
        Some(Claim {
            in_flight: self.clone(),
            key,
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
