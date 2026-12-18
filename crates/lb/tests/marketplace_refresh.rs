//! The marketplace agent over the fake chain: the refresh that keeps
//! the listing and the eligible providers' agreement records alive.

mod common;

use std::{sync::Arc, time::Duration};

use common::fake_chain::{FakeChain, Transaction, blocks};
use common::marketplace::*;
use lb::pool::Pool;

#[tokio::test]
async fn a_refresh_extends_the_listing_and_the_eligible_providers_only() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = marketplace();
    let eligible = seed_agreement(&chain, provider(1), 20000, 3600);
    let ghost = seed_agreement(&chain, provider(2), 20001, 3600);
    // A static provider has no record to extend, eligible or not.
    let pool = Arc::new(
        Pool::new(&[lb::config::Provider {
            id: "static-1".to_owned(),
            url: "http://127.0.0.1:18545".to_owned(),
        }])
        .expect("pool"),
    );
    let agent = start(&chain, &config, &pool).await.expect("starts");
    set_health(&pool, provider(1), true);
    pool.snapshot()
        .iter()
        .find(|p| p.id == "static-1")
        .expect("in the pool")
        .set_health(true);
    chain.advance(100);
    let writes_before = chain.transactions().len();

    agent.refresh().await;

    let transactions = chain.transactions();
    assert_eq!(
        transactions.len() - writes_before,
        1,
        "one transaction for all of it"
    );
    let Transaction::Batch(log) = &transactions[writes_before] else {
        panic!("a batch, not {:?}", transactions[writes_before]);
    };
    let mut extended = log.extended.clone();
    extended.sort_unstable();
    let mut expected = vec![agent.listing_key(), eligible];
    expected.sort_unstable();
    assert_eq!(
        extended, expected,
        "the listing and the eligible provider, nothing else"
    );
    let head = chain.head();
    assert_eq!(
        expires_at(&chain, agent.listing_key()),
        head + blocks(config.listing_life.as_secs()),
        "the listing, to listing_life"
    );
    assert_eq!(
        expires_at(&chain, eligible),
        head + blocks(config.agreement_life.as_secs()),
        "the eligible provider, to agreement_life"
    );
    assert_eq!(
        expires_at(&chain, ghost),
        1 + blocks(3600),
        "the ghost keeps its first life"
    );
}

#[tokio::test]
async fn a_refresh_over_the_transaction_limit_lands_in_several() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = marketplace();
    let keys: Vec<_> = (1..=3)
        .map(|n| seed_agreement(&chain, provider(n), 20000 + u16::from(n), 3600))
        .collect();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    for n in 1..=3 {
        set_health(&pool, provider(n), true);
    }
    chain.advance(10);
    // Room for two extends per transaction: the listing and three
    // records need at least two.
    chain.set_operation_limit(2);
    let writes_before = chain.transactions().len();

    agent.refresh().await;

    let head = chain.head();
    for key in &keys {
        assert_eq!(
            expires_at(&chain, *key),
            head + blocks(config.agreement_life.as_secs())
        );
    }
    assert_eq!(
        expires_at(&chain, agent.listing_key()),
        head + blocks(config.listing_life.as_secs())
    );
    assert!(chain.transactions().len() - writes_before >= 2);
}

#[tokio::test]
async fn an_idle_lb_keeps_its_listing_alive() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    chain.advance(10);

    agent.refresh().await;
    assert_eq!(
        expires_at(&chain, agent.listing_key()),
        chain.head() + blocks(config.listing_life.as_secs())
    );
}

#[tokio::test]
async fn a_quarantined_provider_misses_a_cycle_and_is_refreshed_next() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let key = seed_agreement(&chain, provider(1), 20000, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");

    set_health(&pool, provider(1), true);
    chain.advance(10);
    agent.refresh().await;
    let first = expires_at(&chain, key);

    set_health(&pool, provider(1), false);
    chain.advance(10);
    agent.refresh().await;
    assert_eq!(expires_at(&chain, key), first, "missed while quarantined");

    set_health(&pool, provider(1), true);
    chain.advance(10);
    agent.refresh().await;
    assert!(
        expires_at(&chain, key) > first,
        "refreshed once eligible again"
    );
}

