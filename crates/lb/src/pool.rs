//! The provider pool. Membership changes while the LB runs: the static
//! providers from the config file are there from the start, marketplace
//! providers come and go with their agreements. Readers take a snapshot
//! of the membership and never lock; a provider is shared by reference
//! count, so an entry a reader still holds stays valid after its
//! removal. Everything mutable on a provider is atomic, so the hot path
//! reads without locks. Health successes come only from probes; traffic
//! adds only failures — so traffic can take a provider out of rotation,
//! but never bring one in.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use reqwest::Url;

use crate::{
    chain::records::{Address, EntityKey},
    config,
    integrity::Verdict,
    recent_times::{RecentTimes, Summary},
};

/// How a provider entered the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Listed in the config file.
    Static,
    /// Accepted from the marketplace: its offer's address, the agreement
    /// record's key, and the tunnel port the LB reaches it through.
    Marketplace {
        address: Address,
        agreement_id: EntityKey,
        port: u16,
    },
}

#[derive(Debug)]
pub struct Provider {
    pub id: String,
    pub url: Url,
    pub source: Source,
    /// The three gates on eligibility as one byte, a bit per gate, set
    /// while that gate lets the provider through: health, by the probes,
    /// integrity, by the absence of a confirmed divergence, and relay,
    /// by the absence of a relay verdict. Eligible is all bits set. One
    /// word, so a change to one gate sees the others exactly, and a
    /// flip of what `is_eligible()` answers is logged once. Read through
    /// `is_eligible`, `is_healthy`, `serving_wrong_data` and
    /// `has_relay_verdict`, written through `set_eligibility`; nothing
    /// else touches the bits. Providers are born with the health bit
    /// clear: nothing is served until the first probes pass.
    eligibility: AtomicU8,
    /// The last integrity verdict, encoded, `0` before any; and the
    /// height it was given at.
    verdict: AtomicU8,
    verdict_height: AtomicU64,
    /// Positive = consecutive successes (probes only), negative =
    /// consecutive failures (probes and traffic alike).
    pub health_streak: AtomicI64,
    /// Last head height a probe returned. `u64::MAX` means no
    /// successful height probe yet.
    height: AtomicU64,
    /// Confirmed to be on the same chain as the reference. False until
    /// the first passing check; a mismatch clears it and quarantines.
    pub chain_verified: AtomicBool,
    /// Asks the Monitor for a chain check at its next sweep, ahead of
    /// the chain round. Set for a provider that just joined the pool,
    /// and again when its tunnel is admitted: without it a newcomer
    /// waits up to a chain-check interval before its first probe.
    chain_check_due: AtomicBool,
    /// When the next probe is due. Failing probes past the quarantine
    /// point push this out. A `Mutex` because `Instant` has no atomic;
    /// the Monitor touches it, briefly, and `schedule_probe_now` once
    /// per admitted tunnel.
    next_probe: Mutex<Instant>,
    /// Consecutive unanswered probes, the backoff input. Kept apart
    /// from the health streak so traffic failures cannot deepen the
    /// backoff.
    unanswered_probe_streak: AtomicU32,
    /// Completed forwards in the current settlement period, the
    /// billing basis: what the agreement's open counter record on the
    /// chain should say.
    pub served: AtomicU64,
    /// Completed forwards since the process started, never reset: the
    /// stats basis, which the hourly buckets are differences of.
    pub served_total: AtomicU64,
    /// Client-traffic attempts that did not produce a provider answer.
    pub transport_failures: AtomicU64,
    /// Source of the most recent health signal. Starts as `Probe`:
    /// born-ineligible means no passing probe yet.
    last_health_source: AtomicU8,
    /// Round-trip time of the last answered block-height probe.
    /// `u64::MAX` means this provider has not answered one yet.
    last_probe_ms: AtomicU64,
    /// The round-trip times of the answered probes.
    probe_times: RecentTimes,
    /// How long the provider took over each client request it answered.
    answer_times: RecentTimes,
    /// When the entry was made: the point `last_answer_at_ms` counts
    /// from, since an `Instant` has no atomic and the hot path takes no
    /// lock.
    created: Instant,
    /// Milliseconds after `created` of the last answer, to a client
    /// request or to a probe. `u64::MAX` means none yet.
    last_answer_at_ms: AtomicU64,
    /// The relay check's timed reads. A `Mutex`: written once per timed
    /// read, never on the hot path.
    timed_reads: Mutex<TimedReads>,
}

/// The answer times of a provider's last timed reads, in ms, oldest
/// first, and when the last one was recorded.
#[derive(Debug, Default)]
struct TimedReads {
    times: VecDeque<u32>,
    last: Option<Instant>,
}

/// A marketplace provider's id in the pool: its address, lowercase.
pub fn marketplace_id(address: Address) -> String {
    format!("{address:#x}")
}

#[derive(Debug, thiserror::Error)]
#[error("provider {id:?}: url {url:?} does not parse")]
pub struct InvalidUrl {
    pub id: String,
    pub url: String,
    #[source]
    source: url::ParseError,
}

impl Provider {
    fn from_config(provider: &config::Provider) -> Result<Self, InvalidUrl> {
        let url = Url::parse(&provider.url).map_err(|source| InvalidUrl {
            id: provider.id.clone(),
            url: provider.url.clone(),
            source,
        })?;
        Ok(Self::new(provider.id.clone(), url, Source::Static))
    }

