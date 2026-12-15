//! The integrity checker over fakes: a fake chain as the reference,
//! fake providers serving it, one verdict per provider per round.
//! Millisecond waits and condition polling, never paused time with
//! real sockets.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use lb::{
    chain::{
        ChainWriter,
        reader::PAGE_LIMIT,
        records::{
            Agreement, AttributeValue, Attributes, EntityKey, PAYLOAD_ATTRIBUTE, Record, Wei,
        },
        writer::{Delete, Expiry, Patch},
    },
    config,
    integrity::{IntegrityCheck, IntegrityChecker, Verdict},
    pool::{HealthSignal, Pool, Provider},
    sample_keys::SampleKeys,
};
use tokio::sync::watch;

mod common;
use common::{
    fake_chain::{FINALITY_LAG, FakeChain},
    fake_provider::{FakeProvider, Unusable, rpc_provider_on},
};

const CHAIN_ID: u64 = 1337;
/// Long enough that the timer never fires during a test: the tests
/// call `round()` themselves, and the one test of the timer only
/// watches for the first round.
const INTERVAL: Duration = Duration::from_secs(3600);
const CONFIRM_AFTER: Duration = Duration::from_millis(300);
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(500);

/// A chain with one entity on it, `n` honest providers at its head, a
/// pool that holds them as healthy, and a checker over the chain.
struct Fleet {
    chain: FakeChain,
    providers: Vec<Arc<FakeProvider>>,
    pool: Arc<Pool>,
    checker: Arc<IntegrityChecker<FakeChain>>,
    ready: Arc<AtomicBool>,
}

async fn fleet(n: usize) -> Fleet {
    let chain = FakeChain::new(Address::ZERO, CHAIN_ID);
    chain.advance(200);
    chain.write_as(
        Address::ZERO,
        Agreement {
            provider: Address::ZERO,
            offer: alloy_primitives::B256::ZERO,
            wei_per_call: Wei::new(5),
            remote_port: 20001,
        }
        .encode(),
        Expiry::Seconds(3600),
    );
    chain.finalize();
    let mut providers = Vec::new();
    let mut entries = Vec::new();
    for i in 0..n {
        let (addr, rpc): (SocketAddr, Arc<FakeProvider>) = rpc_provider_on(&chain).await;
        rpc.height.store(chain.head(), Ordering::Relaxed);
        providers.push(rpc);
        entries.push(config::Provider {
            id: format!("p{i}"),
            url: format!("http://{addr}"),
        });
    }
    let pool = Arc::new(Pool::new(&entries).expect("urls parse"));
    for provider in pool.snapshot().iter() {
        provider.set_health(true);
    }
    let ready = Arc::new(AtomicBool::new(true));
    let checker = Arc::new(checker(&pool, &chain, &ready));
    Fleet {
        chain,
        providers,
        pool,
        checker,
        ready,
    }
}

fn checker(
    pool: &Arc<Pool>,
    chain: &FakeChain,
    ready: &Arc<AtomicBool>,
) -> IntegrityChecker<FakeChain> {
    checker_with_keys(pool, chain, ready, SampleKeys::default())
}

/// A checker on a page of keys of the test's own.
fn checker_with_keys(
    pool: &Arc<Pool>,
    chain: &FakeChain,
    ready: &Arc<AtomicBool>,
    keys: SampleKeys,
) -> IntegrityChecker<FakeChain> {
    IntegrityChecker::new(
        pool.clone(),
        reqwest::Client::new(),
        chain.clone(),
        config::Integrity {
            interval: INTERVAL,
            confirm_after: CONFIRM_AFTER,
        },
        ATTEMPT_TIMEOUT,
        ready.clone(),
        Arc::new(keys),
    )
}

fn entry(pool: &Pool, i: usize) -> Arc<Provider> {
    pool.get(&format!("p{i}")).expect("in the pool")
}

#[tokio::test]
async fn an_honest_fleet_matches_and_stays_in_rotation() {
    let fleet = fleet(2).await;
    fleet.checker.round().await;
    let finalized = fleet.chain.head() - FINALITY_LAG;
    for i in 0..2 {
        let provider = entry(&fleet.pool, i);
        assert!(provider.is_eligible());
        assert_eq!(provider.last_verdict(), Some((Verdict::Match, finalized)));
    }
}

#[tokio::test]
async fn a_wrong_block_is_a_divergence_after_a_second_look() {
    let fleet = fleet(2).await;
    fleet.providers[1].lie_block.store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    let honest = entry(&fleet.pool, 0);
    let liar = entry(&fleet.pool, 1);
    assert!(honest.is_eligible());
    assert!(!liar.is_eligible());
    assert_eq!(liar.ineligibility_reason(), Some("integrity"));
    assert_eq!(
        liar.last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence)
    );
    assert_eq!(
        fleet.providers[1].blocks.load(Ordering::Relaxed),
        2,
        "read once, and once again to confirm"
    );
}

