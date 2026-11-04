//! The marketplace agent over the fake chain: what it reads back at
//! startup and at a poll, when it refuses to start, and how an offer
//! becomes an agreement.

mod common;

use std::sync::{Arc, atomic::Ordering};

use alloy_primitives::Address;
use common::fake_chain::{FakeChain, Transaction, blocks};
use common::marketplace::*;
use lb::chain::reader::Query;
use lb::{
    chain::{
        ChainReader,
        reader::PAGE_LIMIT,
        records::{
            Agreement, AttributeValue, CounterState, KIND_LB_LISTING, LbListing, PAYLOAD_ATTRIBUTE,
            Record, Stored, Wei,
        },
        writer::Expiry,
    },
    config::Marketplace,
    marketplace::agent::{OpenCounter, StartError},
    pool::{Pool, Source},
};

fn listing_of(config: &Marketplace) -> LbListing {
    LbListing {
        wei_per_call: config.wei_per_call,
        tunnel_server: config.tunnel_server.clone(),
        max_providers: config.max_providers,
        max_calls_per_period: Some(config.max_calls_per_period),
    }
}

#[tokio::test]
async fn a_first_start_writes_the_listing_and_reloads_nothing() {
    let chain = FakeChain::new(LB, 1337);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");

    assert_eq!(agent.identity().address, LB);
    assert!(agent.agreements().is_empty());
    assert!(pool.snapshot().is_empty());

    let listing = chain
        .entity(agent.listing_key())
        .expect("the listing is on the chain");
    assert_eq!(listing.creator, LB);
    assert_eq!(
        listing.expires_at,
        chain.head() + blocks(config.listing_life.as_secs()),
        "the listing lives one listing life"
    );
    let page = chain
        .query(&Query::kind(KIND_LB_LISTING).creator(LB))
        .await
        .expect("query");
    let stored = Stored::<LbListing>::decode(&page.entities[0]).expect("decodes");
    assert_eq!(stored.record, listing_of(&config));
    assert_eq!(
        chain.transactions(),
        [Transaction::Create(agent.listing_key())]
    );
}

#[tokio::test]
async fn agreement_records_become_marketplace_providers() {
    let chain = FakeChain::new(LB, 1337);
    let first = seed_agreement(&chain, provider(1), 20000, 3600);
    let second = seed_agreement(&chain, provider(2), 20003, 3600);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");

    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 2);
    let by_key = |key| agreements.iter().find(|a| a.key == key).expect("known");
    assert_eq!(by_key(first).record.remote_port, 20000);
    assert_eq!(by_key(second).record.remote_port, 20003);

    let members = pool.snapshot();
    assert_eq!(members.len(), 2);
    let one = &members[0];
    assert_eq!(one.id, format!("{:#x}", provider(1)));
    assert_eq!(one.url.as_str(), "http://127.0.0.1:20000/");
    assert_eq!(
        one.source,
        Source::Marketplace {
            address: provider(1),
            agreement_id: first,
            port: 20000,
        }
    );
    assert!(!one.is_eligible(), "born ineligible, like every provider");
    assert_eq!(
        members[1].source,
        Source::Marketplace {
            address: provider(2),
            agreement_id: second,
            port: 20003,
        }
    );
}

#[tokio::test]
async fn an_expired_agreement_is_gone_and_stays_gone() {
    let chain = FakeChain::new(LB, 1337);
    seed_agreement(&chain, provider(1), 20000, 60);
    chain.advance(30);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert!(agent.agreements().is_empty());
    assert!(pool.snapshot().is_empty());
}