    /// A marketplace provider, named by its address and reached through
    /// its tunnel port on the loopback.
    pub fn from_marketplace(address: Address, agreement_id: EntityKey, port: u16) -> Self {
        let url = Url::parse(&format!("http://127.0.0.1:{port}")).expect("a loopback url parses");
        Self::new(
            marketplace_id(address),
            url,
            Source::Marketplace {
                address,
                agreement_id,
                port,
            },
        )
    }

    fn new(id: String, url: Url, source: Source) -> Self {
        Self {
            id,
            url,
            source,
            eligibility: AtomicU8::new(Gate::Integrity.bit() | Gate::Relay.bit()),
            verdict: AtomicU8::new(0),
            verdict_height: AtomicU64::new(0),
            health_streak: AtomicI64::new(0),
            height: AtomicU64::new(u64::MAX),
            chain_verified: AtomicBool::new(false),
            chain_check_due: AtomicBool::new(true),
            next_probe: Mutex::new(Instant::now()),
            unanswered_probe_streak: AtomicU32::new(0),
            served: AtomicU64::new(0),
            served_total: AtomicU64::new(0),
            transport_failures: AtomicU64::new(0),
            last_health_source: AtomicU8::new(HealthSignal::Probe as u8),
            last_probe_ms: AtomicU64::new(u64::MAX),
            probe_times: RecentTimes::default(),
            answer_times: RecentTimes::default(),
            created: Instant::now(),
            last_answer_at_ms: AtomicU64::new(u64::MAX),
            timed_reads: Mutex::default(),
        }
    }

    /// The next-probe time, locked. Poisoning is ignored.
    pub fn next_probe(&self) -> std::sync::MutexGuard<'_, Instant> {
        self.next_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Makes the next probe due at once. A marketplace provider enters
    /// the pool before its tunnel exists, so its probes fail and back
    /// off; when the tunnel is admitted, waiting out that backoff would
    /// keep a working node out of rotation for minutes.
    pub fn schedule_probe_now(&self) {
        *self.next_probe() = Instant::now();
        // The probe is gated by the chain check; ask for that too.
        self.chain_check_due.store(true, Ordering::Relaxed);
    }

    /// Whether a chain check was asked for since the last one, clearing
    /// the request. The Monitor's to call.
    pub fn take_chain_check_due(&self) -> bool {
        self.chain_check_due.swap(false, Ordering::Relaxed)
    }

    /// One more probe gone unanswered.
    pub fn record_unanswered_probe(&self) {
        self.unanswered_probe_streak.fetch_add(1, Ordering::Relaxed);
    }

    /// An answered probe ends the unanswered streak, and its round-trip
    /// time is recorded.
    pub fn record_answered_probe(&self, time: Duration) {
        self.unanswered_probe_streak.store(0, Ordering::Relaxed);
        self.record_answer();
        // Only an answered probe has a time: a refused connection
        // fails in under a millisecond and would be the fastest of
        // the hour.
        // u64::MAX would read back as "never answered", so clamp to -1.
        let millis = u64::try_from(time.as_millis()).unwrap_or(u64::MAX - 1);
        self.last_probe_ms.store(millis, Ordering::Relaxed);
        self.probe_times.record(time);
    }

    fn record_answer(&self) {
        self.last_answer_at_ms
            .store(self.age_ms(), Ordering::Relaxed);
    }

    /// Milliseconds since the entry was made, the clock
    /// `last_answer_at_ms` is read on. The process's uptime fits a u64
    /// many times over.
    fn age_ms(&self) -> u64 {
        self.created.elapsed().as_millis() as u64
    }

    /// Whether the provider answered anything, a client request or a
    /// probe, at `since` or after. A provider that did is slow, not
    /// down.
    pub fn answered_since(&self, since: Instant) -> bool {
        let last = self.last_answer_at_ms.load(Ordering::Relaxed);
        if last == u64::MAX {
            return false;
        }
        since.saturating_duration_since(self.created).as_millis() <= u128::from(last)
    }

    /// Depth of the unanswered-probe streak.
    pub fn unanswered_probe_streak(&self) -> u32 {
        self.unanswered_probe_streak.load(Ordering::Relaxed)
    }

    /// One completed forward, and how long the provider took to answer
    /// it. Answers, not attempts: this is the billing basis.
    pub fn record_served(&self, time: Duration) {
        self.served.fetch_add(1, Ordering::Relaxed);
        self.served_total.fetch_add(1, Ordering::Relaxed);
        self.record_answer();
        self.answer_times.record(time);
    }

    /// The fastest answer to a client request in the last hour, and how
    /// many were answered.
    pub fn answer_times(&self) -> Option<Summary> {
        self.answer_times.summary()
    }

