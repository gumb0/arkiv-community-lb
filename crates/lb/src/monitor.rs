//! The Monitor: the probe loop. One task, one sweep per probe interval.
//! Probe outcomes drive the health streak both ways; traffic adds only
//! failures, and an ineligible provider receives no traffic — so probes
//! and traffic can both take a provider out of rotation, but only
//! probes bring one in.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures::StreamExt;
use reqwest::header;
use serde_json::Value;
use tokio::sync::watch;

use crate::{
    chain::reader::Reader,
    config::Health,
    pool::{HealthSignal, Pool, Provider},
};

/// Probes at most this many providers at once.
const CONCURRENT_PROBES: usize = 16;

/// Probe answers are read to at most this many bytes. A real answer is
/// a quantity envelope of tens of bytes; reading further would hand a
/// hostile provider a memory lever, one buffer per probe.
const PROBE_RESPONSE_CAP: usize = 4 * 1024;

/// The reference's last known height, and when it was last asked for.
#[derive(Default)]
struct ReferenceHeight {
    height: Option<u64>,
    asked: Option<std::time::Instant>,
}

pub struct Monitor {
    pool: Arc<Pool>,
    client: reqwest::Client,
    config: Health,
    /// The read client for the reference endpoint. Providers are probed
    /// directly, never through it.
    reference: Option<Reader>,
    /// Set once `flip_after` probe rounds have completed — the boot
    /// window is closed and every healthy provider has been admitted.
    /// `/health` shows it.
    ready: Arc<AtomicBool>,
}

impl Monitor {
    pub fn new(
        pool: Arc<Pool>,
        client: reqwest::Client,
        config: Health,
        reference: Option<Reader>,
        ready: Arc<AtomicBool>,
    ) -> Self {
        Self {
            pool,
            client,
            config,
            reference,
            ready,
        }
    }

