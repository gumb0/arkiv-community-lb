//! The marketplace agent at a provider's admitted tunnel: the first
//! extend of its agreement record, and the checks that come before it.

mod common;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use common::marketplace::*;
use common::{
    fake_chain::{FakeChain, Transaction, blocks},
    fake_provider::rpc_provider_on,
};
use lb::{
    config::Marketplace,
    integrity::{IntegrityChecker, Verdict},
    marketplace::admission::Agreements,
    pool::Pool,
};

/// An agent holding one agreement whose provider was accepted and
/// never extended, and the pool entry the agreement names.
struct Admitting {
    chain: FakeChain,
    config: Marketplace,
    pool: Arc<Pool>,
    agent: Arc<FakeAgent>,
    key: alloy_primitives::B256,
}

async fn admitting(first_life: Duration) -> Admitting {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let mut config = marketplace();
    // How long an admission waits for the probes.
    config.offer_max_lifetime = first_life;
    let key = seed_agreement(&chain, provider(1), 20000, 7200);
    let pool = Arc::new(Pool::new(&[]).expect("pool"));
    let agent = Arc::new(start(&chain, &config, &pool).await.expect("starts"));
    Admitting {
        chain,
        config,
        pool,
        agent,
        key,
    }
}

#[tokio::test]
async fn an_admitted_provider_is_extended_once_its_probes_pass() {
    let fleet = admitting(Duration::from_secs(7200)).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);

    // Nothing until the probes pass.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fleet.chain.transactions().len(), writes_before);

    fleet.chain.advance(100);
    set_health(&fleet.pool, provider(1), true);
    wait_for("the record is extended at the flip", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    assert_eq!(
        fleet.chain.transactions()[writes_before..],
        [Transaction::Extend(fleet.key)],
        "the agreement, nothing else"
    );
    assert_eq!(
        expires_at(&fleet.chain, fleet.key),
        fleet.chain.head() + blocks(fleet.config.agreement_life.as_secs()),
        "to agreement_life, like a refresh"
    );
}

#[tokio::test]
async fn a_tunnel_that_reconnects_after_the_extend_is_no_write() {
    let fleet = admitting(Duration::from_secs(7200)).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    set_health(&fleet.pool, provider(1), true);
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    wait_for("the first admission extends", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    let after_extend = fleet.chain.transactions().len();

    let entry = fleet.pool.snapshot()[0].clone();
    // The probe backed off, as after a tunnel outage.
    *entry.next_probe() = std::time::Instant::now() + Duration::from_secs(300);
    // Memory learned the new expiry from the extend's answer, before
    // any poll.
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    assert_eq!(stored.expires_at, expires_at(&fleet.chain, fleet.key));
    // Reconnected twice more: the probe is due again, nothing is
    // written again.
    fleet.agent.clone().admitted(&stored);
    fleet.agent.clone().admitted(&stored);
    assert!(*entry.next_probe() <= std::time::Instant::now());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fleet.chain.transactions().len(), after_extend);
}

#[tokio::test]
async fn two_admissions_during_the_wait_write_once() {
    let fleet = admitting(Duration::from_secs(7200)).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    // A tunnel that reconnects before its probes passed: two sequences
    // wait, and the second finds the record extended.
    fleet.agent.clone().admitted(&stored);
    fleet.agent.clone().admitted(&stored);

    set_health(&fleet.pool, provider(1), true);
    wait_for("the record is extended", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fleet.chain.transactions()[writes_before..],
        [Transaction::Extend(fleet.key)],
        "one extend"
    );
}

#[tokio::test]
async fn a_provider_whose_probes_never_pass_is_left_to_expire() {
    let fleet = admitting(Duration::from_millis(200)).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);

    // The wait runs out with the probes failing; a flip after that
    // is an ordinary readmission, extended by the refresh, not here.
    tokio::time::sleep(Duration::from_millis(500)).await;
    set_health(&fleet.pool, provider(1), true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fleet.chain.transactions().len(), writes_before);
}

#[tokio::test]
async fn a_failed_extend_is_tried_again_at_the_next_admission() {
    let fleet = admitting(Duration::from_secs(7200)).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let before = expires_at(&fleet.chain, fleet.key);
    set_health(&fleet.pool, provider(1), true);

    // The sidecar is down when the probes pass: the extend fails and
    // memory keeps the record as never extended.
    fleet.chain.fail_sidecar("sidecar down");
    fleet.agent.clone().admitted(&stored);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(expires_at(&fleet.chain, fleet.key), before);
    assert_eq!(
        fleet.agent.agreement(fleet.key).expect("known").expires_at,
        before
    );

    // So the next admission, a reconnect, tries again.
    fleet.chain.heal();
    fleet.agent.clone().admitted(&stored);
    wait_for("the reconnect extends", || {
        expires_at(&fleet.chain, fleet.key) > before
    })
    .await;
}