#[tokio::test]
async fn a_wrong_entity_is_a_divergence_after_a_second_look() {
    let fleet = fleet(1).await;
    fleet.providers[0].lie_entity.store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    let liar = entry(&fleet.pool, 0);
    assert!(!liar.is_eligible());
    assert_eq!(
        liar.last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence)
    );
    assert_eq!(
        fleet.providers[0].asked_keys.lock().expect("asked").len(),
        2
    );
    assert_eq!(
        fleet.chain.entity_reads_at().len(),
        2,
        "the reference twice: the second look reads both sides again"
    );
}

#[tokio::test]
async fn no_such_entity_for_a_settled_key_is_a_divergence() {
    let fleet = fleet(1).await;
    fleet.providers[0]
        .hide_entities
        .store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    let liar = entry(&fleet.pool, 0);
    assert!(!liar.is_eligible());
    assert_eq!(
        liar.last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence)
    );
}

#[tokio::test]
async fn a_mismatch_that_clears_on_the_second_look_is_a_match() {
    let fleet = fleet(1).await;
    let liar = fleet.providers[0].clone();
    liar.lie_block.store(true, Ordering::Relaxed);
    let checker = fleet.checker.clone();
    let round = tokio::spawn(async move { checker.round().await });
    // Once the first look has read the block, the tip "reorganises":
    // the second look, after the wait, sees an honest provider.
    let started = std::time::Instant::now();
    while liar.blocks.load(Ordering::Relaxed) == 0 {
        assert!(started.elapsed() < Duration::from_secs(5), "no first look");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    liar.lie_block.store(false, Ordering::Relaxed);
    round.await.expect("round");
    let provider = entry(&fleet.pool, 0);
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Match)
    );
    assert_eq!(
        liar.blocks.load(Ordering::Relaxed),
        2,
        "both looks happened"
    );
}

#[tokio::test]
async fn a_provider_behind_the_chain_is_stale_and_left_to_the_probes() {
    let fleet = fleet(1).await;
    let finalized = fleet.chain.head() - FINALITY_LAG;
    fleet.providers[0]
        .height
        .store(finalized - 10, Ordering::Relaxed);
    let provider = entry(&fleet.pool, 0);
    // Its probes report the same low head, so it is behind the chain,
    // not answering from behind its own head.
    provider.record_height(finalized - 10);
    let streak = provider.health_streak.load(Ordering::Relaxed);
    fleet.checker.round().await;
    assert!(provider.is_eligible(), "stale is not lying");
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Stale)
    );
    assert_eq!(
        provider.health_streak.load(Ordering::Relaxed),
        streak,
        "no health tick from a round"
    );
}

#[tokio::test]
async fn a_provider_hiding_the_block_its_head_is_past_is_a_divergence() {
    let fleet = fleet(1).await;
    // Probed at the chain's head, so it has the finalized block, but
    // answers that it has none.
    let provider = entry(&fleet.pool, 0);
    provider.record_height(fleet.chain.head());
    fleet.providers[0]
        .hide_blocks
        .store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    assert!(!provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence)
    );
}

#[tokio::test]
async fn an_answer_over_the_size_cap_is_a_divergence() {
    // Valid envelopes too large to read. The reference's answers to
    // the same reads fit with room to spare, so these are not the
    // data; as unknown, padding would be a way past every round.
    let fleet = fleet(1).await;
    fleet.providers[0]
        .pad_answers
        .store(true, Ordering::Relaxed);
    let provider = entry(&fleet.pool, 0);
    let streak = provider.health_streak.load(Ordering::Relaxed);
    fleet.checker.round().await;
    assert!(!provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence)
    );
    assert_eq!(
        provider.health_streak.load(Ordering::Relaxed),
        streak,
        "no health tick from a round"
    );
}

/// Every answer a provider can give that is not the data.
const UNUSABLE: [Unusable; 4] = [
    Unusable::RpcError,
    Unusable::Status,
    Unusable::NotJson,
    Unusable::WrongShape,
];

#[tokio::test]
async fn an_answer_to_the_entity_read_that_is_not_the_entity_is_a_divergence() {
    // The reference answers the same read, and the provider's probes
    // pass, so its node is there. As unknown, such an answer to these
    // reads alone would be a way past every round.
    for unusable in UNUSABLE {
        let fleet = fleet(1).await;
        *fleet.providers[0].unusable.lock().expect("unusable") = unusable;
        fleet.providers[0]
            .refuse_entities
            .store(true, Ordering::Relaxed);
        let provider = entry(&fleet.pool, 0);
        let streak = provider.health_streak.load(Ordering::Relaxed);
        fleet.checker.round().await;
        assert!(!provider.is_eligible(), "{unusable:?}");
        assert_eq!(
            provider.last_verdict().map(|(v, _)| v),
            Some(Verdict::Divergence),
            "{unusable:?}"
        );
        assert_eq!(
            provider.health_streak.load(Ordering::Relaxed),
            streak,
            "no health tick from a round"
        );
    }
}

