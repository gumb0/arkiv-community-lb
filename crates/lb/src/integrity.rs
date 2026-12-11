//! What an integrity round says about a provider. The checker itself
//! comes with the round; these are the words the pool entry records.

/// One provider's verdict from one round. Only a match lifts an
/// integrity quarantine; only a divergence, once confirmed, sets one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Both reads answered and both agreed with the reference.
    Match,
    /// Behind the chain: no block at the finalized height yet. The lag
    /// path's business, not integrity's.
    Stale,
    /// Different from the reference in either read, or an answer over
    /// the size cap. From one look it is
    /// provisional; a round records it only once a second look agrees
    /// with the first. The evidence event says which read.
    Divergence,
    /// Nothing could be judged: the reference or the provider did not
    /// answer.
    Unknown,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Stale => "stale",
            Self::Divergence => "divergence",
            Self::Unknown => "unknown",
        }
    }
}

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures::StreamExt;
use tokio::sync::watch;

use crate::{
    chain::{
        ChainReader,
        reader::{BlockAt, BlockFields, ReadError, Reader},
        records::{ArkivEntity, EntityKey, PAYLOAD_ATTRIBUTE},
    },
    config,
    pool::{Pool, Provider},
    sample_keys::{SampleKey, SampleKeys},
};

/// Provider reads in flight at once, the probe sweep's bound.
const CONCURRENT_READS: usize = 16;

/// The most bytes a provider's answer to a check may have. The honest
/// bound is far below it: a payload is at most 128 KiB, so an entity
/// is under 300 KiB as hex, and a block's
/// transaction list is 66 bytes a hash. A round holds at most
/// `CONCURRENT_READS` answers at once, 64 MiB at this cap.
pub const RESPONSE_CAP: usize = 4 * 1024 * 1024;

/// The chain's block time, which turns the confirm wait into blocks.
/// A sampled entity must live past the head by the confirm wait in
/// blocks plus `SETTLE_MARGIN_BLOCKS`. On a chain with faster blocks
/// that covers less time than the confirm wait, and the entity may
/// expire before the second look. That only costs a round with no
/// entity judged: the second look re-reads the reference and sees the
/// entity as gone.
const BLOCK_SECONDS: u64 = 2;

/// Blocks past the head a sampled entity must still live, on top of the
/// confirm wait in blocks: neither the round's reads nor the second
/// look may land on its expiry.
const SETTLE_MARGIN_BLOCKS: u64 = 30;

/// One provider checked on demand, the way a round checks the fleet:
/// what the marketplace agent holds to check a newcomer at its
/// admission, without the checker's reference type in its signature.
pub trait IntegrityCheck: Send + Sync {
    /// The future comes boxed: a trait object cannot return the unnamed
    /// type an `async fn` would, and one allocation per admission is
    /// nothing.
    fn check(&self, provider: Arc<Provider>) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl<R: ChainReader + 'static> IntegrityCheck for IntegrityChecker<R> {
    fn check(&self, provider: Arc<Provider>) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        // Pinned because a future must not move once polled.
        Box::pin(self.round_over(vec![provider]))
    }
}

/// The integrity checker: one round every interval over the providers
/// whose health is fine, each round two reads per provider at the
/// reference's finalized height, compared against the reference's own,
/// and one verdict per provider recorded on its entry
/// (`docs/INTEGRITY.md`).
pub struct IntegrityChecker<R> {
    pool: Arc<Pool>,
    /// The client providers are read with, the probe client; the
    /// reference has its own reader.
    client: reqwest::Client,
    reference: R,
    config: config::Integrity,
    /// Provider reads are a block and an entity, heavier than a probe,
    /// so they get the client's timeout, not the probe's.
    attempt_timeout: Duration,
    /// The Monitor's: the first round waits for the boot window.
    ready: Arc<AtomicBool>,
    /// The page of keys to sample from.
    keys: Arc<SampleKeys>,
}