#[tokio::test]
async fn a_record_gone_during_the_wait_is_not_extended() {
    let fleet = admitting(Duration::from_secs(7200)).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    fleet.agent.clone().admitted(&stored);
    let entry = fleet.pool.snapshot()[0].clone();

    // The record expires while the probes are still failing, and a
    // poll drops it from memory and the pool.
    fleet.chain.advance(blocks(7200) + 1);
    fleet.agent.discovery_poll().await;
    assert!(fleet.pool.snapshot().is_empty(), "dropped from the pool");

    // The probes pass on the entry the task still holds: the extend of
    // the gone record fails, and nothing is written.
    entry.set_health(true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !fleet
            .chain
            .transactions()
            .iter()
            .any(|transaction| matches!(transaction, Transaction::Extend(_))),
        "{:?}",
        fleet.chain.transactions()
    );
}

/// An agent with the integrity checker, holding one agreement whose
/// provider is a fake node on the agreement's port, serving the chain
/// at its head, and the entry the agreement names, healthy.
struct Checked {
    chain: FakeChain,
    pool: Arc<Pool>,
    agent: Arc<FakeAgent>,
    key: alloy_primitives::B256,
    node: Arc<common::fake_provider::FakeProvider>,
}

async fn checked() -> Checked {
    checked_with(None).await
}

/// The relay check for the tests of the burst at admission: a window
/// of two reads close together, and a delay a fake node answers well
/// under.
const RELAY_CHECK: lb::config::RelayCheck = lb::config::RelayCheck {
    delay: Duration::from_millis(100),
    interval: Duration::from_secs(3600),
    window: 2,
    admission_interval: Duration::from_millis(10),
};

async fn checked_with(relay_check: Option<lb::config::RelayCheck>) -> Checked {
    // Shorter than `agreement_life`: a record never extended.
    checked_seeded(relay_check, 7200).await
}

/// An LB that starts over one agreement whose record lives `life`
/// seconds, its node healthy, with the integrity check and, if given,
/// the relay check.
async fn checked_seeded(relay_check: Option<lb::config::RelayCheck>, life: u64) -> Checked {
    let chain = FakeChain::new(LB, CHAIN_ID);
    chain.advance(200);
    let config = marketplace();
    let (addr, node) = rpc_provider_on(&chain).await;
    let key = seed_agreement(&chain, provider(1), addr.port(), life);
    chain.finalize();
    node.height.store(chain.head(), Ordering::Relaxed);
    let pool = Arc::new(Pool::new(&[]).expect("pool"));
    // One page of keys for both checks, as in the service: the
    // integrity check at admission reads it, and the burst uses it.
    let keys = Arc::new(lb::sample_keys::SampleKeys::default());
    let checker = Arc::new(IntegrityChecker::new(
        pool.clone(),
        reqwest::Client::new(),
        chain.clone(),
        lb::config::Integrity {
            interval: Duration::from_secs(3600),
            confirm_after: Duration::from_millis(50),
        },
        Duration::from_millis(500),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        keys.clone(),
    ));
    let mut agent = start(&chain, &config, &pool)
        .await
        .expect("starts")
        .with_integrity(checker);
    if let Some(relay_check) = relay_check {
        agent = agent.with_relay_check(Arc::new(lb::relay_check::RelayChecker::new(
            pool.clone(),
            reqwest::Client::new(),
            keys,
            Arc::default(),
            relay_check,
        )));
    }
    let agent = Arc::new(agent);
    set_health(&pool, provider(1), true);
    Checked {
        chain,
        pool,
        agent,
        key,
        node,
    }
}