#[tokio::test]
async fn a_provider_unhealthy_by_the_second_look_is_not_asked_again() {
    // A node that turned busy as the round started: a status at the
    // first look, and its probes take it out during the wait.
    let fleet = fleet(1).await;
    let busy = fleet.providers[0].clone();
    *busy.unusable.lock().expect("unusable") = Unusable::Status;
    busy.refuse_blocks.store(true, Ordering::Relaxed);
    let provider = entry(&fleet.pool, 0);
    let checker = fleet.checker.clone();
    let round = tokio::spawn(async move { checker.round().await });
    let started = std::time::Instant::now();
    while busy.requests.load(Ordering::Relaxed) == 0 {
        assert!(started.elapsed() < Duration::from_secs(5), "no first look");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    provider.quarantine(HealthSignal::Probe);
    round.await.expect("round");
    assert!(!provider.serving_wrong_data(), "health's to judge");
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown)
    );
    assert_eq!(
        busy.requests.load(Ordering::Relaxed),
        2,
        "the first look's two reads and no more"
    );
}

#[tokio::test]
async fn one_answer_that_is_not_the_data_is_no_verdict() {
    // A node that was busy for a moment: an error at the first look,
    // the block at the second.
    let fleet = fleet(1).await;
    let busy = fleet.providers[0].clone();
    busy.refuse_blocks.store(true, Ordering::Relaxed);
    let checker = fleet.checker.clone();
    let round = tokio::spawn(async move { checker.round().await });
    let started = std::time::Instant::now();
    while busy.requests.load(Ordering::Relaxed) == 0 {
        assert!(started.elapsed() < Duration::from_secs(5), "no first look");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    busy.refuse_blocks.store(false, Ordering::Relaxed);
    round.await.expect("round");
    let provider = entry(&fleet.pool, 0);
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Match)
    );
}

#[tokio::test]
async fn an_error_answer_is_unknown_when_the_reference_has_no_entity_to_compare() {
    let fleet = fleet(1).await;
    // A first round reads the page of keys, which the next one needs.
    fleet.checker.round().await;
    fleet.providers[0]
        .refuse_entities
        .store(true, Ordering::Relaxed);
    fleet.chain.fail_queries("queries down");
    fleet.checker.round().await;
    let provider = entry(&fleet.pool, 0);
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown)
    );
}

#[tokio::test]
async fn an_answer_to_the_block_read_that_is_not_the_block_is_a_divergence() {
    for unusable in UNUSABLE {
        let fleet = fleet(1).await;
        *fleet.providers[0].unusable.lock().expect("unusable") = unusable;
        let provider = entry(&fleet.pool, 0);
        fleet.providers[0]
            .refuse_blocks
            .store(true, Ordering::Relaxed);
        fleet.checker.round().await;
        assert!(!provider.is_eligible(), "{unusable:?}");
        assert_eq!(
            provider.last_verdict().map(|(v, _)| v),
            Some(Verdict::Divergence),
            "{unusable:?}"
        );
    }
}

#[tokio::test]
async fn a_dead_reference_judges_nobody() {
    let fleet = fleet(2).await;
    fleet.providers[1].lie_block.store(true, Ordering::Relaxed);
    fleet.chain.fail_reference("down");
    fleet.checker.round().await;
    for i in 0..2 {
        let provider = entry(&fleet.pool, i);
        assert!(provider.is_eligible());
        assert_eq!(provider.last_verdict(), None, "not even the liar");
    }
}

#[tokio::test]
async fn a_divergence_is_confirmed_while_the_chain_moves_on() {
    let fleet = fleet(1).await;
    fleet.providers[0].lie_entity.store(true, Ordering::Relaxed);
    // Blocks land during the wait before the second look, and the
    // provider follows them, as any live node does.
    let (chain, provider) = (fleet.chain.clone(), fleet.providers[0].clone());
    tokio::spawn(async move {
        tokio::time::sleep(CONFIRM_AFTER / 3).await;
        chain.advance(5);
        provider.height.store(chain.head(), Ordering::Relaxed);
    });
    fleet.checker.round().await;
    assert_eq!(
        entry(&fleet.pool, 0).last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence),
        "the entity is unchanged, so the second look compares, wherever the head is then"
    );
}