#[tokio::test]
async fn a_record_memory_knows_expired_is_left_out_of_the_refresh() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = marketplace();
    let expired = seed_agreement(&chain, provider(1), 20000, 60);
    let live = seed_agreement(&chain, provider(2), 20001, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    set_health(&pool, provider(1), true);
    set_health(&pool, provider(2), true);
    // Past the first record's expiry, with no poll in between: memory
    // still holds it. An extend of a gone record would fail the batch.
    chain.advance(31);

    agent.refresh().await;
    assert_eq!(
        expires_at(&chain, live),
        chain.head() + blocks(config.agreement_life.as_secs()),
        "the live one is refreshed"
    );
    assert_eq!(
        expires_at(&chain, expired),
        1 + 30,
        "the gone one is left alone"
    );
}

#[tokio::test]
async fn a_record_written_under_a_longer_lifetime_is_left_out_until_it_can_move_later() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    // The listing and one agreement record were written under an
    // earlier configuration's lifetimes, thirty days and three days.
    let earlier = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let listing = start(&chain, &earlier, &pool)
        .await
        .expect("starts")
        .listing_key();
    let long_lived = seed_agreement(&chain, provider(1), 20000, earlier.agreement_life.as_secs());
    let fresh = seed_agreement(&chain, provider(2), 20001, 7200);

    // Restarted with both lifetimes shortened.
    let mut config = marketplace();
    config.listing_life = Duration::from_secs(DAY);
    config.agreement_life = Duration::from_secs(4 * 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    set_health(&pool, provider(1), true);
    set_health(&pool, provider(2), true);
    chain.advance(100);
    let listing_before = expires_at(&chain, listing);
    let long_lived_before = expires_at(&chain, long_lived);
    let writes_before = chain.transactions().len();

    // An extend of either long-lived record would move its expiry
    // earlier, which the chain refuses, and one refusal fails the
    // whole batch. Both are left out, and the third is extended.
    agent.refresh().await;
    let transactions = chain.transactions();
    let Transaction::Batch(log) = &transactions[writes_before] else {
        panic!("a batch, not {:?}", transactions[writes_before]);
    };
    assert_eq!(log.extended, vec![fresh], "the record within the lifetime");
    assert_eq!(
        expires_at(&chain, fresh),
        chain.head() + blocks(config.agreement_life.as_secs())
    );
    assert_eq!(expires_at(&chain, listing), listing_before);
    assert_eq!(expires_at(&chain, long_lived), long_lived_before);

    // Once the old expiry is within the new lifetime of the head, a
    // refresh moves it later again.
    chain.advance(long_lived_before - chain.head() - blocks(config.agreement_life.as_secs()) + 1);
    agent.refresh().await;
    assert!(
        expires_at(&chain, long_lived) > long_lived_before,
        "refreshed again once the refresh moves its expiry later"
    );
}

#[tokio::test]
async fn the_reconcile_learns_a_refreshed_expiry() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    post(&chain, provider(1), &offer_for(&agent, &chain), DAY);
    agent.discovery_poll().await;
    let key = agent.agreements()[0].key;
    set_health(&pool, provider(1), true);

    // Refreshed within its first life, then a poll, then past where
    // that life would have ended: memory must know the record lives
    // on, or the next refresh would leave it out as expired.
    agent.refresh().await;
    let refreshed = expires_at(&chain, key);
    agent.discovery_poll().await;
    chain.advance(blocks(config.offer_max_lifetime.as_secs()) + 1);
    agent.refresh().await;
    assert!(
        expires_at(&chain, key) > refreshed,
        "refreshed again past its first life"
    );
}

#[tokio::test]
async fn a_refresh_goes_on_when_the_reference_cannot_be_read() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let key = seed_agreement(&chain, provider(1), 20000, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    set_health(&pool, provider(1), true);
    let before = expires_at(&chain, key);
    chain.advance(10);

    // No head, no balance: the sidecar is up, so the extends go out.
    chain.fail_reference("connection refused");
    agent.refresh().await;
    assert!(expires_at(&chain, key) > before);
}

#[tokio::test]
async fn a_failed_refresh_changes_nothing_and_the_next_one_extends() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let key = seed_agreement(&chain, provider(1), 20000, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    set_health(&pool, provider(1), true);
    let before = expires_at(&chain, key);
    chain.advance(10);

    chain.fail_sidecar("gas required exceeds allowance");
    agent.refresh().await;
    assert_eq!(expires_at(&chain, key), before);
    assert_eq!(pool.snapshot().len(), 1, "nothing leaves the pool");

    chain.heal();
    agent.refresh().await;
    assert!(expires_at(&chain, key) > before);
}