/// One provider's verdict from one look, and the two answers that
/// disagreed when it is a divergence.
struct Finding {
    provider: Arc<Provider>,
    verdict: Verdict,
    evidence: Option<Evidence>,
}

/// What the reference and the provider answered where they differed:
/// the evidence a confirmed divergence is logged with.
enum Evidence {
    Block {
        reference: Box<BlockFields>,
        /// `None` when the provider answered that it has no such block.
        provider: Option<Box<BlockFields>>,
    },
    Entity {
        key: EntityKey,
        reference: Box<ArkivEntity>,
        /// `None` when the provider answered that it has no such entity.
        provider: Option<Box<ArkivEntity>>,
    },
    /// The answer to this read was over the size cap, so there is no
    /// answer to show.
    TooLarge { read: &'static str },
    /// The provider answered this read with something that is not the
    /// block or the entity; `answer` says what.
    Unusable { read: &'static str, answer: String },
}

/// Why a provider's read gave nothing to compare.
enum ReadFailure {
    /// A timeout or a failed connection: unknown, since liveness is
    /// the health check's job.
    Error,
    /// The provider answered, with a JSON-RPC error, a bad status, or
    /// a body that does not decode. The reference answers the same
    /// read, and a node that fails every request fails its probes
    /// too. As unknown, such an answer to these reads alone would be a
    /// way past every round.
    Unusable(String),
    /// An answer over the size cap: the reference's answer to the same
    /// read fits with room to spare, so this is not the data, and as
    /// unknown it would let a provider pad its way past every round.
    TooLarge,
}

/// What the reference answered this round: its finalized block, and
/// the sampled entity as it has it at its head. The block is the same
/// read for every provider; the entity is comparable because it is
/// settled: last changed at or before the finalized height, which
/// every provider in rotation has, so a provider's answer at its own
/// head must be the same whatever block either side is at.
struct Expected {
    finalized: BlockFields,
    key: EntityKey,
    /// `Err` when the reference's entity read failed, or the entity
    /// turned out not settled: the entity is unknown for every
    /// provider this round; the block is still judged.
    entity: Result<ArkivEntity, ()>,
}

/// The fields of two blocks that differ, each with both values, as a
/// log field: a divergence can be in any compared field, and the ones
/// that agree would say nothing.
fn block_differences(reference: &BlockFields, provider: &BlockFields) -> String {
    let mut differing = Vec::new();
    let mut field = |name: &str, ours: &dyn std::fmt::Display, theirs: &dyn std::fmt::Display| {
        differing.push(format!("{name} reference={ours} provider={theirs}"));
    };
    if reference.hash != provider.hash {
        field("hash", &reference.hash, &provider.hash);
    }
    if reference.parent_hash != provider.parent_hash {
        field("parentHash", &reference.parent_hash, &provider.parent_hash);
    }
    if reference.state_root != provider.state_root {
        field("stateRoot", &reference.state_root, &provider.state_root);
    }
    if reference.transactions_root != provider.transactions_root {
        field(
            "transactionsRoot",
            &reference.transactions_root,
            &provider.transactions_root,
        );
    }
    if reference.receipts_root != provider.receipts_root {
        field(
            "receiptsRoot",
            &reference.receipts_root,
            &provider.receipts_root,
        );
    }
    if reference.transactions != provider.transactions {
        let (ours, theirs) = (&reference.transactions, &provider.transactions);
        let first = ours
            .iter()
            .zip(theirs)
            .position(|(a, b)| a != b)
            .unwrap_or(ours.len().min(theirs.len()));
        differing.push(format!(
            "transactions reference={} provider={} first difference at {first}",
            ours.len(),
            theirs.len()
        ));
    }
    differing.join("; ")
}

/// An entity as a log field: every attribute in full but the payload,
/// which is its hash, since a payload can be large and a hash says
/// whether two differ.
fn describe(entity: Option<&ArkivEntity>) -> String {
    let Some(entity) = entity else {
        return "no such entity".to_owned();
    };
    let attributes: Vec<String> = entity
        .attributes
        .iter()
        .filter(|attribute| attribute.name != PAYLOAD_ATTRIBUTE)
        .map(|attribute| {
            format!(
                "{}:{}={}",
                attribute.name, attribute.type_tag, attribute.value
            )
        })
        .collect();
    let payload = match entity.payload() {
        Some(payload) => format!("{:#x}", alloy_primitives::keccak256(&payload)),
        None => "none".to_owned(),
    };
    format!(
        "creator {:#x} expires {} attributes [{}] payload hash {}",
        entity.creator,
        entity.expires_at,
        attributes.join(", "),
        payload
    )
}

/// Whether the key's entity is settled at `finalized` and lives past
/// `until`: created and last written at or before the finalized
/// height, so every provider that has that block has this version of
/// it, and not expiring before the round is over. What the page said
/// when it was read; the reference's read of the round says whether it
/// still holds.
fn settled(key: &SampleKey, finalized: u64, until: u64) -> bool {
    key.created_at <= finalized && key.updated_at <= finalized && key.expires_at > until
}

/// What a provider answered.
struct Answers {
    provider: Arc<Provider>,
    block: Result<Option<BlockFields>, ReadFailure>,
    /// `None` when the provider answered that it has no such entity.
    entity: Result<Option<ArkivEntity>, ReadFailure>,
}

impl<R: ChainReader> IntegrityChecker<R> {
    pub fn new(
        pool: Arc<Pool>,
        client: reqwest::Client,
        reference: R,
        config: config::Integrity,
        attempt_timeout: Duration,
        ready: Arc<AtomicBool>,
        keys: Arc<SampleKeys>,
    ) -> Self {
        Self {
            pool,
            client,
            reference,
            config,
            attempt_timeout,
            ready,
            keys,
        }
    }

    /// Rounds until shutdown: the first as soon as the boot window
    /// closes, so a restart, which forgets the verdicts, does not serve
    /// a known liar for a whole interval; then every interval.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut waiting = tokio::time::interval(Duration::from_millis(200));
        loop {
            tokio::select! {
                _ = waiting.tick() => {
                    if self.ready.load(Ordering::Relaxed) {
                        break;
                    }
                }
                _ = shutdown.changed() => return,
            }
        }
        let mut tick = tokio::time::interval(self.config.interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => self.round().await,
                _ = shutdown.changed() => return,
            }
        }
    }

