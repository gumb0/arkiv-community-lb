//! The marketplace agent over the fake chain: the counter records it
//! reads back, and the flush that writes what each provider served.

mod common;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use common::fake_chain::{FakeChain, blocks};
use common::marketplace::*;
use lb::{
    chain::{
        ChainWriter,
        reader::PAGE_LIMIT,
        records::{AttributeValue, CounterRecord, CounterState, PAYLOAD_ATTRIBUTE, Record, Stored},
        writer::{Delete, Expiry},
    },
    marketplace::agent::{OpenCounter, StartError},
    pool::Pool,
};

#[tokio::test]
async fn an_open_counter_record_reloads_at_start() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    chain.advance(5);
    let counter = seed_counter(&chain, agreement, provider(1), 48213, 900);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert_eq!(
        agent.open_counters()[&agreement],
        Some(OpenCounter {
            key: counter,
            opened_block: 900,
        })
    );
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        48213,
        "the period's count so far, counted on from"
    );
}

#[tokio::test]
async fn an_agreement_without_an_open_record_is_known_to_need_one() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert_eq!(agent.open_counters()[&agreement], None);
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn of_two_open_records_for_one_agreement_the_oldest_counts() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    let first = seed_counter(&chain, agreement, provider(1), 10, 1);
    chain.advance(3);
    seed_counter(&chain, agreement, provider(1), 0, 4);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let open = agent.open_counters()[&agreement]
        .clone()
        .expect("one counts");
    assert_eq!(open.key, first);
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        10,
        "the oldest record's count, not the younger's"
    );
}

#[tokio::test]
async fn an_open_record_of_a_gone_agreement_is_not_counted() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    seed_counter(
        &chain,
        alloy_primitives::B256::repeat_byte(0x9c),
        provider(1),
        5,
        1,
    );
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert!(agent.open_counters().is_empty());
}

#[tokio::test]
async fn an_agreement_adopted_at_a_poll_learns_its_open_record() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    let counter = seed_counter(&chain, agreement, provider(1), 7, 1);

    agent.discovery_poll().await;
    let open = agent.open_counters()[&agreement]
        .clone()
        .expect("learned at the poll");
    assert_eq!(open.key, counter);
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        7,
        "the entry counts on from the record"
    );

    // The same read runs at every poll, and a record already known is
    // not counted in a second time.
    agent.discovery_poll().await;
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 7);

    // Gone from the chain: gone from the agent's records too.
    chain.advance(blocks(3600));
    agent.discovery_poll().await;
    assert!(agent.open_counters().is_empty());
}

#[tokio::test]
async fn a_counter_record_deleted_from_the_chain_is_forgotten() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    let key = seed_counter(&chain, agreement, provider(1), 5, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert_eq!(
        agent.open_counters()[&agreement]
            .clone()
            .expect("known")
            .key,
        key
    );

    chain
        .delete(&Delete { entity_key: key })
        .await
        .expect("deleted");
    agent.discovery_poll().await;
    assert_eq!(
        agent.open_counters()[&agreement],
        None,
        "the next flush opens a fresh one"
    );
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        5,
        "what the record counted is the entry's now"
    );
}

#[tokio::test]
async fn each_provider_is_seeded_from_the_record_of_its_own_agreement() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let first = seed_agreement(&chain, provider(1), 20000, 3600);
    let second = seed_agreement(&chain, provider(2), 20001, 3600);
    seed_counter(&chain, first, provider(1), 11, 1);
    // A record that counted nothing yet, which seeds nothing.
    seed_counter(&chain, second, provider(2), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");

    assert_eq!(agent.open_counters().len(), 2);
    for (address, count) in [(provider(1), 11), (provider(2), 0)] {
        let entry = pool.get(&format!("{address:#x}")).expect("in the pool");
        assert_eq!(
            entry.served.load(Ordering::Relaxed),
            count,
            "{address} counts from its own record"
        );
    }
}

#[tokio::test]
async fn a_counter_record_that_does_not_decode_is_skipped() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    let broken = CounterRecord {
        agreement,
        provider: provider(1),
        state: CounterState::Open,
        count: 5,
        wei_per_call: RATE,
        opened_block: 1,
        closed_block: None,
    }
    .encode()
    .with(
        PAYLOAD_ATTRIBUTE,
        AttributeValue::Bytes(b"not json".to_vec()),
    );
    chain.write_as(LB, broken, Expiry::Seconds(180 * DAY));
    chain.advance(1);
    let good = seed_counter(&chain, agreement, provider(1), 9, 2);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");

    // The broken one is older, so only skipping it leaves the good one.
    assert_eq!(
        agent.open_counters()[&agreement]
            .clone()
            .expect("the one that decodes")
            .key,
        good
    );
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 9);
}