    /// Probes until shutdown. The first round runs immediately, so
    /// boot-to-serving is about `flip_after` x `probe_interval`.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(self.config.probe_interval);
        // A round that takes longer than the interval would miss ticks.
        // `Delay` behavior waits a full interval after the late round,
        // instead of bursting missed rounds right away.
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut reference_height = ReferenceHeight::default();
        let mut last_chain_round: Option<std::time::Instant> = None;
        let mut rounds: u32 = 0;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    // Reference height is asked serially before providers,
                    // so a timing-out reference delays the round by up to probe_timeout.
                    // Asking it concurrently with the probes would avoid that,
                    // at the cost of judging this round by the previous sample.
                    self.refresh_reference_height(&mut reference_height).await;
                    let chain_round = if last_chain_round
                        .is_none_or(|at| at.elapsed() >= self.config.chainid_check_interval)
                    {
                        last_chain_round = Some(std::time::Instant::now());
                        true
                    } else {
                        false
                    };
                    self.probe_all(reference_height.height, chain_round).await;
                    let providers = self.pool.snapshot();
                    tracing::debug!(
                        providers = providers.len(),
                        eligible = providers.iter().filter(|provider| provider.is_eligible()).count(),
                        reference = reference_height.height,
                        "health round"
                    );
                    // Ready once every healthy provider has had its
                    // flip_after rounds to be admitted: the boot window
                    // is closed.
                    rounds = rounds.saturating_add(1);
                    if rounds == self.config.flip_after {
                        if !self.pool.snapshot().iter().any(|provider| provider.is_eligible()) {
                            tracing::warn!("boot window closed with no provider admitted");
                        }
                        self.ready.store(true, Ordering::Relaxed);
                    }
                }
                _ = shutdown.changed() => return,
            }
        }
    }

    /// Asks the reference for its height, at most once per
    /// `ref_height_interval`. A failed ask clears `reference_height.height`:
    /// no reference height means lag will not be judged.
    async fn refresh_reference_height(&self, reference_height: &mut ReferenceHeight) {
        let Some(reader) = &self.reference else {
            return;
        };
        let due = match reference_height.asked {
            None => true,
            Some(at) => at.elapsed() >= self.config.ref_height_interval,
        };
        if !due {
            return;
        }
        let first_ask = reference_height.asked.is_none();
        let was_answered = reference_height.height.is_some();
        reference_height.asked = Some(std::time::Instant::now());
        let asked = reader.block_number().await;
        reference_height.height = asked.as_ref().ok().copied();
        // At the default level on change only, so a silent reference
        // shows once, with the reason that ask failed for; every
        // failed ask after it is one line at debug.
        match asked {
            Ok(_) if first_ask || !was_answered => {
                tracing::info!("reference answered: chain head lag is checked");
            }
            Ok(_) => {}
            Err(error) if first_ask || was_answered => {
                tracing::warn!(%error, "reference unanswered: chain head lag goes unchecked");
            }
            Err(error) => tracing::debug!(%error, "reference probe failed"),
        }
    }

    async fn probe_all(&self, reference_height: Option<u64>, chain_round: bool) {
        let now = std::time::Instant::now();
        // Probing one by one would make a round as slow as the sum of
        // all timeouts; probing everyone at once would spike load with a
        // large pool. So: up to CONCURRENT_PROBES probes at once, each
        // next one starting as a slot frees up, returning when the last
        // finishes. Interleaved waiting on the Monitor's own task, not
        // threads.
        let providers = self.pool.snapshot();
        futures::stream::iter(providers.iter())
            .for_each_concurrent(CONCURRENT_PROBES, |provider| async move {
                let due = *provider.next_probe() <= now;
                if due && self.chain_cleared(provider, chain_round).await {
                    let answered = self.probe(provider, reference_height).await;
                    if !answered {
                        self.reschedule_unanswered(provider, now);
                    }
                }
            })
            .await;
    }

    /// An unanswered probe pushes the next one out, doubling with the
    /// unanswered streak's depth up to `max_probe_backoff`. Quarantine
    /// is never slowed: the first `flip_after` failures keep full
    /// cadence. The streak is its own counter — the health streak
    /// would count traffic failures into the delay.
    fn reschedule_unanswered(&self, provider: &Provider, now: std::time::Instant) {
        let delay = probe_delay(&self.config, provider.unanswered_probe_streak());
        *provider.next_probe() = now + delay;
    }

    /// Whether this provider may be probed this round: confirmed on the
    /// right chain, re-verifying first on a chain round, or at once
    /// when the provider asked for it, as a newcomer does. With no
    /// `chain_id` configured, everyone is cleared.
    async fn chain_cleared(&self, provider: &Provider, chain_round: bool) -> bool {
        let Some(expected) = self.config.chain_id else {
            return true;
        };
        // The request is taken either way, so a chain round does not
        // leave it behind for a second check next sweep.
        let asked = provider.take_chain_check_due();
        if chain_round || asked {
            self.verify_chain(provider, expected).await;
        }
        provider.chain_verified.load(Ordering::Relaxed)
    }

    /// One `eth_chainId` round trip, updating `chain_verified`. The
    /// wrong chain quarantines on the spot: misconfiguration is a
    /// certainty, not a failure streak.
    async fn verify_chain(&self, provider: &Provider, expected: u64) {
        match self.query_chain_id(&provider.id, &provider.url).await {
            Some(actual) if actual == expected => {
                provider.chain_verified.store(true, Ordering::Relaxed);
            }
            Some(actual) => {
                tracing::warn!(
                    provider = %provider.id,
                    chain_id = actual,
                    expected,
                    "wrong chain"
                );
                provider.chain_verified.store(false, Ordering::Relaxed);
                provider.quarantine(HealthSignal::Chain);
            }
            None => {
                // A verified provider keeps its verdict, so only the
                // unverified one has a consequence to report: it sits
                // out until the next chain round.
                if !provider.chain_verified.load(Ordering::Relaxed) {
                    tracing::info!(provider = %provider.id, "chain check unanswered");
                }
            }
        }
    }

    /// Returns whether the provider answered — a lagging provider did.
    async fn probe(&self, provider: &Provider, reference_height: Option<u64>) -> bool {
        let started = std::time::Instant::now();
        let height = self.query_block_number(&provider.id, &provider.url).await;
        provider.record_probe_duration(started.elapsed());
        let Some(height) = height else {
            provider.record_unanswered_probe();
            provider.record_health(false, self.config.flip_after, HealthSignal::Probe);
            return false;
        };
        provider.record_answered_probe();
        provider.record_height(height);

        // Ahead of the reference, or behind it within the tolerance, is
        // healthy; further behind is one failure. No reference height
        // means no lag verdict either way.
        match reference_height {
            Some(reference)
                if height.saturating_add(self.config.lag_tolerance_blocks) < reference =>
            {
                tracing::debug!(provider = %provider.id, height, reference, "behind the reference");
                provider.record_health(false, self.config.flip_after, HealthSignal::Lag);
            }
            _ => provider.record_health(true, self.config.flip_after, HealthSignal::Probe),
        }
        true
    }

    async fn query_block_number(&self, id: &str, url: &reqwest::Url) -> Option<u64> {
        self.query(
            id,
            url,
            r#"{"jsonrpc":"2.0","id":0,"method":"eth_blockNumber","params":[]}"#,
        )
        .await
    }

    async fn query_chain_id(&self, id: &str, url: &reqwest::Url) -> Option<u64> {
        self.query(
            id,
            url,
            r#"{"jsonrpc":"2.0","id":0,"method":"eth_chainId","params":[]}"#,
        )
        .await
    }

    /// One probe round trip for a quantity-valued method; any
    /// shortfall — transport, status, or an answer that is not a hex
    /// quantity — is one failure.
    async fn query(&self, id: &str, url: &reqwest::Url, body: &'static str) -> Option<u64> {
        let sent = self
            .client
            .post(url.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(self.config.probe_timeout)
            .send()
            .await;
        let mut response = match sent {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                tracing::debug!(provider = %id, status = %response.status(), "probe failed");
                return None;
            }
            Err(error) => {
                tracing::debug!(provider = %id, %error, "probe failed");
                return None;
            }
        };
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len() + chunk.len() > PROBE_RESPONSE_CAP {
                tracing::debug!(provider = %id, "probe answered over the size cap");
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&body).ok()?;
        let quantity = hex_quantity(body.get("result")?);
        if quantity.is_none() {
            tracing::debug!(provider = %id, "probe answered without a quantity");
        }
        quantity
    }
}