    /// One round: the reference's finalized block, a key settled at
    /// that height, the reference's entity at its head, every healthy
    /// provider read at once, the block at the finalized height and
    /// the entity at the provider's head, the comparisons, a second
    /// look at any mismatch, and a verdict per provider.
    pub async fn round(&self) {
        let providers: Vec<Arc<Provider>> = self
            .pool
            .snapshot()
            .iter()
            .filter(|provider| provider.is_healthy())
            .cloned()
            .collect();
        self.round_over(providers).await;
    }

    /// A round over the given providers: the whole healthy fleet on the
    /// timer, one newcomer at its admission.
    async fn round_over(&self, providers: Vec<Arc<Provider>>) {
        if providers.is_empty() {
            tracing::info!("integrity round: no healthy provider to check");
            return;
        }
        let Some(finalized) = self.finalized_block().await else {
            tracing::info!(
                providers = providers.len(),
                "integrity round: the reference could not be read, nobody is judged"
            );
            return;
        };
        // Keys too new for the height count: they can be picked at a
        // later round.
        let until = finalized.number + self.settle_margin();
        self.keys
            .load_if_due(&self.reference, finalized.number, until)
            .await;
        let Some(key) = self.pick_key(finalized.number) else {
            tracing::info!(
                providers = providers.len(),
                "integrity round: no live key to sample, nobody is judged"
            );
            return;
        };

        let entity = match self.reference_entity(key, finalized.number).await {
            Ok(entity) if self.outlives_the_round(key, entity.expires_at).await => Ok(entity),
            _ => Err(()),
        };
        let expected = Expected {
            finalized,
            key,
            entity,
        };

        let height = expected.finalized.number;
        let mut findings = self.check(&providers, &expected).await;
        self.confirm(&mut findings, expected).await;
        self.record(&findings, height);
    }