#[tokio::test]
async fn a_second_record_for_one_provider_is_skipped() {
    let chain = FakeChain::new(LB, 1337);
    // The older record has been refreshed, so its expiry is the later
    // one; the younger expires first and is the one to ignore.
    let first = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    chain.advance(10);
    seed_agreement(&chain, provider(1), 20001, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(agreements[0].key, first, "the oldest record is kept");
    assert_eq!(pool.snapshot().len(), 1);
}

#[tokio::test]
async fn a_cap_below_the_live_count_evicts_nobody() {
    let chain = FakeChain::new(LB, 1337);
    for n in 1..=3 {
        seed_agreement(&chain, provider(n), 20000 + u16::from(n), 3600);
    }
    let mut config = marketplace();
    config.max_providers = 2;
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    assert_eq!(agent.agreements().len(), 3);
    assert_eq!(pool.snapshot().len(), 3);
}

#[tokio::test]
async fn an_unchanged_listing_is_left_alone() {
    let chain = FakeChain::new(LB, 1337);
    let config = marketplace();
    let existing = chain.write_as(LB, listing_of(&config).encode(), Expiry::Seconds(3600));
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    assert_eq!(agent.listing_key(), existing);
    assert!(chain.transactions().is_empty(), "nothing to write");
}

#[tokio::test]
async fn a_listing_written_before_the_pay_cap_is_patched_to_carry_it() {
    let chain = FakeChain::new(LB, 1337);
    let config = marketplace();
    let older = LbListing {
        max_calls_per_period: None,
        ..listing_of(&config)
    };
    let existing = chain.write_as(LB, older.encode(), Expiry::Seconds(3600));
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");

    assert_eq!(agent.listing_key(), existing);
    assert_eq!(chain.transactions(), [Transaction::Patch(existing)]);
    let kept = chain.entity(existing).expect("kept");
    let stored: LbListing = serde_json::from_slice(kept.attributes.payload().expect("a payload"))
        .expect("the payload is the listing");
    assert_eq!(stored.max_calls_per_period, Some(10_000_000));
}

#[tokio::test]
async fn a_changed_configuration_patches_the_oldest_listing_and_ignores_the_rest() {
    let chain = FakeChain::new(LB, 1337);
    let mut old = marketplace();
    old.wei_per_call = Wei::new(5);
    // The older listing has been refreshed since, so its expiry is the
    // later one: expiry says nothing about age.
    let older = chain.write_as(LB, listing_of(&old).encode(), Expiry::Seconds(20000));
    chain.advance(10);
    let newer = chain.write_as(LB, listing_of(&old).encode(), Expiry::Seconds(1000));
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");

    assert_eq!(
        agent.listing_key(),
        older,
        "the first created is the oldest"
    );
    assert_eq!(chain.transactions(), [Transaction::Patch(older)]);
    let kept = chain.entity(older).expect("kept");
    let stored: LbListing = serde_json::from_slice(kept.attributes.payload().expect("a payload"))
        .expect("the payload is the listing");
    assert_eq!(stored, listing_of(&config));
    let untouched = chain.entity(newer).expect("left alone");
    let stored: LbListing =
        serde_json::from_slice(untouched.attributes.payload().expect("a payload"))
            .expect("the payload is the listing");
    assert_eq!(stored, listing_of(&old));
    assert_eq!(
        chain
            .count(&Query::kind(KIND_LB_LISTING).creator(LB))
            .await
            .expect("count"),
        2
    );
}

#[tokio::test]
async fn refuses_to_start_without_the_sidecar() {
    let chain = FakeChain::new(LB, 1337);
    chain.fail_sidecar("connection refused");
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let error = start(&chain, &marketplace(), &pool)
        .await
        .expect_err("refuses");
    assert!(matches!(error, StartError::Sidecar(_)), "{error}");
    assert!(pool.snapshot().is_empty());
}

#[tokio::test]
async fn refuses_to_start_without_the_reference() {
    let chain = FakeChain::new(LB, 1337);
    chain.fail_reference("connection refused");
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let error = start(&chain, &marketplace(), &pool)
        .await
        .expect_err("refuses");
    assert!(matches!(error, StartError::Chain(_)), "{error}");
    assert!(
        chain.transactions().is_empty(),
        "a refused start writes nothing"
    );
}

#[tokio::test]
async fn records_that_do_not_decode_are_skipped() {
    let chain = FakeChain::new(LB, 1337);
    let config = marketplace();
    let agreement = Agreement {
        provider: provider(1),
        offer: alloy_primitives::B256::repeat_byte(0x0f),
        wei_per_call: RATE,
        remote_port: 20000,
    }
    .encode()
    .with(
        PAYLOAD_ATTRIBUTE,
        AttributeValue::Bytes(b"not json".to_vec()),
    );
    chain.write_as(LB, agreement, Expiry::Seconds(3600));
    let listing = listing_of(&config)
        .encode()
        .with(PAYLOAD_ATTRIBUTE, AttributeValue::Bytes(b"{}".to_vec()));
    let broken = chain.write_as(LB, listing, Expiry::Seconds(3600));
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");

    assert!(agent.agreements().is_empty(), "the agreement is skipped");
    assert!(pool.snapshot().is_empty());
    assert_ne!(agent.listing_key(), broken, "the listing is skipped");
    assert_eq!(
        chain.transactions(),
        [Transaction::Create(agent.listing_key())]
    );
}

#[tokio::test]
async fn refuses_to_start_when_the_records_do_not_fit_one_page() {
    let chain = FakeChain::new(LB, 1337);
    for n in 0..=PAGE_LIMIT {
        let address = Address::from_word(alloy_primitives::B256::from(
            alloy_primitives::U256::from(n + 1),
        ));
        seed_agreement(&chain, address, 20000, 3600);
    }
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let error = start(&chain, &marketplace(), &pool)
        .await
        .expect_err("refuses");
    assert!(matches!(error, StartError::TooManyAgreements { count } if count == PAGE_LIMIT + 1));
    assert!(
        error.to_string().contains(&(PAGE_LIMIT + 1).to_string()),
        "{error}"
    );
    assert!(pool.snapshot().is_empty(), "nothing was loaded");
    assert!(
        chain.transactions().is_empty(),
        "a refused start writes nothing"
    );
}

#[tokio::test]
async fn a_gone_agreement_leaves_the_pool_at_the_next_poll() {
    let chain = FakeChain::new(LB, 1337);
    let short = seed_agreement(&chain, provider(1), 20000, 60);
    let long = seed_agreement(&chain, provider(2), 20001, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert_eq!(agent.agreements().len(), 2);

    chain.advance(31);
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(agreements[0].key, long);
    let members = pool.snapshot();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, format!("{:#x}", provider(2)));
    assert!(
        chain.entity(short).is_some(),
        "expired, not deleted; just gone from reads"
    );
    assert!(
        chain.transactions().len() <= 1,
        "the reconcile writes nothing"
    );
}

#[tokio::test]
async fn an_agreement_unknown_to_memory_is_adopted_at_the_poll() {
    let chain = FakeChain::new(LB, 1337);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert!(agent.agreements().is_empty());

    // Written outside memory: an acceptance whose answer never came, say.
    let key = seed_agreement(&chain, provider(1), 20005, 3600);
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(agreements[0].key, key);
    assert_eq!(pool.snapshot()[0].url.as_str(), "http://127.0.0.1:20005/");
}

#[tokio::test]
async fn a_poll_over_a_page_skips_the_reconcile() {
    let chain = FakeChain::new(LB, 1337);
    let first = seed_agreement(&chain, provider(1), 20000, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");

    for n in 0..PAGE_LIMIT {
        let address = Address::from_word(alloy_primitives::B256::from(
            alloy_primitives::U256::from(n + 1),
        ));
        seed_agreement(&chain, address, 20001, 3600);
    }
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1, "nothing adopted, nothing dropped");
    assert_eq!(agreements[0].key, first);
    assert_eq!(pool.snapshot().len(), 1);
}

#[tokio::test]
async fn one_poll_drops_the_gone_and_adopts_the_new() {
    let chain = FakeChain::new(LB, 1337);
    let expiring = seed_agreement(&chain, provider(1), 20000, 60);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");

    chain.advance(31);
    let unknown = seed_agreement(&chain, provider(2), 20001, 3600);
    agent.discovery_poll().await;

    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(agreements[0].key, unknown);
    assert_ne!(agreements[0].key, expiring);
    let members = pool.snapshot();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, format!("{:#x}", provider(2)));
}