    /// The settlement period just written and closed: its count is no
    /// longer the entry's to carry. Subtracted rather than cleared, so
    /// a request served while the closing write was in flight stays
    /// and belongs to the next period.
    pub fn subtract_served(&self, count: u64) {
        let _ = self
            .served
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |served| {
                Some(served.saturating_sub(count))
            });
    }

    /// What this settlement period already counted on the chain, from
    /// the agreement's open counter record. Added, not stored, so a
    /// request served between the entry joining the pool and the record
    /// being read is not lost.
    pub fn seed_served(&self, count: u64) {
        self.served.fetch_add(count, Ordering::Relaxed);
    }

    /// One client-traffic attempt that produced no provider answer.
    pub fn record_transport_failure(&self) {
        self.transport_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn last_probe_ms(&self) -> Option<u64> {
        match self.last_probe_ms.load(Ordering::Relaxed) {
            u64::MAX => None,
            millis => Some(millis),
        }
    }

    /// The fastest answered probe of the last hour, and how many were
    /// answered.
    pub fn probe_times(&self) -> Option<Summary> {
        self.probe_times.summary()
    }

    /// The timed reads, locked. Poisoning is ignored.
    fn timed_reads(&self) -> std::sync::MutexGuard<'_, TimedReads> {
        self.timed_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records one timed read's answer time, keeping the last `window`
    /// of them, and judges the provider by them: a relay when no time
    /// of a whole window is under `delay`, the delay the official
    /// endpoint adds to a read.
    pub fn record_timed_read(&self, time: Duration, window: usize, delay: Duration) {
        let millis = u32::try_from(time.as_millis()).unwrap_or(u32::MAX);
        let mut reads = self.timed_reads();
        reads.times.push_back(millis);
        while reads.times.len() > window {
            reads.times.pop_front();
        }
        let full = reads.times.len() == window;
        reads.last = Some(Instant::now());

        let fast = |millis: u32| Duration::from_millis(millis.into()) < delay;
        if fast(millis) {
            // A relay to the official endpoint cannot answer this
            // fast, so one such answer is enough, whatever the rest of
            // the window says.
            self.set_eligibility_and_log(Gate::Relay, true, HealthSignal::Relay);
        } else if full && !reads.times.iter().any(|time| fast(*time)) {
            // A node answers slowly now and then, so only a whole
            // window with no fast answer is a verdict. The evidence is
            // logged when the verdict is new, not at every slow read
            // after it.
            if !self.has_relay_verdict() {
                tracing::warn!(
                    provider = %self.id,
                    agreement = self.agreement_id().map(|id| format!("{id:#x}")),
                    times_ms = ?reads.times,
                    delay_ms = delay.as_millis() as u64,
                    probe_floor_ms = self.probe_times().map(|times| times.floor_ms),
                    "relay check: no timed read of a whole window was faster than the delay"
                );
            }
            self.set_eligibility_and_log(Gate::Relay, false, HealthSignal::Relay);
        }
    }

    /// The fastest answer among the timed reads the window holds, in
    /// ms; `None` when it holds none.
    pub fn timed_read_floor_ms(&self) -> Option<u32> {
        self.timed_reads().times.iter().copied().min()
    }

    /// How many timed reads the window holds.
    pub fn timed_read_count(&self) -> usize {
        self.timed_reads().times.len()
    }

    /// How long ago the last timed read's time was recorded.
    pub fn last_timed_read(&self) -> Option<Duration> {
        self.timed_reads().last.map(|last| last.elapsed())
    }

    /// Records a successfully decoded head height.
    pub fn record_height(&self, height: u64) {
        // u64::MAX would read back as "never probed", so clamp to -1.
        self.height
            .store(height.min(u64::MAX - 1), Ordering::Relaxed);
    }

    pub fn last_height(&self) -> Option<u64> {
        match self.height.load(Ordering::Relaxed) {
            u64::MAX => None,
            height => Some(height),
        }
    }

    /// Why this provider is out of rotation, for the admin view: the
    /// source of the signal that keeps it out. While the provider is
    /// unhealthy, its latest health signal's — for a fresh provider,
    /// `probe`, meaning no passing probe yet; while it is healthy but
    /// was found serving wrong data, `integrity`, and the last verdict
    /// beside it says when; while only the relay gate is closed,
    /// `relay`. `None` while eligible.
    pub fn ineligibility_reason(&self) -> Option<&'static str> {
        if self.is_eligible() {
            return None;
        }
        if !self.is_healthy() {
            return HealthSignal::from_code(self.last_health_source.load(Ordering::Relaxed))
                .map(HealthSignal::as_str);
        }
        if self.serving_wrong_data() {
            return Some(HealthSignal::Integrity.as_str());
        }
        Some(HealthSignal::Relay.as_str())
    }

    fn record_health_source(&self, source: HealthSignal) {
        self.last_health_source
            .store(source as u8, Ordering::Relaxed);
    }

    /// The agreement this provider serves under, if it came from the
    /// marketplace.
    pub fn agreement_id(&self) -> Option<EntityKey> {
        match &self.source {
            Source::Static => None,
            Source::Marketplace { agreement_id, .. } => Some(*agreement_id),
        }
    }

    /// In rotation: every gate lets it through.
    pub fn is_eligible(&self) -> bool {
        self.eligibility.load(Ordering::Relaxed) == ALL_GATES
    }

    /// The probes pass.
    pub fn is_healthy(&self) -> bool {
        self.eligibility.load(Ordering::Relaxed) & Gate::Health.bit() != 0
    }

    /// Found serving data that is not the chain's, and no passing round
    /// since.
    pub fn serving_wrong_data(&self) -> bool {
        self.eligibility.load(Ordering::Relaxed) & Gate::Integrity.bit() == 0
    }

    /// Judged a relay, and no fast answer to a timed read since.
    pub fn has_relay_verdict(&self) -> bool {
        self.eligibility.load(Ordering::Relaxed) & Gate::Relay.bit() == 0
    }

    /// Opens or closes the health gate by hand, for tests that place
    /// providers without probing them. The other gates are untouched.
    pub fn set_health(&self, value: bool) {
        self.set_eligibility(Gate::Health, value);
    }

    /// Records one integrity verdict and the height it was given at.
    pub fn record_integrity(&self, verdict: Verdict, height: u64) {
        self.verdict
            .store(encode_verdict(verdict), Ordering::Relaxed);
        self.verdict_height.store(height, Ordering::Relaxed);
        match verdict {
            Verdict::Divergence => {
                self.set_eligibility_and_log(Gate::Integrity, false, HealthSignal::Integrity)
            }
            // Only a passing round lifts an integrity quarantine, never
            // the probes.
            Verdict::Match => {
                self.set_eligibility_and_log(Gate::Integrity, true, HealthSignal::Integrity)
            }
            // Stale ticks no health either: the probes see the same lag,
            // with the same tolerance, every few seconds, so a tick from
            // a round would count it twice.
            Verdict::Stale | Verdict::Unknown => {}
        }
    }

    /// The last integrity verdict and the height it was given at, if
    /// any round has judged this provider yet.
    pub fn last_verdict(&self) -> Option<(Verdict, u64)> {
        decode_verdict(self.verdict.load(Ordering::Relaxed))
            .map(|verdict| (verdict, self.verdict_height.load(Ordering::Relaxed)))
    }

    /// Records one health signal and flips eligibility once `flip_after`
    /// results in a row agree. A provider that alternates between
    /// success and failure does not flap in and out.
    /// Every flip logs one event naming its source.
    pub fn record_health(&self, success: bool, flip_after: u32, source: HealthSignal) {
        self.record_health_source(source);

        let step = |streak: i64| {
            if success {
                streak.max(0).saturating_add(1)
            } else {
                streak.min(0).saturating_sub(1)
            }
        };
        let previous = self
            .health_streak
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |streak| {
                Some(step(streak))
            })
            .expect("the update never rejects");

        // Recompute our new value, we can't use health_streak directly,
        // because it could be already changed by concurrent call.
        let streak = step(previous);
        let flip = i64::from(flip_after);
        // Using outdated `streak` for eligibility decision is harmless,
        // because no single result can flip state (flip_after >= 2).
        if streak >= flip {
            self.set_eligibility_and_log(Gate::Health, true, source);
        } else if streak <= -flip {
            self.set_eligibility_and_log(Gate::Health, false, source);
        }
    }

    /// Quarantines immediately, without waiting for a failure streak —
    /// for verdicts that leave no room for doubt. The streak resets so
    /// recovery starts from zero once the cause is fixed.
    pub fn quarantine(&self, source: HealthSignal) {
        self.health_streak.store(0, Ordering::Relaxed);
        self.record_health_source(source);
        self.set_eligibility_and_log(Gate::Health, false, source);
    }

    /// Sets one gate's bit to `value` and answers what `is_eligible()` said
    /// before and after, from the one atomic update, so two racing
    /// callers cannot both see the same flip.
    fn set_eligibility(&self, gate: Gate, value: bool) -> (bool, bool) {
        let bit = gate.bit();
        // Either atomic returns the byte as it was just before.
        let before = if value {
            self.eligibility.fetch_or(bit, Ordering::Relaxed)
        } else {
            self.eligibility.fetch_and(!bit, Ordering::Relaxed)
        };
        let after = if value { before | bit } else { before & !bit };
        (before == ALL_GATES, after == ALL_GATES)
    }

    /// Sets a gate and logs the flip when what `is_eligible()` answers
    /// actually changed. A health readmission of a provider found
    /// serving wrong data changes nothing visible and logs nothing; the
    /// match that clears that afterwards is the flip.
    fn set_eligibility_and_log(&self, gate: Gate, value: bool, source: HealthSignal) {
        let (was, now) = self.set_eligibility(gate, value);
        if was != now {
            tracing::info!(
                provider = %self.id,
                eligible = now,
                source = %source,
                "eligibility flip"
            );
        }
    }
}