    /// A divergence from one look is looked at again after a wait, and
    /// only a second mismatch counts: one wrong read is not a verdict.
    /// Both sides are asked again. The block is the round's, since a
    /// finalized height does not change; the entity is read anew from
    /// the reference, which says whether it is still settled, since a
    /// write landing between the first look's two reads is the one
    /// honest way for them to differ. The second look is the finding,
    /// whatever it said: a confirmed divergence is logged with the
    /// answers the verdict rests on.
    async fn confirm(&self, findings: &mut [Finding], mut expected: Expected) {
        let doubtful: Vec<Arc<Provider>> = findings
            .iter()
            .filter(|finding| finding.verdict == Verdict::Divergence)
            .map(|finding| finding.provider.clone())
            .collect();
        if doubtful.is_empty() {
            return;
        }
        tokio::time::sleep(self.config.confirm_after).await;
        expected.entity = self
            .reference_entity(expected.key, expected.finalized.number)
            .await;
        for second in self.check(&doubtful, &expected).await {
            let first = findings
                .iter_mut()
                .find(|finding| Arc::ptr_eq(&finding.provider, &second.provider))
                .expect("the same providers were asked");
            *first = second;
        }
    }

    /// Every verdict onto its provider's entry, one line per provider
    /// and one per round.
    fn record(&self, findings: &[Finding], height: u64) {
        let mut counts = [0usize; 4];
        for finding in findings {
            let provider = &finding.provider;
            let verdict = finding.verdict;
            match verdict {
                Verdict::Match => {
                    tracing::debug!(provider = %provider.id, height, "integrity: match");
                }
                Verdict::Stale | Verdict::Unknown => {
                    tracing::info!(provider = %provider.id, height, verdict = verdict.as_str(), "integrity");
                }
                // The evidence is the event: both answers side by side,
                // held at the moment of the verdict and logged whole.
                Verdict::Divergence => match finding
                    .evidence
                    .as_ref()
                    .expect("a divergence carries the answers that differed")
                {
                    Evidence::Block {
                        reference,
                        provider: served,
                    } => tracing::warn!(
                        provider = %provider.id,
                        agreement = provider.agreement_id().map(|id| format!("{id:#x}")),
                        height,
                        probed_head = provider.last_height(),
                        check = "block",
                        reference_hash = %reference.hash,
                        provider_hash = served.as_ref().map(|block| format!("{:#x}", block.hash)),
                        differing = match served {
                            Some(served) => block_differences(reference, served),
                            None => "no such block".to_owned(),
                        },
                        "integrity: divergence confirmed"
                    ),
                    Evidence::Entity {
                        key,
                        reference,
                        provider: served,
                    } => tracing::warn!(
                        provider = %provider.id,
                        agreement = provider.agreement_id().map(|id| format!("{id:#x}")),
                        height,
                        probed_head = provider.last_height(),
                        check = "entity",
                        key = %key,
                        reference = describe(Some(reference)),
                        served = describe(served.as_deref()),
                        "integrity: divergence confirmed"
                    ),
                    Evidence::TooLarge { read } => tracing::warn!(
                        provider = %provider.id,
                        agreement = provider.agreement_id().map(|id| format!("{id:#x}")),
                        height,
                        probed_head = provider.last_height(),
                        check = read,
                        cap = RESPONSE_CAP,
                        "integrity: divergence confirmed, the answer was over the size cap"
                    ),
                    Evidence::Unusable { read, answer } => tracing::warn!(
                        provider = %provider.id,
                        agreement = provider.agreement_id().map(|id| format!("{id:#x}")),
                        height,
                        probed_head = provider.last_height(),
                        check = read,
                        answer,
                        "integrity: divergence confirmed, the answer was not the data"
                    ),
                },
            }
            counts[verdict as usize] += 1;
            provider.record_integrity(verdict, height);
        }
        tracing::info!(
            height,
            matched = counts[Verdict::Match as usize],
            stale = counts[Verdict::Stale as usize],
            diverged = counts[Verdict::Divergence as usize],
            unknown = counts[Verdict::Unknown as usize],
            "integrity round"
        );
    }