#[tokio::test]
async fn a_poll_that_cannot_read_the_chain_changes_nothing() {
    let chain = FakeChain::new(LB, 1337);
    let expiring = seed_agreement(&chain, provider(1), 20000, 60);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");

    chain.advance(31);
    let unknown = seed_agreement(&chain, provider(2), 20001, 3600);
    chain.fail_reference("connection refused");
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1, "a failed read is not an absence");
    assert_eq!(agreements[0].key, expiring, "and adopts nothing either");
    assert_eq!(pool.snapshot().len(), 1);

    chain.heal();
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(
        agreements[0].key, unknown,
        "the next poll catches up both ways"
    );
}

#[tokio::test]
async fn an_offer_becomes_an_agreement_and_a_counter_record() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    let offer_key = post(&chain, provider(1), &offer, DAY);
    chain.advance(10);
    let writes_before = chain.transactions().len();

    agent.discovery_poll().await;

    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    let agreement = &agreements[0];
    assert_eq!(agreement.creator, LB);
    assert_eq!(agreement.record.provider, provider(1));
    assert_eq!(agreement.record.offer, offer_key);
    assert_eq!(agreement.record.wei_per_call, config.wei_per_call);
    assert_eq!(agreement.record.remote_port, 20000, "the first port");
    assert_eq!(
        agreement.expires_at,
        chain.head() + blocks(config.offer_max_lifetime.as_secs()),
        "its first life: as long as an offer can have left"
    );
    let members = pool.snapshot();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, format!("{:#x}", provider(1)));
    assert!(!members[0].is_eligible(), "born ineligible");

    let counters = counter_records(&chain).await;
    assert_eq!(counters.len(), 1);
    let counter = &counters[0];
    assert_eq!(counter.record.agreement, agreement.key);
    assert_eq!(counter.record.provider, provider(1));
    assert_eq!(counter.record.state, CounterState::Open);
    assert_eq!(counter.record.count, 0);
    assert_eq!(counter.record.wei_per_call, config.wei_per_call);
    assert_eq!(counter.record.opened_block, chain.head());
    assert_eq!(counter.record.closed_block, None);
    assert_eq!(
        counter.expires_at,
        chain.head() + blocks(config.counter_record_life.as_secs())
    );
    assert_eq!(
        agent.open_counters()[&agreement.key],
        Some(OpenCounter {
            key: counter.key,
            opened_block: chain.head(),
        }),
        "the agent knows the record it opened"
    );
    assert_eq!(
        members[0].served.load(Ordering::Relaxed),
        0,
        "counts from 0"
    );
    assert_eq!(
        chain.transactions().len() - writes_before,
        2,
        "the agreement, then its counter record"
    );
    assert!(
        matches!(chain.transactions()[writes_before], Transaction::Create(key) if key == agreement.key)
    );

    // The same offer is not accepted again: an agreement points at it.
    agent.discovery_poll().await;
    assert_eq!(agent.agreements().len(), 1);
    assert_eq!(chain.transactions().len() - writes_before, 2);
}