/// The three gates on eligibility. Each has a bit in the entry's
/// eligibility byte, set while the gate lets the provider through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Set by passing probes; cleared by failing probes and by traffic
    /// failures.
    Health,
    /// Cleared by a confirmed divergence; set by a passing round.
    Integrity,
    /// Cleared by a relay verdict; set by a fast answer to a timed
    /// read.
    Relay,
}

impl Gate {
    const fn bit(self) -> u8 {
        match self {
            Self::Health => 1,
            Self::Integrity => 2,
            Self::Relay => 4,
        }
    }
}

/// All bits set: eligible.
const ALL_GATES: u8 = Gate::Health.bit() | Gate::Integrity.bit() | Gate::Relay.bit();

fn encode_verdict(verdict: Verdict) -> u8 {
    match verdict {
        Verdict::Match => 1,
        Verdict::Stale => 2,
        Verdict::Divergence => 3,
        Verdict::Unknown => 4,
    }
}

fn decode_verdict(code: u8) -> Option<Verdict> {
    match code {
        1 => Some(Verdict::Match),
        2 => Some(Verdict::Stale),
        3 => Some(Verdict::Divergence),
        4 => Some(Verdict::Unknown),
        _ => None,
    }
}

/// Where a health signal came from, for the flip log line.
#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum HealthSignal {
    Probe = 1,
    Traffic = 2,
    Lag = 3,
    Chain = 4,
    /// A verdict from an integrity round: the second gate, never a
    /// tick on the streak.
    Integrity = 5,
    /// A relay verdict from the timed reads: the third gate.
    Relay = 6,
}