#[tokio::test]
async fn the_second_look_judges_an_entity_that_outlives_the_first_looks_bound() {
    // Catches a second look that checks the expiry against its own
    // head plus the margin: the entity outlives the first look's bound,
    // which covers both looks, but not a bound counted from the later
    // head, and such a check would judge nobody on it.
    //
    // The margin: SETTLE_MARGIN_BLOCKS, as the confirm wait is under a
    // block.
    const MARGIN: u64 = 30;
    // The entity outlives the first look's bound by a few blocks, and
    // the head moves further than that before the second look.
    let past_bound = 6;
    let moved = 10;
    let fleet = fleet(1).await;
    fleet.checker.round().await;
    let key = fleet.providers[0].asked_keys.lock().expect("asked")[0];
    let expires_at = fleet.chain.entity(key).expect("stored").expires_at;
    fleet
        .chain
        .advance(expires_at - MARGIN - past_bound - fleet.chain.head());
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    fleet.providers[0].lie_entity.store(true, Ordering::Relaxed);
    let (chain, provider) = (fleet.chain.clone(), fleet.providers[0].clone());
    tokio::spawn(async move {
        tokio::time::sleep(CONFIRM_AFTER / 3).await;
        chain.advance(moved);
        provider.height.store(chain.head(), Ordering::Relaxed);
    });
    fleet.checker.round().await;
    assert_eq!(
        entry(&fleet.pool, 0).last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence)
    );
}

#[tokio::test]
async fn a_provider_ahead_of_the_reference_is_judged_like_any_other() {
    // Its head is past the reference's, as a node that gets blocks
    // first is for a moment, or as a liar claims to be. The block is
    // read at the finalized height, which both have, and the entity
    // is settled, so the head does not matter: honest is a match,
    // lying is a divergence.
    let fleet = fleet(2).await;
    for provider in &fleet.providers {
        provider
            .height
            .store(fleet.chain.head() + 1, Ordering::Relaxed);
    }
    fleet.providers[1].lie_entity.store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    let honest = entry(&fleet.pool, 0);
    let liar = entry(&fleet.pool, 1);
    assert!(honest.is_eligible());
    assert_eq!(honest.last_verdict().map(|(v, _)| v), Some(Verdict::Match));
    assert!(!liar.is_eligible());
    assert_eq!(
        liar.last_verdict().map(|(v, _)| v),
        Some(Verdict::Divergence)
    );
}

#[tokio::test]
async fn a_read_that_times_out_is_unknown_and_no_health_tick() {
    let fleet = fleet(1).await;
    fleet.providers[0]
        .delay_ms
        .store((ATTEMPT_TIMEOUT.as_millis() * 3) as u64, Ordering::Relaxed);
    let provider = entry(&fleet.pool, 0);
    let streak = provider.health_streak.load(Ordering::Relaxed);
    fleet.checker.round().await;
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown)
    );
    assert_eq!(provider.health_streak.load(Ordering::Relaxed), streak);
}

#[tokio::test]
async fn a_block_that_matches_while_the_sample_is_unknown_is_not_a_pass() {
    let fleet = fleet(1).await;
    fleet.providers[0].lie_entity.store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    let provider = entry(&fleet.pool, 0);
    assert!(!provider.is_eligible());
    // Honest again, but the reference cannot answer the entity read:
    // the block read matches, the sample cannot be judged.
    fleet.providers[0]
        .lie_entity
        .store(false, Ordering::Relaxed);
    fleet.chain.fail_queries("queries down");
    fleet.checker.round().await;
    assert!(!provider.is_eligible(), "a pass needs both reads");
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown)
    );
}

#[tokio::test]
async fn a_health_quarantined_provider_is_not_asked() {
    let fleet = fleet(2).await;
    entry(&fleet.pool, 1).quarantine(HealthSignal::Probe);
    fleet.checker.round().await;
    assert!(fleet.providers[0].blocks.load(Ordering::Relaxed) > 0);
    assert_eq!(fleet.providers[1].blocks.load(Ordering::Relaxed), 0);
    assert!(
        fleet.providers[1]
            .asked_keys
            .lock()
            .expect("asked")
            .is_empty()
    );
    assert_eq!(entry(&fleet.pool, 1).last_verdict(), None);
}

#[tokio::test]
async fn a_diverged_provider_stays_out_through_probes_and_returns_on_a_match() {
    let fleet = fleet(1).await;
    fleet.providers[0].lie_block.store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    let provider = entry(&fleet.pool, 0);
    assert!(!provider.is_eligible());
    for _ in 0..3 {
        provider.record_health(true, 3, HealthSignal::Probe);
    }
    assert!(!provider.is_eligible(), "probes cannot lift it");
    fleet.providers[0].lie_block.store(false, Ordering::Relaxed);
    fleet.checker.round().await;
    assert!(provider.is_eligible(), "a passing round does");
}