    /// The reference's finalized block, the height everything in a
    /// round is read at.
    async fn finalized_block(&self) -> Option<BlockFields> {
        match self.reference.block(BlockAt::Finalized).await {
            Ok(Some(block)) => Some(block),
            Ok(None) => {
                tracing::warn!("integrity: the reference has no finalized block");
                None
            }
            Err(error) => {
                tracing::warn!(%error, "integrity: the finalized block could not be read");
                None
            }
        }
    }

    /// Blocks past a block an entity must live for a read there, and
    /// the second look after it, to find it.
    fn settle_margin(&self) -> u64 {
        self.config.confirm_after.as_secs().div_ceil(BLOCK_SECONDS) + SETTLE_MARGIN_BLOCKS
    }

    /// One key to read this round, at random among the page's keys
    /// whose entities are settled at the finalized height, as the page
    /// knew them: the pick only has to be one a provider cannot
    /// predict. A key changed since, or expiring soon, would not be
    /// wrong, only useless: the reference's read would find it not
    /// settled and judge nobody.
    fn pick_key(&self, finalized: u64) -> Option<EntityKey> {
        let until = finalized + self.settle_margin();
        self.keys.pick(|key| settled(key, finalized, until))
    }

    /// The sampled entity as the reference has it at its head, which
    /// every provider's answer is compared with. Only a settled entity
    /// is: one last written at or before the finalized height, so every
    /// provider in rotation has this version of it. Otherwise the
    /// entity is judged for nobody this round, which no provider can
    /// bring about, since the reference decides it.
    async fn reference_entity(&self, key: EntityKey, finalized: u64) -> Result<ArkivEntity, ()> {
        let entity = self.reference.entity(key).await.map_err(|error| {
            tracing::warn!(%error, "integrity: the reference's entity could not be read, no entity is judged");
        })?;
        match entity {
            None => {
                tracing::info!(%key, "integrity: the sampled entity is gone, no entity is judged");
                Err(())
            }
            Some(entity) if entity.updated_at > finalized => {
                tracing::info!(
                    %key,
                    updated_at = entity.updated_at,
                    finalized,
                    "integrity: the sampled entity changed since the finalized height, no entity is judged"
                );
                Err(())
            }
            Some(entity) => Ok(entity),
        }
    }

    /// Whether the first look's entity lives past the reference's head
    /// by the margin, which covers both looks. The entity read carries
    /// no block number, so the head is read after it, and is never
    /// older than the entity it bounds.
    async fn outlives_the_round(&self, key: EntityKey, expires_at: u64) -> bool {
        let head = match self.reference.block_number().await {
            Ok(head) => head,
            Err(error) => {
                tracing::warn!(%error, "integrity: the reference's head could not be read, no entity is judged");
                return false;
            }
        };
        let outlives = expires_at > head + self.settle_margin();
        if !outlives {
            tracing::info!(
                %key,
                expires_at,
                head,
                "integrity: the sampled entity expires too soon, no entity is judged"
            );
        }
        outlives
    }

    /// Every provider read at once, then the comparison.
    async fn check(&self, providers: &[Arc<Provider>], expected: &Expected) -> Vec<Finding> {
        futures::stream::iter(providers.iter().cloned())
            .map(|provider| async move {
                // Health can go during a round, most of all in the
                // wait before the second look. What an unhealthy
                // provider answers is the probes' to judge, so it is
                // not asked.
                if !provider.is_healthy() {
                    return Finding {
                        provider,
                        verdict: Verdict::Unknown,
                        evidence: None,
                    };
                }
                let answer = self.ask(provider, expected).await;
                let (verdict, evidence) = judge(&answer, expected);
                Finding {
                    provider: answer.provider,
                    verdict,
                    evidence,
                }
            })
            .buffer_unordered(CONCURRENT_READS)
            .collect()
            .await
    }