impl HealthSignal {
    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Probe),
            2 => Some(Self::Traffic),
            3 => Some(Self::Lag),
            4 => Some(Self::Chain),
            5 => Some(Self::Integrity),
            6 => Some(Self::Relay),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Traffic => "traffic",
            Self::Lag => "lag",
            Self::Chain => "chain",
            Self::Integrity => "integrity",
            Self::Relay => "relay",
        }
    }
}

impl std::fmt::Display for HealthSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The membership as one immutable list, replaced whole on every change.
/// Changes are rare (an agreement made or expired), reads are every
/// request, so copying the list on change is the right trade.
type Members = Vec<Arc<Provider>>;

#[derive(Debug)]
pub struct Pool {
    members: ArcSwap<Members>,
    cursor: AtomicUsize,
    /// The requests the LB answered itself, with no provider answer in
    /// them; counted here because they belong to no entry.
    pub lb_outcomes: LbOutcomes,
}

/// The outcomes the LB produces on its own, as monotone counters since
/// the process started: the stats basis beside each entry's total.
#[derive(Debug, Default)]
pub struct LbOutcomes {
    /// No provider was eligible when the request arrived.
    pub no_healthy_provider: AtomicU64,
    /// The request deadline passed before any provider answered.
    pub timed_out: AtomicU64,
    /// The retry budget ran out with no provider answer.
    pub no_provider_answered: AtomicU64,
}

impl LbOutcomes {
    pub fn record_no_healthy_provider(&self) {
        self.no_healthy_provider.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_timed_out(&self) {
        self.timed_out.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_no_provider_answered(&self) {
        self.no_provider_answered.fetch_add(1, Ordering::Relaxed);
    }
}

impl Pool {
    pub fn new(providers: &[config::Provider]) -> Result<Self, InvalidUrl> {
        let mut members = Members::with_capacity(providers.len());
        for provider in providers {
            members.push(Arc::new(Provider::from_config(provider)?));
        }
        Ok(Self {
            members: ArcSwap::from_pointee(members),
            cursor: AtomicUsize::new(0),
            lb_outcomes: LbOutcomes::default(),
        })
    }

    /// The membership at this moment. Later changes do not show in it.
    pub fn snapshot(&self) -> Arc<Members> {
        self.members.load_full()
    }

    /// Adds a provider, born ineligible like every other.
    pub fn add(&self, provider: Provider) -> Arc<Provider> {
        let provider = Arc::new(provider);
        self.members.rcu(|members| {
            let mut members = Members::clone(members);
            members.push(provider.clone());
            members
        });
        provider
    }

    /// The member with this id, while it is one.
    pub fn get(&self, id: &str) -> Option<Arc<Provider>> {
        self.snapshot()
            .iter()
            .find(|provider| provider.id == id)
            .cloned()
    }

    /// Removes the provider with this id. Once this returns, no new
    /// selection can pick it; a selection already holding it finishes
    /// with it.
    pub fn remove(&self, id: &str) -> Option<Arc<Provider>> {
        let mut removed = None;
        self.members.rcu(|members| {
            let mut members = Members::clone(members);
            if let Some(index) = members.iter().position(|provider| provider.id == id) {
                removed = Some(members.remove(index));
            }
            members
        });
        removed
    }

    /// Round robin over eligible providers. The cursor is the next position
    /// to examine.
    pub fn next_eligible(&self) -> Option<Arc<Provider>> {
        let members = self.members.load();
        let len = members.len();
        if len == 0 {
            return None;
        }
        for _ in 0..len {
            let index = self.cursor.fetch_add(1, Ordering::Relaxed) % len;
            let provider = &members[index];
            if provider.is_eligible() {
                return Some(provider.clone());
            }
        }
        // Concurrent selections advance the cursor too, so the lap
        // above may have sampled the same index twice and missed an
        // eligible provider.
        members
            .iter()
            .find(|provider| provider.is_eligible())
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(ids: &[&str]) -> Pool {
        let providers: Vec<config::Provider> = ids
            .iter()
            .map(|id| config::Provider {
                id: (*id).to_string(),
                url: format!("http://127.0.0.1:1/{id}"),
            })
            .collect();
        Pool::new(&providers).expect("urls parse")
    }

    #[test]
    fn the_window_keeps_the_last_timed_reads() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        assert_eq!(provider.last_timed_read(), None);
        // 20 ms is the fastest, and the first to leave the window.
        for millis in [20, 300, 40, 500] {
            provider.record_timed_read(Duration::from_millis(millis), 3, DELAY);
        }
        assert_eq!(provider.timed_read_floor_ms(), Some(40));
        assert!(provider.last_timed_read().is_some());
    }

    #[test]
    fn a_window_not_yet_full_has_a_floor_and_a_count() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        assert_eq!(provider.timed_read_floor_ms(), None);
        assert_eq!(provider.timed_read_count(), 0);
        provider.record_timed_read(Duration::from_millis(30), 3, DELAY);
        provider.record_timed_read(Duration::from_millis(20), 3, DELAY);
        assert_eq!(provider.timed_read_floor_ms(), Some(20));
        assert_eq!(provider.timed_read_count(), 2);
        // The count stops at the window.
        provider.record_timed_read(Duration::from_millis(40), 3, DELAY);
        provider.record_timed_read(Duration::from_millis(50), 3, DELAY);
        assert_eq!(provider.timed_read_count(), 3);
    }

    /// The delay the relay tests judge by, and times on either side
    /// of it.
    const DELAY: Duration = Duration::from_millis(150);
    const SLOW: Duration = Duration::from_millis(160);
    const FAST: Duration = Duration::from_millis(20);

    /// Records `count` timed reads of `time`, in a window of six.
    fn timed_reads(provider: &Provider, count: usize, time: Duration) {
        for _ in 0..count {
            provider.record_timed_read(time, 6, DELAY);
        }
    }

    #[test]
    fn a_whole_window_of_slow_timed_reads_is_a_relay_verdict() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        timed_reads(provider, 5, SLOW);
        assert!(
            provider.is_eligible(),
            "a window not yet full judges nobody"
        );
        timed_reads(provider, 1, SLOW);
        assert!(provider.has_relay_verdict());
        assert!(!provider.is_eligible());
        assert_eq!(provider.ineligibility_reason(), Some("relay"));
    }