#[tokio::test]
async fn the_first_round_runs_when_the_boot_window_closes() {
    let fleet = fleet(1).await;
    fleet.ready.store(false, Ordering::Relaxed);
    let checker = Arc::new(checker(&fleet.pool, &fleet.chain, &fleet.ready));
    let (_stop, shutdown) = watch::channel(false);
    tokio::spawn(checker.run(shutdown));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        fleet.providers[0].blocks.load(Ordering::Relaxed),
        0,
        "nothing before ready"
    );
    fleet.ready.store(true, Ordering::Relaxed);
    let started = std::time::Instant::now();
    let provider = entry(&fleet.pool, 0);
    while provider.last_verdict().is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no round after ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Match)
    );
}

#[tokio::test]
async fn the_block_is_read_at_the_finalized_height_and_the_entity_at_each_head() {
    // A provider a few blocks behind the head, as two nodes asked at
    // the same moment often are. Each side answers the entity at its
    // own head, and the two agree because the entity is settled: last
    // written at or before the finalized height, which both have.
    let fleet = fleet(1).await;
    let head = fleet.chain.head();
    fleet.providers[0].height.store(head - 5, Ordering::Relaxed);
    fleet.checker.round().await;
    assert_eq!(fleet.chain.entity_reads_at(), vec![head]);
    assert_eq!(
        *fleet.providers[0].asked_at.lock().expect("asked"),
        vec![head - 5]
    );
    assert_eq!(
        entry(&fleet.pool, 0).last_verdict(),
        Some((Verdict::Match, head - FINALITY_LAG))
    );
}

#[tokio::test]
async fn an_entity_changed_since_the_finalized_height_judges_nobody() {
    // The page is read with the fleet's entity settled; then it is
    // patched above the finalized height. The page still offers it,
    // the reference's read finds it changed. Every provider in
    // rotation has the finalized block, but not necessarily the
    // patch, so the entity is judged for nobody.
    let fleet = fleet(1).await;
    fleet.checker.round().await;
    patch_payload(&fleet.chain, fleet.chain.entities()[0].key).await;
    let provider = entry(&fleet.pool, 0);
    fleet.checker.round().await;
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown),
        "the block matched, the entity was not judged"
    );
    assert_eq!(
        fleet.providers[0].asked_keys.lock().expect("asked").len(),
        2,
        "the provider is still read: both reads go out before the judging"
    );
    // Once the patch is at or below the finalized height, the entity
    // is settled again.
    fleet.chain.finalize();
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    fleet.checker.round().await;
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Match)
    );
}

#[tokio::test]
async fn an_entity_deleted_since_the_page_was_read_judges_nobody() {
    // The page still offers the key, and both sides answer "no such
    // entity": a match that tests nothing, so nobody is judged.
    let fleet = fleet(1).await;
    fleet.checker.round().await;
    let key = fleet.chain.entities()[0].key;
    fleet
        .chain
        .delete(&Delete { entity_key: key })
        .await
        .expect("the delete lands");
    let provider = entry(&fleet.pool, 0);
    fleet.checker.round().await;
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown),
        "the block matched, the entity was not judged"
    );
}

#[tokio::test]
async fn an_entity_that_changes_between_the_two_reads_is_not_a_divergence() {
    // The reference is read, a patch lands, then the provider, honest
    // and up to date, answers the patched entity: a mismatch from one
    // look. The second look reads the reference again, finds the
    // entity changed since the finalized height, and judges nobody.
    let fleet = fleet(1).await;
    let key = fleet.chain.entities()[0].key;
    fleet.providers[0].delay_ms.store(100, Ordering::Relaxed);
    let chain = fleet.chain.clone();
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        while chain.entity_reads_at().is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "no reference read"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        patch_payload(&chain, key).await;
    });
    let provider = entry(&fleet.pool, 0);
    fleet.checker.round().await;
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown)
    );
    assert_eq!(
        fleet.chain.entity_reads_at().len(),
        2,
        "the reference was read again at the second look"
    );
}

#[tokio::test]
async fn a_key_expiring_before_the_round_is_over_is_not_picked() {
    // A second entity alive for fewer blocks than the settle margin
    // past the finalized height: a read of it could land on its
    // expiry, so it is never the sample.
    let fleet = fleet(1).await;
    let soon = write_entity(&fleet.chain, 20);
    fleet.chain.finalize();
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    for _ in 0..20 {
        fleet.checker.round().await;
    }
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert_eq!(asked.len(), 20, "one key per round");
    assert!(!asked.contains(&soon), "expiring within the margin");
}