#[tokio::test]
async fn a_newcomer_is_checked_before_its_record_is_extended() {
    let fleet = checked().await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    wait_for("the record is extended", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    let entry = fleet.pool.snapshot()[0].clone();
    assert_eq!(
        entry.last_verdict().map(|(verdict, _)| verdict),
        Some(Verdict::Match),
        "judged at its admission, not at a round"
    );
    assert!(
        fleet.node.blocks.load(Ordering::Relaxed) > 0,
        "the node was read"
    );
    assert_eq!(
        fleet.chain.transactions()[writes_before..],
        [Transaction::Extend(fleet.key)]
    );
}

#[tokio::test]
async fn a_tunnel_that_reconnects_during_the_wait_is_checked_once() {
    let fleet = checked().await;
    set_health(&fleet.pool, provider(1), false);
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    // Admitted three times before its probes pass: one task waits, the
    // other two admissions start none.
    for _ in 0..3 {
        fleet.agent.clone().admitted(&stored);
    }
    set_health(&fleet.pool, provider(1), true);
    wait_for("the record is extended", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fleet.node.blocks.load(Ordering::Relaxed),
        1,
        "one integrity check, one block read"
    );
    assert_eq!(
        fleet.chain.transactions()[writes_before..],
        [Transaction::Extend(fleet.key)]
    );
}

#[tokio::test]
async fn a_newcomer_serving_wrong_data_is_out_and_not_extended() {
    let fleet = checked().await;
    fleet.node.lie_entity.store(true, Ordering::Relaxed);
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    let entry = fleet.pool.snapshot()[0].clone();
    wait_for("the divergence is confirmed", || {
        entry.last_verdict().map(|(verdict, _)| verdict) == Some(Verdict::Divergence)
    })
    .await;
    assert!(!entry.is_eligible(), "out of rotation");
    // The record keeps its first life: no extend, so the liar's
    // slot frees when that ends.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fleet.chain.transactions().len(), writes_before);
}

#[tokio::test]
async fn a_newcomer_gets_its_burst_of_timed_reads_before_its_record_is_extended() {
    let fleet = checked_with(Some(RELAY_CHECK)).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    wait_for("the record is extended", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    let entry = fleet.pool.snapshot()[0].clone();
    assert_eq!(
        entry.timed_read_count(),
        RELAY_CHECK.window,
        "a full window by the time of the extend"
    );
    assert!(!entry.has_relay_verdict());
    assert_eq!(
        fleet.chain.transactions()[writes_before..],
        [Transaction::Extend(fleet.key)]
    );

    // A tunnel that reconnects after the extend gets no second burst.
    let asked = fleet.node.asked_keys.lock().expect("asked").len();
    fleet.agent.clone().admitted(&stored);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fleet.node.asked_keys.lock().expect("asked").len(), asked);
}

/// The life of a record that was extended before the LB started.
fn extended_life() -> u64 {
    marketplace().agreement_life.as_secs()
}

#[tokio::test]
async fn a_record_extended_before_the_start_is_checked_at_its_first_tunnel() {
    let fleet = checked_seeded(Some(RELAY_CHECK), extended_life()).await;
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    let entry = fleet.pool.snapshot()[0].clone();
    wait_for("the integrity check and the burst", || {
        entry.last_verdict().map(|(verdict, _)| verdict) == Some(Verdict::Match)
            && entry.timed_read_count() == RELAY_CHECK.window
    })
    .await;

    // A second tunnel of the same agreement starts nothing.
    let blocks = fleet.node.blocks.load(Ordering::Relaxed);
    let asked = fleet.node.asked_keys.lock().expect("asked").len();
    fleet.agent.clone().admitted(&stored);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fleet.node.blocks.load(Ordering::Relaxed), blocks);
    assert_eq!(fleet.node.asked_keys.lock().expect("asked").len(), asked);
    assert_eq!(
        fleet.chain.transactions().len(),
        writes_before,
        "an extended record is not extended at admission"
    );
}

#[tokio::test]
async fn a_liar_extended_before_the_start_is_out_at_its_first_tunnel() {
    let fleet = checked_seeded(None, extended_life()).await;
    fleet.node.lie_entity.store(true, Ordering::Relaxed);
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    fleet.agent.clone().admitted(&stored);
    let entry = fleet.pool.snapshot()[0].clone();
    wait_for("the divergence is confirmed", || {
        entry.last_verdict().map(|(verdict, _)| verdict) == Some(Verdict::Divergence)
    })
    .await;
    assert!(!entry.is_eligible(), "out of rotation, with no round");
}

#[tokio::test]
async fn a_newcomer_as_slow_as_the_delay_is_out_and_not_extended() {
    let fleet = checked_with(Some(RELAY_CHECK)).await;
    // Every block and entity read takes longer than the delay, as a
    // relay's does; the integrity check passes all the same.
    fleet
        .node
        .delay_ms
        .store(RELAY_CHECK.delay.as_millis() as u64 + 20, Ordering::Relaxed);
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    let entry = fleet.pool.snapshot()[0].clone();
    wait_for("the relay verdict", || entry.has_relay_verdict()).await;
    assert!(!entry.is_eligible(), "out of rotation");
    assert_eq!(
        entry.last_verdict().map(|(verdict, _)| verdict),
        Some(Verdict::Match),
        "its data was right"
    );
    // The record keeps its first life: no extend.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fleet.chain.transactions().len(), writes_before);
}

#[tokio::test]
async fn a_burst_with_no_page_of_keys_does_not_cost_the_extend() {
    let fleet = checked_with(Some(RELAY_CHECK)).await;
    // The reference's queries fail: no page, so no timed read.
    fleet.chain.fail_queries("reference down");
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    wait_for("the record is extended", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    let entry = fleet.pool.snapshot()[0].clone();
    assert_eq!(entry.timed_read_count(), 0, "not timed");
    assert!(entry.is_eligible());
}

#[tokio::test]
async fn a_check_that_judges_nothing_does_not_cost_the_extend() {
    let fleet = checked().await;
    // The reference's queries fail: no key to sample, nobody judged.
    fleet.chain.fail_queries("reference down");
    let stored = fleet.agent.agreement(fleet.key).expect("known");
    let writes_before = fleet.chain.transactions().len();
    fleet.agent.clone().admitted(&stored);
    wait_for("the record is extended", || {
        fleet.chain.transactions().len() > writes_before
    })
    .await;
    let entry = fleet.pool.snapshot()[0].clone();
    assert_eq!(entry.last_verdict(), None, "not judged");
    assert!(entry.is_eligible());
}