#[tokio::test]
async fn offers_are_filtered_before_any_gas_is_spent() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    chain.advance(2_000);
    let good = offer_for(&agent, &chain);

    let mut other_chain = good.clone();
    other_chain.specs.chain_id = 7;
    post(&chain, provider(1), &other_chain, DAY);

    // Alive far past offer_max_lifetime: not even read.
    post(&chain, provider(3), &good, 30 * DAY);

    let mut other_listing = good.clone();
    other_listing.lb_listing = alloy_primitives::B256::repeat_byte(0xaa);
    post(&chain, provider(4), &other_listing, DAY);

    // Under agreement already: skipped.
    seed_agreement(&chain, provider(5), 20003, 3600);
    agent.discovery_poll().await;
    post(&chain, provider(5), &good, DAY);

    // A head far behind the current one is not judged: the probes are.
    let mut behind = good.clone();
    behind.specs.head = 1;
    post(&chain, provider(6), &behind, DAY);

    let writes_before = chain.transactions().len();
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 2, "the seeded one and provider 6");
    assert!(
        agreements.iter().any(|a| a.record.provider == provider(6)),
        "a stale head is no reason to skip"
    );
    assert_eq!(chain.transactions().len() - writes_before, 2);
}

#[tokio::test]
async fn an_expired_offer_is_not_accepted() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    post(&chain, provider(1), &offer_for(&agent, &chain), 3600);
    chain.advance(blocks(3600));
    let writes_before = chain.transactions().len();

    agent.discovery_poll().await;
    assert!(agent.agreements().is_empty());
    assert_eq!(chain.transactions().len(), writes_before);
}

#[tokio::test]
async fn an_offer_that_does_not_decode_is_skipped() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    // Anyone can post against the listing. The broken one is the older.
    let broken = offer.encode().with(
        PAYLOAD_ATTRIBUTE,
        AttributeValue::Bytes(b"not json".to_vec()),
    );
    chain.write_as(provider(1), broken, Expiry::Seconds(DAY));
    chain.advance(1);
    let good = post(&chain, provider(2), &offer, DAY);

    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(agreements[0].record.offer, good);
}