#[tokio::test]
async fn an_entity_expiring_within_the_margin_past_the_references_head_judges_nobody() {
    // The only entity expires 20 blocks past the head: past the
    // finalized height plus the margin, so it is picked, but within
    // the margin past the reference's head, so the first look judges
    // nobody on it, and a provider lying about it is not caught. 168 s
    // is 84 blocks, 64 of which the finalize takes.
    let fleet = fleet(1).await;
    let entity_key = fleet.chain.entities()[0].key;
    fleet
        .chain
        .delete(&Delete { entity_key })
        .await
        .expect("the delete lands");
    let soon = write_entity(&fleet.chain, 168);
    fleet.chain.finalize();
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    fleet.providers[0].lie_entity.store(true, Ordering::Relaxed);
    fleet.checker.round().await;
    let provider = entry(&fleet.pool, 0);
    assert_eq!(
        *fleet.providers[0].asked_keys.lock().expect("asked"),
        vec![soon]
    );
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Unknown)
    );
}

#[tokio::test]
async fn a_provider_far_behind_the_head_but_past_the_finalized_height_matches() {
    // Behind the head by more than any lag tolerance, with the
    // finalized block: lag is the Monitor's to notice, and what the
    // provider serves at that height is right.
    let fleet = fleet(1).await;
    let behind = FINALITY_LAG / 2;
    fleet.providers[0]
        .height
        .store(fleet.chain.head() - behind, Ordering::Relaxed);
    let provider = entry(&fleet.pool, 0);
    provider.record_height(fleet.chain.head() - behind);
    fleet.checker.round().await;
    assert!(provider.is_eligible());
    assert_eq!(
        provider.last_verdict().map(|(v, _)| v),
        Some(Verdict::Match)
    );
}

#[tokio::test]
async fn the_reference_is_read_once_a_round_whatever_the_fleet_is_at() {
    let fleet = fleet(3).await;
    // Two at the head, one a block behind: one entity read, not three.
    fleet.providers[2]
        .height
        .store(fleet.chain.head() - 1, Ordering::Relaxed);
    fleet.checker.round().await;
    assert_eq!(
        fleet.chain.entity_reads_at(),
        vec![fleet.chain.head()],
        "once a round, not per provider"
    );
    for i in 0..3 {
        assert!(entry(&fleet.pool, i).is_eligible());
    }
}

#[tokio::test]
async fn rounds_keep_the_configured_cadence_and_stop_at_shutdown() {
    let fleet = fleet(1).await;
    let interval = Duration::from_millis(100);
    let checker = IntegrityChecker::new(
        fleet.pool.clone(),
        reqwest::Client::new(),
        fleet.chain.clone(),
        config::Integrity {
            interval,
            confirm_after: Duration::from_millis(10),
        },
        ATTEMPT_TIMEOUT,
        fleet.ready.clone(),
        Arc::new(SampleKeys::default()),
    );
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(Arc::new(checker).run(shutdown));
    let window = interval * 10;
    tokio::time::sleep(window).await;
    let rounds = fleet.providers[0].blocks.load(Ordering::Relaxed);
    // A ratio, not a count: one read per round, at least half the
    // rounds the window holds and no more than it holds plus one.
    assert!(
        (5..=11).contains(&rounds),
        "{rounds} rounds in ten intervals"
    );
    stop.send(true).expect("the task listens");
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the loop returns at shutdown")
        .expect("no panic");
}