    /// One provider's two reads: the block at the finalized height, and
    /// the entity at the provider's own head.
    /// The reader is the shared client, which holds the connections,
    /// with this provider's URL and the attempt timeout: cheap to make,
    /// and made once per provider per look.
    async fn ask(&self, provider: Arc<Provider>, expected: &Expected) -> Answers {
        let reader = Reader::new(
            self.client.clone(),
            provider.url.clone(),
            None,
            self.attempt_timeout,
        )
        .with_response_cap(RESPONSE_CAP);
        let height = expected.finalized.number;
        let block = reader
            .block(BlockAt::Number(height))
            .await
            .map_err(|error| read_failure(&provider, "block", &error));
        let entity = reader
            .entity(expected.key)
            .await
            .map_err(|error| read_failure(&provider, "entity", &error));
        Answers {
            provider,
            block,
            entity,
        }
    }
}

/// Logs a provider's failed read and says what it means for the verdict.
fn read_failure(provider: &Provider, read: &'static str, error: &ReadError) -> ReadFailure {
    tracing::debug!(provider = %provider.id, read, %error, "integrity: a read failed");
    // The provider wrote these texts, and the evidence is logged at
    // every round it stays out, so only their start is kept.
    let start = |text: &str| text.chars().take(EVIDENCE_TEXT).collect::<String>();
    match error {
        ReadError::TooLarge { .. } => ReadFailure::TooLarge,
        ReadError::Rpc { code, message } => {
            ReadFailure::Unusable(format!("a JSON-RPC error: {code} {}", start(message)))
        }
        ReadError::Status(status) => ReadFailure::Unusable(format!("status {status}")),
        ReadError::Unexpected(shape) => {
            ReadFailure::Unusable(format!("an unexpected shape: {}", start(shape)))
        }
        ReadError::Transport(_) => ReadFailure::Error,
    }
}

/// How many characters of a provider's own text go into the evidence.
const EVIDENCE_TEXT: usize = 200;

/// The outcome from what the provider and the reference answered. One
/// look's verdict, and the two answers that differed when it is a
/// divergence. Only both reads answered and agreed is a match; stale
/// wins over unknown, since it says something.
fn judge(answer: &Answers, expected: &Expected) -> (Verdict, Option<Evidence>) {
    match judge_block(answer, &expected.finalized) {
        (Verdict::Match, _) => judge_entity(answer, expected),
        other => other,
    }
}

/// The verdict of the block read alone.
fn judge_block(answer: &Answers, finalized: &BlockFields) -> (Verdict, Option<Evidence>) {
    let block = match &answer.block {
        Err(ReadFailure::Error) => return (Verdict::Unknown, None),
        Err(ReadFailure::TooLarge) => {
            return (
                Verdict::Divergence,
                Some(Evidence::TooLarge { read: "block" }),
            );
        }
        // Not what lag looks like: a node that has no such block yet
        // answers null, below.
        Err(ReadFailure::Unusable(unusable)) => {
            return (
                Verdict::Divergence,
                Some(Evidence::Unusable {
                    read: "block",
                    answer: unusable.clone(),
                }),
            );
        }
        Ok(None) => {
            return match answer.provider.last_height() {
                // Its probes reported a head at or past the finalized
                // height, and it says it has no block there: it refused
                // a block older than its own head. This is not lag.
                // Counted as stale, it would let a provider avoid ever
                // being judged.
                Some(probed) if probed >= finalized.number => (
                    Verdict::Divergence,
                    Some(Evidence::Block {
                        reference: Box::new(finalized.clone()),
                        provider: None,
                    }),
                ),
                _ => (Verdict::Stale, None),
            };
        }
        Ok(Some(block)) => block,
    };
    if block == finalized {
        (Verdict::Match, None)
    } else {
        (
            Verdict::Divergence,
            Some(Evidence::Block {
                reference: Box::new(finalized.clone()),
                provider: Some(Box::new(block.clone())),
            }),
        )
    }
}