#[tokio::test]
async fn more_offers_than_a_page_still_fill_the_slots_from_the_page() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let mut config = marketplace();
    config.max_providers = 3;
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    let address = |n: u64| {
        Address::from_word(alloy_primitives::B256::from(alloy_primitives::U256::from(
            n + 1,
        )))
    };
    // One more than a page, each a block after the last. The reconcile
    // skips a poll over a page; the discovery works the page it got.
    for n in 0..=PAGE_LIMIT {
        post(&chain, address(n), &offer, DAY);
        chain.advance(1);
    }

    agent.discovery_poll().await;
    let mut providers: Vec<Address> = agent
        .agreements()
        .iter()
        .map(|a| a.record.provider)
        .collect();
    providers.sort_unstable();
    assert_eq!(
        providers,
        [address(0), address(1), address(2)],
        "the three oldest"
    );
}

#[tokio::test]
async fn the_cap_full_waits_and_a_freed_slot_goes_to_the_oldest_offer() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let mut config = marketplace();
    config.max_providers = 2;
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");

    // Two slots. The first provider is accepted alone, so its record's
    // first life runs out before the second's. Every offer lives as
    // long as the LB accepts, so the waiting one is still alive then.
    let life = config.offer_max_lifetime.as_secs();
    let first = post(&chain, provider(1), &offer_for(&agent, &chain), life);
    agent.discovery_poll().await;
    chain.advance(100);
    let offer = offer_for(&agent, &chain);
    let second = post(&chain, provider(2), &offer, life);
    chain.advance(1);
    let third = post(&chain, provider(3), &offer, life);
    agent.discovery_poll().await;
    let accepted: Vec<_> = agent.agreements().iter().map(|a| a.record.offer).collect();
    assert_eq!(accepted.len(), 2);
    assert!(
        accepted.contains(&first) && accepted.contains(&second),
        "{accepted:?}"
    );
    assert!(!accepted.contains(&third), "the youngest waits");

    // Nothing changes while the cap is full.
    agent.discovery_poll().await;
    assert_eq!(agent.agreements().len(), 2);

    // The first agreement ends (never refreshed: its first life runs
    // out) while the second is still alive. Its offer has ended with
    // it, so it is not accepted again, and the oldest waiting offer
    // takes the freed slot, in the same poll.
    chain.advance(blocks(life) - 100);
    let fourth = post(&chain, provider(4), &offer, life);
    agent.discovery_poll().await;
    let accepted: Vec<_> = agent.agreements().iter().map(|a| a.record.offer).collect();
    assert_eq!(accepted.len(), 2, "{accepted:?}");
    assert!(!accepted.contains(&first), "its offer is gone too");
    assert!(accepted.contains(&second), "still alive");
    assert!(
        accepted.contains(&third),
        "the oldest waiting offer got the slot"
    );
    assert!(!accepted.contains(&fourth), "the newer one waits");
    let ports: Vec<u16> = agent
        .agreements()
        .iter()
        .map(|a| a.record.remote_port)
        .collect();
    assert!(
        ports.contains(&20000),
        "the freed port is reused: {ports:?}"
    );
}

#[tokio::test]
async fn one_provider_gets_one_agreement_from_its_oldest_offer() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    let older = post(&chain, provider(1), &offer, DAY);
    chain.advance(1);
    let newer = post(&chain, provider(1), &offer, DAY);

    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(agreements[0].record.offer, older);
    assert_ne!(agreements[0].record.offer, newer);
    assert_eq!(pool.snapshot().len(), 1);
}

#[tokio::test]
async fn the_lowest_free_port_is_assigned() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    seed_agreement(&chain, provider(1), 20000, 3600);
    seed_agreement(&chain, provider(2), 20002, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    post(&chain, provider(3), &offer, DAY);
    post(&chain, provider(4), &offer, DAY);

    agent.discovery_poll().await;
    let mut ports: Vec<u16> = agent
        .agreements()
        .iter()
        .map(|a| a.record.remote_port)
        .collect();
    ports.sort_unstable();
    assert_eq!(ports, [20000, 20001, 20002, 20003]);
}