    #[test]
    fn an_answer_exactly_as_slow_as_the_delay_is_slow() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        timed_reads(provider, 6, DELAY);
        assert!(provider.has_relay_verdict());
    }

    #[test]
    fn one_fast_timed_read_in_the_window_is_no_verdict() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        timed_reads(provider, 1, FAST);
        timed_reads(provider, 5, SLOW);
        assert!(
            provider.is_eligible(),
            "the fast one is still in the window"
        );
        timed_reads(provider, 1, SLOW);
        assert!(provider.has_relay_verdict(), "and now it has left");
    }

    #[test]
    fn one_fast_timed_read_lifts_a_relay_verdict() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        timed_reads(provider, 6, SLOW);
        assert!(!provider.is_eligible());
        timed_reads(provider, 1, FAST);
        assert!(provider.is_eligible());
        assert_eq!(provider.ineligibility_reason(), None);
    }

    #[test]
    fn a_seeded_count_adds_to_what_the_entry_already_served() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        // A request answered before the agreement's record was read
        // still counts: the period's count on the chain is added to it,
        // not written over it.
        provider.record_served(Duration::ZERO);
        provider.seed_served(48213);
        assert_eq!(provider.served.load(Ordering::Relaxed), 48214);
        // The total is this process's own count: what the chain
        // already held is not its to carry.
        assert_eq!(provider.served_total.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_closed_period_leaves_what_was_served_after_its_count_was_taken() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.seed_served(10);
        // The closing write carries ten; three more are answered while
        // it is in flight, and they belong to the next period.
        for _ in 0..3 {
            provider.record_served(Duration::ZERO);
        }
        provider.subtract_served(10);
        assert_eq!(provider.served_total.load(Ordering::Relaxed), 3);
        assert_eq!(provider.served.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_confirmed_divergence_takes_a_healthy_provider_out() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        provider.record_integrity(Verdict::Divergence, 1_204_000);
        assert!(!provider.is_eligible());
        assert_eq!(provider.ineligibility_reason(), Some("integrity"));
    }

    #[test]
    fn probe_successes_do_not_readmit_a_diverged_provider_but_a_match_does() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        provider.record_integrity(Verdict::Divergence, 10);
        // The health gate is open the whole time; the probes cannot
        // touch the other one.
        for _ in 0..3 {
            provider.record_health(true, 3, HealthSignal::Probe);
        }
        assert!(!provider.is_eligible());
        provider.record_integrity(Verdict::Match, 11);
        assert!(provider.is_eligible());
    }

    #[test]
    fn stale_and_unknown_leave_the_integrity_gate_as_it_is() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        provider.record_integrity(Verdict::Unknown, 10);
        assert!(provider.is_eligible(), "nothing judged, nothing changed");
        provider.record_integrity(Verdict::Divergence, 11);
        provider.record_integrity(Verdict::Stale, 12);
        provider.record_integrity(Verdict::Unknown, 13);
        assert!(!provider.is_eligible(), "only a match lifts it");
        assert_eq!(provider.last_verdict(), Some((Verdict::Unknown, 13)));
    }

    #[test]
    fn a_diverged_provider_that_is_also_unhealthy_names_its_health_reason() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        provider.record_integrity(Verdict::Divergence, 10);
        provider.quarantine(HealthSignal::Chain);
        assert_eq!(provider.ineligibility_reason(), Some("chain"));
        // Health back, still diverged: the reason moves to integrity.
        for _ in 0..3 {
            provider.record_health(true, 3, HealthSignal::Probe);
        }
        assert_eq!(provider.ineligibility_reason(), Some("integrity"));
    }

    #[test]
    fn the_reason_names_health_first_then_integrity_then_relay() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.set_health(true);
        timed_reads(provider, 6, SLOW);
        provider.record_integrity(Verdict::Divergence, 10);
        provider.quarantine(HealthSignal::Chain);
        assert_eq!(provider.ineligibility_reason(), Some("chain"));
        for _ in 0..3 {
            provider.record_health(true, 3, HealthSignal::Probe);
        }
        assert_eq!(provider.ineligibility_reason(), Some("integrity"));
        // A match lifts the integrity gate and leaves the relay gate.
        provider.record_integrity(Verdict::Match, 11);
        assert!(!provider.is_eligible());
        assert_eq!(provider.ineligibility_reason(), Some("relay"));
    }

    #[test]
    fn the_last_verdict_is_the_divergence_and_its_height() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        provider.record_integrity(Verdict::Divergence, 1_204_000);
        assert_eq!(
            provider.last_verdict(),
            Some((Verdict::Divergence, 1_204_000))
        );
    }

    #[test]
    fn a_provider_has_answered_since_a_moment_after_a_served_request_or_a_probe() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        let before = Instant::now();
        assert!(!provider.answered_since(before), "born unanswered");
        provider.record_served(Duration::ZERO);
        assert!(provider.answered_since(before));
        std::thread::sleep(Duration::from_millis(20));
        let later = Instant::now();
        assert!(
            !provider.answered_since(later),
            "the answer came before that moment"
        );
        provider.record_answered_probe(Duration::from_millis(5));
        assert!(provider.answered_since(later), "a probe is an answer too");
    }

    #[test]
    fn a_served_request_is_among_the_answer_times() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        assert_eq!(provider.answer_times(), None);

        provider.record_served(Duration::from_millis(90));
        provider.record_served(Duration::from_millis(30));
        // A probe's time is the probes', not the answers'.
        provider.record_answered_probe(Duration::from_millis(5));

        let summary = Summary {
            floor_ms: 30,
            count: 2,
        };
        assert_eq!(provider.answer_times(), Some(summary));
    }

    #[test]
    fn only_answered_probes_have_a_time() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];

        provider.record_unanswered_probe();
        assert_eq!(provider.probe_times(), None);
        assert_eq!(provider.last_probe_ms(), None);

        provider.record_answered_probe(Duration::from_millis(25));
        provider.record_answered_probe(Duration::from_millis(40));
        provider.record_unanswered_probe();

        let summary = Summary {
            floor_ms: 25,
            count: 2,
        };
        assert_eq!(provider.probe_times(), Some(summary));
        assert_eq!(provider.last_probe_ms(), Some(40));
    }

    #[test]
    fn the_two_gates_are_read_apart() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        assert!(!provider.is_healthy(), "born unprobed");
        assert!(!provider.serving_wrong_data(), "born unjudged");
        provider.set_health(true);
        provider.record_integrity(Verdict::Divergence, 10);
        assert!(provider.is_healthy());
        assert!(provider.serving_wrong_data());
        provider.quarantine(HealthSignal::Probe);
        provider.record_integrity(Verdict::Match, 11);
        assert!(!provider.is_healthy());
        assert!(!provider.serving_wrong_data());
    }

    #[test]
    fn every_verdict_survives_the_slot() {
        let pool = pool(&["a"]);
        let provider = &pool.snapshot()[0];
        for verdict in [
            Verdict::Match,
            Verdict::Stale,
            Verdict::Divergence,
            Verdict::Unknown,
        ] {
            provider.record_integrity(verdict, 7);
            assert_eq!(provider.last_verdict(), Some((verdict, 7)));
        }
    }

    #[test]
    fn a_provider_never_judged_has_no_verdict() {
        let pool = pool(&["a"]);
        assert_eq!(pool.snapshot()[0].last_verdict(), None);
    }

    #[test]
    fn providers_are_born_ineligible() {
        let pool = pool(&["a", "b"]);
        assert!(
            pool.snapshot()
                .iter()
                .all(|provider| !provider.is_eligible())
        );
        assert!(pool.next_eligible().is_none());
    }

    #[test]
    fn empty_pool_selects_nothing() {
        assert!(pool(&[]).next_eligible().is_none());
    }

    #[test]
    fn single_eligible_provider_is_always_picked() {
        let pool = pool(&["a", "b", "c"]);
        pool.snapshot()[1].set_health(true);
        for _ in 0..10 {
            assert_eq!(pool.next_eligible().expect("one eligible").id, "b");
        }
    }

    /// Selections racing on the cursor may sample the same index more
    /// than once within one lap — a lap of samples is not a lap of
    /// providers. The eligible provider must be found regardless.
    #[test]
    fn a_lone_eligible_provider_is_always_found_under_contention() {
        let pool = std::sync::Arc::new(pool(&["dead", "live"]));
        pool.snapshot()[1].set_health(true);

        let threads: Vec<_> = (0..8)
            .map(|_| {
                let pool = pool.clone();
                std::thread::spawn(move || {
                    for _ in 0..100_000 {
                        assert!(
                            pool.next_eligible().is_some(),
                            "an eligible provider exists and must be found"
                        );
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("selection thread");
        }
    }

    #[test]
    fn an_added_provider_is_selected_once_eligible() {
        let pool = pool(&["a"]);
        pool.snapshot()[0].set_health(true);
        let added = pool.add(Provider::from_marketplace(
            Address::repeat_byte(0xbb),
            EntityKey::repeat_byte(0x01),
            20_000,
        ));
        assert_eq!(added.id, format!("{:#x}", Address::repeat_byte(0xbb)));
        assert_eq!(added.url.as_str(), "http://127.0.0.1:20000/");
        for _ in 0..4 {
            assert_eq!(pool.next_eligible().expect("a is eligible").id, "a");
        }

        added.set_health(true);
        let ids: Vec<String> = (0..4)
            .map(|_| pool.next_eligible().expect("both eligible").id.clone())
            .collect();
        assert!(ids.contains(&"a".to_string()), "{ids:?}");
        assert!(ids.contains(&added.id), "{ids:?}");
    }

    /// Other threads keep selecting while a provider is removed. A
    /// selection loads the list once, when it starts, so every selection
    /// that starts after `remove` returns works on the new list and
    /// cannot pick the removed provider.
    #[test]
    fn a_removed_provider_is_never_selected_again() {
        let pool = std::sync::Arc::new(pool(&["a", "b"]));
        for provider in pool.snapshot().iter() {
            provider.set_health(true);
        }
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let pool = pool.clone();
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        pool.next_eligible();
                    }
                })
            })
            .collect();

        let removed = pool.remove("b").expect("b was a member");
        assert_eq!(removed.id, "b");
        assert!(removed.is_eligible(), "the entry itself is untouched");
        for _ in 0..1_000 {
            assert_eq!(pool.next_eligible().expect("a remains").id, "a");
        }
        assert!(pool.remove("b").is_none(), "removed twice");

        stop.store(true, Ordering::Relaxed);
        for thread in threads {
            thread.join().expect("selection thread");
        }
    }

    #[test]
    fn an_unparsable_url_names_its_provider() {
        let providers = vec![
            config::Provider {
                id: "good".into(),
                url: "http://127.0.0.1:1".into(),
            },
            config::Provider {
                id: "broken".into(),
                url: "http://".into(),
            },
        ];
        let error = Pool::new(&providers).expect_err("must refuse");
        assert_eq!(error.id, "broken");
        assert!(error.to_string().contains("broken"), "{error}");
        assert!(error.to_string().contains("http://"), "{error}");
    }

    #[test]
    fn a_streak_of_agreeing_results_flips_eligibility() {
        let pool = pool(&["a"]);
        let provider = pool.snapshot()[0].clone();

        provider.record_health(true, 3, HealthSignal::Probe);
        provider.record_health(true, 3, HealthSignal::Probe);
        assert!(!provider.is_eligible(), "two of three is not admission");
        provider.record_health(true, 3, HealthSignal::Probe);
        assert!(provider.is_eligible());

        provider.record_health(false, 3, HealthSignal::Probe);
        provider.record_health(false, 3, HealthSignal::Probe);
        assert!(provider.is_eligible(), "still in rotation until the third");
        provider.record_health(false, 3, HealthSignal::Probe);
        assert!(!provider.is_eligible());
    }

    #[test]
    fn one_disagreeing_result_restarts_the_streak() {
        let pool = pool(&["a"]);
        let provider = pool.snapshot()[0].clone();

        provider.record_health(false, 3, HealthSignal::Probe);
        provider.record_health(false, 3, HealthSignal::Probe);
        provider.record_health(true, 3, HealthSignal::Probe);
        assert_eq!(
            provider.health_streak.load(Ordering::Relaxed),
            1,
            "a success wipes the failures rather than counting against them"
        );
        provider.record_health(false, 3, HealthSignal::Probe);
        provider.record_health(false, 3, HealthSignal::Probe);
        assert_eq!(provider.health_streak.load(Ordering::Relaxed), -2);
    }

    #[test]
    fn quarantine_evicts_at_once_and_recovery_starts_from_zero() {
        let pool = pool(&["a"]);
        let provider = pool.snapshot()[0].clone();
        for _ in 0..5 {
            provider.record_health(true, 3, HealthSignal::Probe);
        }
        assert!(provider.is_eligible());

        provider.quarantine(HealthSignal::Chain);
        assert!(!provider.is_eligible(), "no failure streak needed");
        assert_eq!(
            provider.health_streak.load(Ordering::Relaxed),
            0,
            "the old success streak must not survive"
        );

        // Which is what makes readmission take a full flip_after again.
        provider.record_health(true, 3, HealthSignal::Probe);
        provider.record_health(true, 3, HealthSignal::Probe);
        assert!(!provider.is_eligible());
        provider.record_health(true, 3, HealthSignal::Probe);
        assert!(provider.is_eligible());
    }

    #[test]
    fn round_robin_is_even_over_the_eligible() {
        let pool = pool(&["a", "b", "c", "d"]);
        // Only the outer two are in rotation; the ineligible middle must
        // not skew the split.
        pool.snapshot()[0].set_health(true);
        pool.snapshot()[3].set_health(true);
        let mut picks = std::collections::HashMap::new();
        for _ in 0..100 {
            let id = pool.next_eligible().expect("eligible exist").id.clone();
            *picks.entry(id).or_insert(0) += 1;
        }
        assert_eq!(picks["a"], 50, "{picks:?}");
        assert_eq!(picks["d"], 50, "{picks:?}");
    }
}