/// The verdict of the entity read alone.
fn judge_entity(answer: &Answers, expected: &Expected) -> (Verdict, Option<Evidence>) {
    // With no entity from the reference, no entity is judged.
    let Ok(reference) = &expected.entity else {
        return (Verdict::Unknown, None);
    };
    let served = match &answer.entity {
        Err(ReadFailure::Error) => return (Verdict::Unknown, None),
        Err(ReadFailure::TooLarge) => {
            return (
                Verdict::Divergence,
                Some(Evidence::TooLarge { read: "entity" }),
            );
        }
        Err(ReadFailure::Unusable(unusable)) => {
            return (
                Verdict::Divergence,
                Some(Evidence::Unusable {
                    read: "entity",
                    answer: unusable.clone(),
                }),
            );
        }
        Ok(served) => served,
    };
    if served
        .as_ref()
        .is_some_and(|served| same_entity(served, reference))
    {
        (Verdict::Match, None)
    } else {
        (
            Verdict::Divergence,
            Some(Evidence::Entity {
                key: expected.key,
                reference: Box::new(reference.clone()),
                provider: served.clone().map(Box::new),
            }),
        )
    }
}

/// Whether two answers are the same entity. Attributes are compared
/// by name, not in the order each node rendered them, so a client
/// version that renders them in another order is not a divergence.
/// Names are unique per entity, so the name alone orders them.
fn same_entity(served: &ArkivEntity, reference: &ArkivEntity) -> bool {
    fn sorted(entity: &ArkivEntity) -> ArkivEntity {
        let mut entity = entity.clone();
        entity.attributes.sort_by(|a, b| a.name.cmp(&b.name));
        entity
    }
    sorted(served) == sorted(reference)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::records::ArkivAttribute;
    use alloy_primitives::{Address, B256};

    #[test]
    fn a_long_error_text_from_a_provider_is_cut_in_the_evidence() {
        let provider = Provider::from_marketplace(Address::ZERO, EntityKey::ZERO, 1);
        let error = ReadError::Rpc {
            code: -32000,
            // Two bytes each: a cut by bytes could land inside a
            // character.
            message: "é".repeat(10_000),
        };
        let ReadFailure::Unusable(answer) = read_failure(&provider, "entity", &error) else {
            panic!("an error answer is unusable");
        };
        assert!(answer.starts_with("a JSON-RPC error: -32000 é"), "{answer}");
        assert_eq!(answer.matches('é').count(), EVIDENCE_TEXT);
    }

    #[test]
    fn block_evidence_names_only_the_fields_that_differ() {
        let reference = BlockFields {
            number: 7,
            hash: B256::repeat_byte(0x01),
            parent_hash: B256::repeat_byte(0x02),
            state_root: B256::repeat_byte(0x03),
            transactions_root: B256::repeat_byte(0x04),
            receipts_root: B256::repeat_byte(0x05),
            transactions: vec![B256::repeat_byte(0x10), B256::repeat_byte(0x11)],
        };
        let mut provider = reference.clone();
        provider.receipts_root = B256::repeat_byte(0x55);
        provider.transactions[1] = B256::repeat_byte(0x99);
        let differing = block_differences(&reference, &provider);
        assert!(
            differing.contains("receiptsRoot reference=0x0505"),
            "{differing}"
        );
        assert!(differing.contains("provider=0x5555"), "{differing}");
        assert!(
            differing.contains("transactions reference=2 provider=2 first difference at 1"),
            "{differing}"
        );
        assert!(
            !differing.contains("stateRoot"),
            "an equal field is not named: {differing}"
        );
        assert!(!differing.contains("hash reference"), "{differing}");
    }

    #[test]
    fn a_transaction_list_cut_short_differs_where_it_ends() {
        let reference = BlockFields {
            number: 7,
            hash: B256::repeat_byte(0x01),
            parent_hash: B256::repeat_byte(0x02),
            state_root: B256::repeat_byte(0x03),
            transactions_root: B256::repeat_byte(0x04),
            receipts_root: B256::repeat_byte(0x05),
            transactions: vec![B256::repeat_byte(0x10), B256::repeat_byte(0x11)],
        };
        let mut provider = reference.clone();
        provider.transactions.pop();
        assert_eq!(
            block_differences(&reference, &provider),
            "transactions reference=2 provider=1 first difference at 1"
        );
        assert_eq!(block_differences(&reference, &reference), "");
    }

    #[test]
    fn evidence_names_every_attribute_and_hashes_the_payload() {
        let row = ArkivEntity {
            key: EntityKey::repeat_byte(0x11),
            creator: crate::chain::records::Address::repeat_byte(0x22),
            created_at: 5,
            updated_at: 5,
            expires_at: 900,
            attributes: vec![
                ArkivAttribute {
                    name: "kind".into(),
                    type_tag: "str".into(),
                    value: serde_json::json!("rpc.offer"),
                },
                ArkivAttribute {
                    name: "payload".into(),
                    type_tag: "bytes".into(),
                    value: serde_json::json!("0x010203"),
                },
            ],
        };
        let described = describe(Some(&row));
        assert!(described.contains("kind:str=\"rpc.offer\""), "{described}");
        assert!(described.contains("expires 900"), "{described}");
        assert!(
            described.contains(&format!("{:#x}", alloy_primitives::keccak256([1u8, 2, 3]))),
            "{described}"
        );
        assert!(
            !described.contains("0x010203"),
            "the payload itself is not logged"
        );
        assert_eq!(describe(None), "no such entity");
    }

    #[test]
    fn the_same_entity_with_its_attributes_in_another_order_is_a_match() {
        let attribute = |name: &str, value: &str| ArkivAttribute {
            name: name.into(),
            type_tag: "str".into(),
            value: serde_json::json!(value),
        };
        let reference_row = ArkivEntity {
            key: EntityKey::repeat_byte(0x11),
            creator: crate::chain::records::Address::repeat_byte(0x22),
            created_at: 5,
            updated_at: 5,
            expires_at: 900,
            attributes: vec![attribute("kind", "rpc.offer"), attribute("lb", "0x01")],
        };
        let mut reordered = reference_row.clone();
        reordered.attributes.reverse();
        let mut changed = reordered.clone();
        changed.attributes[0].value = serde_json::json!("0x02");

        let finalized = BlockFields {
            number: 7,
            hash: B256::repeat_byte(0x01),
            parent_hash: B256::repeat_byte(0x02),
            state_root: B256::repeat_byte(0x03),
            transactions_root: B256::repeat_byte(0x04),
            receipts_root: B256::repeat_byte(0x05),
            transactions: vec![],
        };
        let expected = Expected {
            finalized: finalized.clone(),
            key: reference_row.key,
            entity: Ok(reference_row),
        };
        let pool = Pool::new(&[config::Provider {
            id: "node".into(),
            url: "http://127.0.0.1:1/".into(),
        }])
        .expect("a valid url");
        let provider = pool.snapshot()[0].clone();
        let answers = |row: ArkivEntity| Answers {
            provider: provider.clone(),
            block: Ok(Some(finalized.clone())),
            entity: Ok(Some(row)),
        };

        assert_eq!(judge(&answers(reordered), &expected).0, Verdict::Match);
        // The order is forgiven, a value is not.
        let (verdict, evidence) = judge(&answers(changed), &expected);
        assert_eq!(verdict, Verdict::Divergence);
        assert!(matches!(evidence, Some(Evidence::Entity { .. })));
    }
}