#[tokio::test]
async fn a_record_replaced_by_another_is_not_counted_in_again() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    let first = seed_counter(&chain, agreement, provider(1), 5, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 5);

    // The record is gone and another stands in its place, by a hand or
    // by a write whose answer was lost.
    chain
        .delete(&Delete { entity_key: first })
        .await
        .expect("deleted");
    let second = seed_counter(&chain, agreement, provider(1), 5, 1);
    agent.discovery_poll().await;
    assert_eq!(
        agent.open_counters()[&agreement]
            .clone()
            .expect("the one on the chain")
            .key,
        second
    );
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        5,
        "the entry was already counting: the count is not added twice"
    );
}

#[tokio::test]
async fn a_poll_over_a_page_of_open_records_leaves_memory_as_it_is() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    assert_eq!(agent.open_counters()[&agreement], None, "none at start");

    // More records than a page: the count is read, the page is not, so
    // the agreement's record stays unknown and nothing is counted in.
    for _ in 0..=PAGE_LIMIT {
        seed_counter(&chain, agreement, provider(1), 7, 1);
    }
    agent.discovery_poll().await;
    assert_eq!(agent.open_counters()[&agreement], None);
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn refuses_to_start_when_the_open_records_do_not_fit_one_page() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3600);
    for _ in 0..=PAGE_LIMIT {
        seed_counter(&chain, agreement, provider(1), 0, 1);
    }
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let error = start(&chain, &marketplace(), &pool)
        .await
        .expect_err("refuses");
    assert!(
        matches!(error, StartError::TooManyCounters { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_flush_writes_what_the_provider_served() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 5);
    let writes_before = chain.transactions().len();

    agent.flush().await;
    let record = counter(&chain, key).await;
    assert_eq!(
        record.count, 15,
        "the record's own count and the five since"
    );
    assert_eq!(record.state, CounterState::Open);
    assert_eq!(record.opened_block, 1, "the opening block stays");
    assert_eq!(
        chain.transactions().len() - writes_before,
        1,
        "one patch, in one batch"
    );

    // The record already says what the entry counted: nothing written.
    agent.flush().await;
    assert_eq!(chain.transactions().len() - writes_before, 1);

    serve(&pool, provider(1), 2);
    agent.flush().await;
    assert_eq!(counter(&chain, key).await.count, 17);
}

#[tokio::test]
async fn an_lb_killed_without_its_stop_flush_resumes_from_the_last_flush() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 5);
    agent.flush().await;
    serve(&pool, provider(1), 3);
    assert_eq!(served_by(&pool, provider(1)), 18, "three since the flush");

    // The kill: the process is gone with its memory, and the stop
    // flush a deliberate stop makes never ran.
    drop(agent);
    drop(pool);

    // The next process reads the chain: the three are lost, the
    // fifteen are not, and nothing is counted twice.
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    assert_eq!(
        served_by(&pool, provider(1)),
        15,
        "the last flushed count: not zero, not the count before the kill"
    );
    serve(&pool, provider(1), 1);
    agent.flush().await;
    assert_eq!(counter(&chain, key).await.count, 16);
}

#[tokio::test]
async fn a_flush_whose_answer_was_lost_is_not_counted_twice_by_the_next() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 5);

    // The patch lands and its answer never arrives; the LB runs on.
    chain.unresolved_next();
    agent.flush().await;
    assert_eq!(counter(&chain, key).await.count, 15, "it landed");
    let writes = chain.transactions().len();

    // A patch carries the entry's total, not what was served since:
    // the next flush finds the record already saying it and writes
    // nothing, and after more is served writes the new total.
    agent.flush().await;
    assert_eq!(chain.transactions().len(), writes, "nothing to write");
    assert_eq!(counter(&chain, key).await.count, 15);
    serve(&pool, provider(1), 2);
    agent.flush().await;
    assert_eq!(counter(&chain, key).await.count, 17);
}

#[tokio::test]
async fn a_kill_after_a_flush_whose_answer_was_lost_loses_nothing() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 5);
    // The flush lands, but its answer never reaches the LB, and the
    // process is killed before it could find out.
    chain.unresolved_next();
    agent.flush().await;
    assert_eq!(counter(&chain, key).await.count, 15, "it landed");
    drop(agent);
    drop(pool);

    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    assert_eq!(
        served_by(&pool, provider(1)),
        15,
        "read back from the chain"
    );
    agent.flush().await;
    assert_eq!(
        counter(&chain, key).await.count,
        15,
        "nothing counted twice"
    );
}