/// The wait before a failing provider's next probe.
fn probe_delay(config: &Health, failures: u32) -> Duration {
    // First `flip_after` failures don't back off the probes -
    // quarantine is never slowed.
    let excess = failures.saturating_sub(config.flip_after);
    // Next probe is after probe_interval * 2^excess, capped at max_probe_backoff.
    config
        .probe_interval
        .saturating_mul(1u32.checked_shl(excess).unwrap_or(u32::MAX))
        .min(config.max_probe_backoff)
}

/// A JSON-RPC quantity: a JSON string holding "0x"-prefixed hex.
fn hex_quantity(value: &Value) -> Option<u64> {
    let hex = value.as_str()?.strip_prefix("0x")?;
    u64::from_str_radix(hex, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probe_delay_spares_quarantine_then_doubles_to_the_cap() {
        let config = Health {
            probe_interval: Duration::from_secs(5),
            flip_after: 3,
            max_probe_backoff: Duration::from_secs(60),
            ..Health::default()
        };
        let delay = |failures| probe_delay(&config, failures);

        // Up to and including flip_after: full cadence, quarantine is
        // never slowed.
        assert_eq!(delay(0), Duration::from_secs(5));
        assert_eq!(delay(1), Duration::from_secs(5));
        assert_eq!(delay(3), Duration::from_secs(5));
        // Past it: doubling.
        assert_eq!(delay(4), Duration::from_secs(10));
        assert_eq!(delay(5), Duration::from_secs(20));
        assert_eq!(delay(6), Duration::from_secs(40));
        // The cap, and no overflow however deep the streak goes.
        assert_eq!(delay(7), Duration::from_secs(60));
        assert_eq!(delay(1_000_000), Duration::from_secs(60));
        assert_eq!(delay(u32::MAX), Duration::from_secs(60));
    }

    #[test]
    fn hex_quantities_parse_and_junk_does_not() {
        assert_eq!(hex_quantity(&json!("0x0")), Some(0));
        assert_eq!(hex_quantity(&json!("0x2a")), Some(42));
        assert_eq!(
            hex_quantity(&json!("2a")),
            None,
            "the 0x prefix is required"
        );
        assert_eq!(hex_quantity(&json!("0xzz")), None);
        assert_eq!(
            hex_quantity(&json!(42)),
            None,
            "a JSON number is not a quantity"
        );
        assert_eq!(hex_quantity(&json!(null)), None);
    }
}