/// Patches the entity's payload on the chain, the way a flush or a
/// listing update does: its updatedAt moves to the head.
async fn patch_payload(chain: &FakeChain, key: alloy_primitives::B256) {
    chain
        .patch(&Patch {
            entity_key: key,
            set: Attributes::default().with(
                PAYLOAD_ATTRIBUTE,
                AttributeValue::Bytes(br#"{"changed":true}"#.to_vec()),
            ),
        })
        .await
        .expect("the patch lands");
}

/// One more entity on the fleet's chain, alive this many seconds.
fn write_entity(chain: &FakeChain, seconds: u64) -> alloy_primitives::B256 {
    chain.write_as(
        Address::ZERO,
        Agreement {
            provider: Address::ZERO,
            offer: alloy_primitives::B256::ZERO,
            wei_per_call: Wei::new(5),
            remote_port: 20002,
        }
        .encode(),
        Expiry::Seconds(seconds),
    )
}

#[tokio::test]
async fn an_expired_key_is_never_picked() {
    let fleet = fleet(1).await;
    // A second entity that expires soon; the page is read while both
    // are alive, then the chain moves past the short one's expiry.
    let short = write_entity(&fleet.chain, 300);
    fleet.chain.finalize();
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    fleet.checker.round().await;
    fleet.chain.outlive(short);
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    for _ in 0..10 {
        fleet.checker.round().await;
    }
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert_eq!(asked.len(), 11, "one key per round");
    assert!(
        !asked[1..].contains(&short),
        "the expired key was picked from the old page"
    );
}

#[tokio::test]
async fn a_key_created_after_the_finalized_block_is_not_picked() {
    // The page is read with the new key on it, but at the finalized
    // height the entity does not exist yet: both sides would answer
    // "no such entity", a match that tests nothing.
    let fleet = fleet(1).await;
    let new = write_entity(&fleet.chain, 3600);
    for _ in 0..10 {
        fleet.checker.round().await;
    }
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert_eq!(asked.len(), 10, "one key per round");
    assert!(!asked.contains(&new), "too new to be read");
    // Finalized past its creation: it is a candidate like the other.
    fleet.chain.finalize();
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    for _ in 0..30 {
        fleet.checker.round().await;
    }
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert!(asked.contains(&new), "never picked in 30 rounds");
}

#[tokio::test]
async fn a_key_written_after_the_finalized_block_is_not_picked() {
    // The page is read after a patch above the finalized height: at
    // that height the entity is another version, which not every
    // provider has to have.
    let fleet = fleet(1).await;
    let patched = fleet.chain.entities()[0].key;
    write_entity(&fleet.chain, 3600);
    fleet.chain.finalize();
    patch_payload(&fleet.chain, patched).await;
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    for _ in 0..10 {
        fleet.checker.round().await;
    }
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert_eq!(asked.len(), 10, "one key per round");
    assert!(!asked.contains(&patched), "written too recently");
    // Finalized past the patch: it is a candidate like the other.
    fleet.chain.finalize();
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    for _ in 0..30 {
        fleet.checker.round().await;
    }
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert!(asked.contains(&patched), "never picked in 30 rounds");
}

#[tokio::test]
async fn a_page_with_no_live_key_left_is_read_again() {
    // The fleet's chain holds one entity, alive for 3600 s; the first
    // round reads the page and samples it.
    let fleet = fleet(1).await;
    fleet.checker.round().await;
    assert_eq!(fleet.chain.page_reads(), 1);

    // The chain moves past the expiry of the page's one entity, and
    // has another by then.
    let old = fleet.providers[0].asked_keys.lock().expect("asked")[0];
    // The new one is written before the chain moves on, so that it
    // exists at the finalized height when the page is read again, and
    // its 7200 s outlive the old one by more than that move.
    let new = write_entity(&fleet.chain, 7200);
    fleet.chain.outlive(old);
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    fleet.checker.round().await;
    assert_eq!(
        fleet.chain.page_reads(),
        2,
        "a day has not passed, and the page was read"
    );
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert_eq!(asked, [old, new]);
    assert_eq!(
        entry(&fleet.pool, 0).last_verdict(),
        Some((Verdict::Match, fleet.chain.head() - FINALITY_LAG))
    );
}

#[tokio::test]
async fn a_page_whose_keys_all_expire_within_the_margin_is_read_again() {
    // The margin: SETTLE_MARGIN_BLOCKS, as the confirm wait is under a
    // block.
    const MARGIN: u64 = 30;
    let fleet = fleet(1).await;
    fleet.checker.round().await;
    assert_eq!(fleet.chain.page_reads(), 1);

    // The page's one entity is still alive at the finalized height,
    // but expires within the margin past it, so it can never be
    // picked again. The chain has another by then.
    let old = fleet.providers[0].asked_keys.lock().expect("asked")[0];
    let expires_at = fleet.chain.entity(old).expect("stored").expires_at;
    let new = write_entity(&fleet.chain, 7200);
    let finalized = expires_at - MARGIN / 2;
    fleet
        .chain
        .advance(finalized + FINALITY_LAG - fleet.chain.head());
    fleet.providers[0]
        .height
        .store(fleet.chain.head(), Ordering::Relaxed);
    fleet.checker.round().await;
    assert_eq!(
        fleet.chain.page_reads(),
        2,
        "a day has not passed, and the page was read"
    );
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").clone();
    assert_eq!(asked, [old, new]);
}

#[tokio::test]
async fn a_chain_with_no_live_entity_skips_the_round() {
    let chain = FakeChain::new(Address::ZERO, CHAIN_ID);
    chain.advance(200);
    let only = write_entity(&chain, 300);
    chain.finalize();
    let (addr, rpc) = rpc_provider_on(&chain).await;
    rpc.height.store(chain.head(), Ordering::Relaxed);
    let pool = Arc::new(
        Pool::new(&[config::Provider {
            id: "p0".into(),
            url: format!("http://{addr}"),
        }])
        .expect("url parses"),
    );
    pool.snapshot()[0].set_health(true);
    let checker = checker(&pool, &chain, &Arc::new(AtomicBool::new(true)));
    checker.round().await;
    let provider = pool.snapshot()[0].clone();
    let judged_at = provider.last_verdict().map(|(_, height)| height);
    assert!(judged_at.is_some(), "the first round judged");

    chain.outlive(only);
    rpc.height.store(chain.head(), Ordering::Relaxed);
    checker.round().await;
    assert_eq!(
        provider.last_verdict().map(|(_, height)| height),
        judged_at,
        "nobody judged: the verdict is the first round's"
    );
    assert_eq!(rpc.blocks.load(Ordering::Relaxed), 1, "no provider asked");
    assert_eq!(
        chain.page_reads(),
        2,
        "the page was read again, and held nothing alive"
    );
}

/// A chain of `count` live entities with keys spread over the key
/// space, as a node's are.
fn chain_of(count: usize) -> FakeChain {
    let chain = FakeChain::new(Address::ZERO, CHAIN_ID);
    chain.spread_keys();
    for _ in 0..count {
        chain.write_as(Address::ZERO, Attributes::default(), Expiry::Seconds(3600));
    }
    chain
}

/// The keys on the page after one more read of it.
async fn page_after_a_read(keys: &SampleKeys, chain: &FakeChain) -> Vec<EntityKey> {
    keys.load_if_due(chain, chain.head(), chain.head()).await;
    keys.keys()
}

#[tokio::test]
async fn the_page_of_keys_differs_from_one_read_to_the_next() {
    // Twenty pages' worth, so a start key rarely has less than a page
    // behind it.
    let chain = chain_of(20 * PAGE_LIMIT as usize);
    // Due at every call.
    let keys = SampleKeys::new(Duration::ZERO);
    let mut pages = Vec::new();
    for _ in 0..5 {
        let page = page_after_a_read(&keys, &chain).await;
        assert_eq!(page.len() as u64, PAGE_LIMIT);
        pages.push(page);
    }
    // All five the same would take all five start keys in the last
    // twentieth of the key space.
    assert!(pages.iter().any(|page| *page != pages[0]));
}

#[tokio::test]
async fn a_chain_with_less_than_a_page_gives_every_key() {
    let chain = chain_of(30);
    let keys = SampleKeys::new(Duration::ZERO);
    for _ in 0..5 {
        assert_eq!(page_after_a_read(&keys, &chain).await.len(), 30);
    }
}

#[tokio::test]
async fn the_page_of_keys_is_read_once_per_interval() {
    let fleet = fleet(1).await;
    let interval = Duration::from_millis(200);
    let keys = SampleKeys::new(interval);
    let checker = checker_with_keys(&fleet.pool, &fleet.chain, &fleet.ready, keys);
    for _ in 0..3 {
        checker.round().await;
    }
    assert_eq!(fleet.chain.page_reads(), 1, "three rounds, one page");
    tokio::time::sleep(interval + interval / 4).await;
    checker.round().await;
    assert_eq!(fleet.chain.page_reads(), 2, "read again once it is old");
}

#[tokio::test]
async fn a_page_read_that_fails_keeps_the_page_and_is_tried_again() {
    let fleet = fleet(1).await;
    let interval = Duration::from_millis(100);
    let keys = SampleKeys::new(interval);
    let checker = checker_with_keys(&fleet.pool, &fleet.chain, &fleet.ready, keys);
    checker.round().await;
    assert_eq!(fleet.chain.page_reads(), 1);

    // The page is due again, and the reference cannot answer queries:
    // the round goes on with the page it has.
    tokio::time::sleep(interval + interval / 4).await;
    fleet.chain.fail_queries("queries down");
    checker.round().await;
    let asked = fleet.providers[0].asked_keys.lock().expect("asked").len();
    assert_eq!(asked, 2, "the provider was still asked, from the old page");
    assert_eq!(fleet.chain.page_reads(), 1, "the failed read is not a read");

    // Healed: the next round reads the page again rather than waiting
    // out another interval.
    fleet.chain.heal();
    checker.round().await;
    assert_eq!(fleet.chain.page_reads(), 2, "tried again at once");
}

#[tokio::test]
async fn checks_that_start_together_read_the_page_once() {
    let fleet = fleet(3).await;
    // Slow enough that every check asks for the page before the first
    // read of it is answered.
    fleet.chain.slow_queries(Duration::from_millis(100));
    let providers = fleet.pool.snapshot();
    let check = |n: usize| IntegrityCheck::check(&*fleet.checker, providers[n].clone());
    tokio::join!(check(0), check(1), check(2));
    assert_eq!(fleet.chain.page_reads(), 1);
    for provider in providers.iter() {
        assert_eq!(
            provider.last_verdict().map(|(verdict, _)| verdict),
            Some(Verdict::Match)
        );
    }
}