#[tokio::test]
async fn an_agreement_without_a_record_gets_a_fresh_one_at_zero() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let config = marketplace();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 4);
    chain.advance(7);

    agent.flush().await;
    let records = counter_records(&chain).await;
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.record.agreement, agreement);
    assert_eq!(record.record.provider, provider(1));
    assert_eq!(
        record.record.count, 0,
        "opened at zero: the count follows by patch"
    );
    assert_eq!(record.record.state, CounterState::Open);
    assert_eq!(record.record.opened_block, chain.head());
    assert_eq!(record.record.wei_per_call, RATE);
    assert_eq!(
        record.expires_at,
        chain.head() + blocks(config.counter_record_life.as_secs())
    );

    // The record is remembered at the next read, and the next flush
    // writes the count into it. What was served before it existed is
    // still on the entry, so nothing is lost by opening at zero.
    serve(&pool, provider(1), 1);
    agent.flush().await;
    assert_eq!(counter_records(&chain).await.len(), 1, "no second record");
    assert_eq!(counter(&chain, record.key).await.count, 5);
}

#[tokio::test]
async fn a_record_this_flush_opened_is_not_counted_into_the_entry_again() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 6);

    // The create lands and its answer is lost, so the LB does not know
    // the key. The record it left behind carries nothing to count.
    chain.unresolved_next();
    agent.flush().await;
    assert_eq!(counter_records(&chain).await.len(), 1, "it landed");
    agent.discovery_poll().await;
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        6,
        "read back, and nothing added to the entry"
    );

    agent.flush().await;
    assert_eq!(counter_records(&chain).await[0].record.count, 6);
}

#[tokio::test]
async fn a_flush_that_cannot_read_the_chain_writes_nothing() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 3);
    let writes_before = chain.transactions().len();

    chain.fail_reference("connection refused");
    agent.flush().await;
    assert_eq!(chain.transactions().len(), writes_before);

    chain.heal();
    agent.flush().await;
    assert_eq!(
        counter(&chain, key).await.count,
        13,
        "written the next time"
    );
}

#[tokio::test]
async fn a_flush_that_did_not_land_is_made_again_at_the_next_one() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 3);

    chain.fail_sidecar("gas required exceeds allowance");
    agent.flush().await;
    assert_eq!(counter(&chain, key).await.count, 10, "nothing written");

    chain.heal();
    serve(&pool, provider(1), 2);
    agent.flush().await;
    assert_eq!(
        counter(&chain, key).await.count,
        15,
        "the count of the moment, not the one the failed write carried"
    );
}

#[tokio::test]
async fn the_agent_flushes_on_its_interval() {
    let chain = FakeChain::new(LB, 1337);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 0, 1);
    let mut config = service_config();
    config.marketplace.as_mut().expect("present").flush_interval = Duration::from_millis(20);
    let service = lb::service::start_with(config, Some((chain.clone(), chain.clone())))
        .await
        .expect("starts");
    serve(&service.pool, provider(1), 1);

    wait_for("the count reaches the chain", || {
        chain.entity(key).is_some_and(|entity| {
            Stored::<CounterRecord>::decode(&entity.as_arkiv_entity())
                .map(|stored| stored.record.count == 1)
                .unwrap_or(false)
        })
    })
    .await;
    service.shutdown().await;
}

#[tokio::test]
async fn a_younger_open_record_is_deleted_at_the_flush() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let oldest = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    // A create whose answer was lost, landing after the LB had opened
    // another: two open records for one agreement.
    chain.advance(3);
    let younger = seed_counter(&chain, agreement, provider(1), 0, 4);

    agent.flush().await;
    assert!(chain.entity(younger).is_none(), "the younger is deleted");
    assert_eq!(counter_records(&chain).await.len(), 1);
    assert_eq!(
        counter(&chain, oldest).await.count,
        10,
        "the oldest counts on, untouched"
    );
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 10);

    serve(&pool, provider(1), 2);
    agent.flush().await;
    assert_eq!(counter(&chain, oldest).await.count, 12);
}

#[tokio::test]
async fn a_count_over_the_cap_is_written_as_the_cap() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &capped_at(5), &pool).await.expect("starts");
    serve(&pool, provider(1), 8);

    agent.flush().await;
    assert_eq!(
        counter(&chain, key).await.count,
        5,
        "the cap, not the count"
    );
    assert_eq!(served_by(&pool, provider(1)), 8, "the entry keeps counting");

    // Over the cap, the record already says all it will: nothing written.
    serve(&pool, provider(1), 1);
    let writes_before = chain.transactions().len();
    agent.flush().await;
    assert_eq!(chain.transactions().len(), writes_before);
    assert_eq!(counter(&chain, key).await.count, 5);
}

#[tokio::test]
async fn a_cap_lowered_below_a_records_count_writes_the_record_down_to_it() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    // Written under a higher cap, before a restart with this one.
    let key = seed_counter(&chain, agreement, provider(1), 8, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &capped_at(5), &pool).await.expect("starts");

    agent.flush().await;
    assert_eq!(counter(&chain, key).await.count, 5);
    assert_eq!(
        served_by(&pool, provider(1)),
        8,
        "the entry keeps its count"
    );
}