#[tokio::test]
async fn an_unresolved_acceptance_is_adopted_at_the_next_poll_not_repeated() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    let offer_key = post(&chain, provider(1), &offer, DAY);
    let writes_before = chain.transactions().len();

    // The agreement lands, but the answer is a 504.
    chain.unresolved_next();
    agent.discovery_poll().await;
    assert!(agent.agreements().is_empty(), "not known yet");
    assert!(pool.snapshot().is_empty());
    assert_eq!(chain.transactions().len() - writes_before, 1, "it landed");

    // The next poll adopts what landed and accepts nothing twice.
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1);
    assert_eq!(agreements[0].record.offer, offer_key);
    assert_eq!(pool.snapshot().len(), 1);
    assert_eq!(
        chain.transactions().len() - writes_before,
        1,
        "no second agreement; the counter record is the flush's to open"
    );
}

#[tokio::test]
async fn a_port_bound_by_a_stale_tunnel_is_skipped() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let mut config = marketplace();
    config.max_providers = 2;
    // A range nothing else on this machine is likely to use.
    config.remote_port_start = 41100;
    // A tunnel whose agreement ended but whose client never left: the
    // tunnel server still has its port bound on loopback.
    let stale = tokio::net::TcpListener::bind("127.0.0.1:41100")
        .await
        .expect("binds");
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    post(&chain, provider(1), &offer, DAY);
    chain.advance(1);
    post(&chain, provider(2), &offer, DAY);

    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1, "the second slot has no usable port");
    assert_eq!(agreements[0].record.provider, provider(1));
    assert_eq!(
        agreements[0].record.remote_port, 41101,
        "past the bound one"
    );

    // The stale client leaves: its port is usable again.
    drop(stale);
    agent.discovery_poll().await;
    let mut ports: Vec<u16> = agent
        .agreements()
        .iter()
        .map(|a| a.record.remote_port)
        .collect();
    ports.sort_unstable();
    assert_eq!(ports, [41100, 41101]);
}

#[tokio::test]
async fn an_unresolved_acceptance_holds_its_port_and_slot() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let mut config = marketplace();
    config.max_providers = 2;
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    post(&chain, provider(1), &offer, DAY);
    chain.advance(1);
    post(&chain, provider(2), &offer, DAY);
    chain.advance(1);
    post(&chain, provider(3), &offer, DAY);

    // The first acceptance lands unanswered. It may have taken port
    // 20000 and a slot, so the same poll gives neither away.
    chain.unresolved_next();
    agent.discovery_poll().await;
    let agreements = agent.agreements();
    assert_eq!(agreements.len(), 1, "the second offer, known");
    assert_eq!(agreements[0].record.provider, provider(2));
    assert_eq!(agreements[0].record.remote_port, 20001);

    // The next poll adopts the first: two agreements, two ports, no
    // third at a cap of two.
    agent.discovery_poll().await;
    let mut agreements = agent.agreements();
    agreements.sort_by_key(|a| a.record.remote_port);
    assert_eq!(agreements.len(), 2);
    assert_eq!(agreements[0].record.provider, provider(1));
    assert_eq!(agreements[0].record.remote_port, 20000);
    assert_eq!(agreements[1].record.provider, provider(2));
    assert_eq!(agreements[1].record.remote_port, 20001);
}

#[tokio::test]
async fn an_agreement_stands_when_its_counter_record_does_not_follow() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    post(&chain, provider(1), &offer, DAY);

    chain.fail_sidecar_after(1, "connection refused");
    agent.discovery_poll().await;
    assert_eq!(agent.agreements().len(), 1, "the agreement landed");
    assert_eq!(pool.snapshot().len(), 1);
    assert!(
        counter_records(&chain).await.is_empty(),
        "the counter record did not"
    );
    let key = agent.agreements()[0].key;
    assert_eq!(agent.open_counters()[&key], None, "known to need one");

    chain.heal();
    agent.discovery_poll().await;
    assert_eq!(agent.agreements().len(), 1, "not accepted again");
}

#[tokio::test]
async fn a_failed_acceptance_is_retried_at_the_next_poll() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let offer = offer_for(&agent, &chain);
    post(&chain, provider(1), &offer, DAY);

    chain.fail_sidecar("gas required exceeds allowance");
    agent.discovery_poll().await;
    assert!(agent.agreements().is_empty());
    assert!(pool.snapshot().is_empty());

    chain.heal();
    agent.discovery_poll().await;
    assert_eq!(agent.agreements().len(), 1);
    assert_eq!(counter_records(&chain).await.len(), 1);
}
