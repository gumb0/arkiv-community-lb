//! The marketplace agent over the fake chain: the settlement period,
//! which closes a counter record and opens the next, and the
//! agreement's end.

mod common;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use common::fake_chain::FakeChain;
use common::marketplace::*;
use lb::{chain::records::CounterState, config::Marketplace, pool::Pool};

/// A marketplace with short periods, so a flush by hand can close one.
fn short_periods() -> Marketplace {
    Marketplace {
        settlement_period: Duration::from_secs(20),
        flush_interval: Duration::from_secs(20),
        ..marketplace()
    }
}

#[tokio::test]
async fn a_period_over_closes_the_record_and_opens_its_successor() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = short_periods();
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 3);
    chain.advance(20);
    let head = chain.head();
    let writes_before = chain.transactions().len();

    agent.flush().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 13, "what the entry counted this period");
    assert_eq!(closed.opened_block, 1, "the period it covers");
    assert_eq!(closed.closed_block, Some(head));
    assert_eq!(
        chain.transactions().len() - writes_before,
        2,
        "the close, then the successor"
    );
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        0,
        "the written period leaves the entry"
    );

    let records = counter_records(&chain).await;
    let successor = records
        .iter()
        .find(|record| record.key != key)
        .expect("the successor");
    assert_eq!(successor.record.state, CounterState::Open);
    assert_eq!(successor.record.count, 0, "it counts from here");
    assert_eq!(successor.record.opened_block, head, "the close's block");
    assert_eq!(successor.record.agreement, agreement);
    assert_eq!(successor.record.wei_per_call, RATE);

    // The next period counts into the successor.
    serve(&pool, provider(1), 2);
    agent.flush().await;
    assert_eq!(counter(&chain, successor.key).await.count, 2);
    assert_eq!(
        counter(&chain, key).await.count,
        13,
        "the closed one stands"
    );
}

#[tokio::test]
async fn a_patched_record_still_closes_at_the_end_of_its_own_period() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = short_periods();
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    // The period runs from block 1 and lasts ten blocks.
    let key = seed_counter(&chain, agreement, provider(1), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 3);
    chain.advance(5);

    // A count is written mid-period. The block the period runs from is
    // the record's, not this write's: taken from the head here, the
    // period would be pushed out at every flush and a provider that
    // keeps serving would never be paid.
    agent.flush().await;
    let patched = counter(&chain, key).await;
    assert_eq!(patched.count, 3);
    assert_eq!(patched.state, CounterState::Open);
    assert_eq!(patched.opened_block, 1, "the period still runs from 1");

    // Nothing more is served, so the entry and the record agree. The
    // period is over all the same, and a record with a count closes.
    chain.advance(6);
    let head = chain.head();
    assert!(head >= 11, "past the period's end");
    agent.flush().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed, "an idle period closes");
    assert_eq!(closed.count, 3, "with the count it already carried");
    assert_eq!(closed.opened_block, 1);
    assert_eq!(closed.closed_block, Some(head));
    let records = counter_records(&chain).await;
    let successor = records
        .iter()
        .find(|record| record.key != key)
        .expect("the successor");
    assert_eq!(successor.record.count, 0);
    assert_eq!(successor.record.opened_block, head);
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_record_with_no_count_stays_open_past_its_period() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &short_periods(), &pool)
        .await
        .expect("starts");
    chain.advance(100);
    let writes_before = chain.transactions().len();

    agent.flush().await;
    assert_eq!(chain.transactions().len(), writes_before, "nothing written");
    assert_eq!(counter(&chain, key).await.state, CounterState::Open);
    assert_eq!(counter_records(&chain).await.len(), 1, "no successor");
}

#[tokio::test]
async fn a_close_that_did_not_land_gets_no_successor_and_is_closed_next_time() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &short_periods(), &pool)
        .await
        .expect("starts");
    serve(&pool, provider(1), 3);
    chain.advance(20);

    chain.fail_sidecar("gas required exceeds allowance");
    agent.flush().await;
    assert_eq!(counter(&chain, key).await.state, CounterState::Open);
    assert_eq!(counter_records(&chain).await.len(), 1, "no successor");
    assert_eq!(
        pool.snapshot()[0].served.load(Ordering::Relaxed),
        13,
        "the period is still the entry's to write"
    );

    chain.heal();
    serve(&pool, provider(1), 1);
    agent.flush().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 14, "the count of this flush");
    assert_eq!(counter_records(&chain).await.len(), 2);
    assert_eq!(pool.snapshot()[0].served.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn one_flush_writes_each_agreement_its_own_count() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = short_periods();
    // One with no record at all, one with a record still in its
    // period, one with a record whose period is over. Seeded a block
    // apart, so they join the pool in this order and the one that
    // closes is not the first member.
    let fresh = seed_agreement(&chain, provider(3), 20002, 3 * DAY);
    chain.advance(1);
    let counting = seed_agreement(&chain, provider(2), 20001, 3 * DAY);
    chain.advance(1);
    let closing = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let closing_key = seed_counter(&chain, closing, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    assert_eq!(
        pool.snapshot()[0].id,
        format!("{:#x}", provider(3)),
        "the closing one is not first"
    );
    chain.advance(20);
    let counting_key = seed_counter(&chain, counting, provider(2), 0, chain.head());
    serve(&pool, provider(1), 1);
    serve(&pool, provider(2), 2);
    serve(&pool, provider(3), 3);

    agent.flush().await;

    let closed = counter(&chain, closing_key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 11, "its own record's count and its own one");
    let open = counter(&chain, counting_key).await;
    assert_eq!(open.state, CounterState::Open, "its period is not over");
    assert_eq!(open.count, 2, "its own two");
    let opened: Vec<_> = counter_records(&chain)
        .await
        .into_iter()
        .filter(|record| record.record.agreement == fresh)
        .collect();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].record.count, 0, "opened at zero");

    // Only the closed period left its entry.
    assert_eq!(served_by(&pool, provider(1)), 0);
    assert_eq!(served_by(&pool, provider(2)), 2);
    assert_eq!(served_by(&pool, provider(3)), 3);
}

#[tokio::test]
async fn a_flush_over_the_transaction_limit_lands_in_several() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let records: Vec<_> = (1..=3)
        .map(|n| {
            let agreement = seed_agreement(&chain, provider(n), 20000 + u16::from(n), 3 * DAY);
            seed_counter(&chain, agreement, provider(n), 0, 1)
        })
        .collect();
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    for n in 1..=3 {
        serve(&pool, provider(n), u64::from(n));
    }
    // Room for two patches per transaction: three need at least two.
    chain.set_operation_limit(2);
    let writes_before = chain.transactions().len();

    agent.flush().await;
    for (n, key) in records.iter().enumerate() {
        assert_eq!(
            counter(&chain, *key).await.count,
            n as u64 + 1,
            "every count lands, whichever part carried it"
        );
    }
    assert!(chain.transactions().len() - writes_before >= 2, "split");
}

#[tokio::test]
async fn a_close_whose_answer_was_lost_is_not_counted_into_the_next_period() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = short_periods();
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 3);
    chain.advance(20);

    // The close lands, and its answer never reaches the LB.
    chain.unresolved_next();
    agent.flush().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 13, "the period is written and paid");

    // Only the four served since reach the next period; the thirteen
    // are paid by the closed record already. Two flushes: the first
    // finds the record closed, takes its count off the entry and opens
    // a successor at zero, the second writes the entry's count into it.
    serve(&pool, provider(1), 4);
    agent.flush().await;
    assert_eq!(
        served_by(&pool, provider(1)),
        4,
        "the closed period left the entry"
    );
    agent.flush().await;
    let records = counter_records(&chain).await;
    assert_eq!(records.len(), 2, "the closed record and one successor");
    let successor = records
        .iter()
        .find(|record| record.key != key)
        .expect("a successor was opened");
    assert_eq!(
        counter(&chain, successor.key).await.count,
        4,
        "only what came after the close"
    );
    assert_eq!(counter(&chain, key).await.count, 13, "the closed stands");
}

#[tokio::test]
async fn a_successor_that_did_not_land_is_opened_at_the_next_flush() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = short_periods();
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 3);
    chain.advance(20);

    // The close lands and the batch that carries its successor does not.
    chain.fail_sidecar_after(1, "connection refused");
    agent.flush().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 13, "the period is written and paid");
    assert_eq!(counter_records(&chain).await.len(), 1, "no successor");
    assert_eq!(
        served_by(&pool, provider(1)),
        0,
        "the closed period left the entry"
    );

    // The agreement has no open record, so the next flush opens one,
    // and the one after writes what has been served since.
    chain.heal();
    serve(&pool, provider(1), 4);
    agent.flush().await;
    let records = counter_records(&chain).await;
    let successor = records
        .iter()
        .find(|record| record.key != key)
        .expect("opened");
    assert_eq!(successor.record.count, 0, "opened at zero");
    agent.flush().await;
    assert_eq!(counter(&chain, successor.key).await.count, 4);
    assert_eq!(counter(&chain, key).await.count, 13, "the closed stands");
}

#[tokio::test]
async fn a_deliberate_stop_writes_the_counts_and_nothing_else() {
    let chain = FakeChain::new(LB, 1337);
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    // A second record for that agreement, which a scheduled flush
    // would delete.
    chain.advance(1);
    let duplicate = seed_counter(&chain, agreement, provider(1), 0, 2);
    // An agreement with no record, which a scheduled flush would open
    // one for, and a record nobody counts for, which it would close.
    let bare = seed_agreement(&chain, provider(2), 20001, 3 * DAY);
    let stray = seed_counter(
        &chain,
        alloy_primitives::B256::repeat_byte(0x9c),
        provider(3),
        5,
        1,
    );
    let mut config = service_config();
    // A period long over: a scheduled flush would close the record.
    let marketplace = config.marketplace.as_mut().expect("present");
    marketplace.settlement_period = Duration::from_secs(20);
    marketplace.flush_interval = Duration::from_secs(3600);
    chain.advance(100);
    let service = lb::service::start_with(config, Some((chain.clone(), chain.clone())))
        .await
        .expect("starts");
    serve(&service.pool, provider(1), 3);
    serve(&service.pool, provider(2), 4);
    let writes_before = chain.transactions().len();

    service.shutdown().await;
    let record = counter(&chain, key).await;
    assert_eq!(record.count, 13, "written at the stop");
    assert_eq!(record.state, CounterState::Open, "no close at a stop");
    assert_eq!(
        counter(&chain, stray).await.state,
        CounterState::Open,
        "the stray waits for a scheduled flush"
    );
    assert_eq!(
        counter(&chain, duplicate).await.count,
        0,
        "the duplicate waits for one too"
    );
    assert!(
        counter_records(&chain)
            .await
            .iter()
            .all(|record| record.record.agreement != bare),
        "no record is opened for the one without: its four requests are lost"
    );
    assert_eq!(counter_records(&chain).await.len(), 3, "nothing opened");
    assert_eq!(
        chain.transactions().len() - writes_before,
        1,
        "one write, and the stop is over"
    );
}

#[tokio::test]
async fn an_agreement_that_ends_closes_its_record_with_what_it_served() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 60);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 2);
    chain.advance(31);

    agent.discovery_poll().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(
        closed.count, 12,
        "the record's count and the two since the last flush"
    );
    assert_eq!(closed.closed_block, Some(chain.head()));
    assert_eq!(closed.opened_block, 1, "the period it covers");
    assert_eq!(closed.provider, provider(1));
    assert_eq!(closed.wei_per_call, RATE);
    assert!(agent.agreements().is_empty());
    assert!(pool.snapshot().is_empty());
}

#[tokio::test]
async fn an_agreement_that_ends_without_a_count_deletes_its_record() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 60);
    let key = seed_counter(&chain, agreement, provider(1), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    chain.advance(31);

    agent.discovery_poll().await;
    assert!(
        chain.entity(key).is_none(),
        "deleted: a closed record at zero would be a receipt for nothing"
    );
    assert!(counter_records(&chain).await.is_empty());
}

/// Whatever the entry counted goes with it. That loses nothing in
/// practice: a provider that served anything was eligible, so its
/// agreement record was extended every hour and expires three days
/// after it stops being eligible, and every flush in those three days
/// opens a record for an agreement without one. A provider that never
/// became eligible never served.
#[tokio::test]
async fn an_agreement_that_ends_without_a_record_writes_nothing() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    seed_agreement(&chain, provider(1), 20000, 60);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 2);
    chain.advance(31);
    let writes_before = chain.transactions().len();

    agent.discovery_poll().await;
    assert_eq!(chain.transactions().len(), writes_before);
    assert!(agent.agreements().is_empty());
}

#[tokio::test]
async fn a_period_over_the_cap_closes_at_the_cap_and_the_excess_is_not_carried_over() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let config = Marketplace {
        max_calls_per_period: 5,
        ..short_periods()
    };
    let agreement = seed_agreement(&chain, provider(1), 20000, 3 * DAY);
    let key = seed_counter(&chain, agreement, provider(1), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &config, &pool).await.expect("starts");
    serve(&pool, provider(1), 8);
    chain.advance(20);

    agent.flush().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 5);
    assert_eq!(
        served_by(&pool, provider(1)),
        0,
        "the whole period leaves the entry, the three over the cap too"
    );
    let successor = counter_records(&chain)
        .await
        .into_iter()
        .find(|record| record.key != key)
        .expect("the successor");
    assert_eq!(successor.record.count, 0);

    serve(&pool, provider(1), 2);
    agent.flush().await;
    assert_eq!(
        counter(&chain, successor.key).await.count,
        2,
        "the next period counts its own requests only"
    );
}

#[tokio::test]
async fn an_agreement_that_ends_over_the_cap_is_closed_at_the_cap() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 60);
    let key = seed_counter(&chain, agreement, provider(1), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &capped_at(5), &pool).await.expect("starts");
    serve(&pool, provider(1), 8);
    chain.advance(31);

    agent.discovery_poll().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 5);
}

#[tokio::test]
async fn only_the_agreement_that_ended_is_written_for() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let ending = seed_agreement(&chain, provider(1), 20000, 60);
    let ending_key = seed_counter(&chain, ending, provider(1), 10, 1);
    let staying = seed_agreement(&chain, provider(2), 20001, 3 * DAY);
    let staying_key = seed_counter(&chain, staying, provider(2), 5, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 1);
    serve(&pool, provider(2), 3);
    chain.advance(31);

    agent.discovery_poll().await;
    assert_eq!(counter(&chain, ending_key).await.count, 11);
    let staying_record = counter(&chain, staying_key).await;
    assert_eq!(staying_record.state, CounterState::Open);
    assert_eq!(staying_record.count, 5, "its count waits for the flush");
    assert_eq!(served_by(&pool, provider(2)), 8, "and stays on its entry");
}

#[tokio::test]
async fn two_agreements_that_end_at_once_are_written_for_in_one_batch() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let counted = seed_agreement(&chain, provider(1), 20000, 60);
    let counted_key = seed_counter(&chain, counted, provider(1), 10, 1);
    let empty = seed_agreement(&chain, provider(2), 20001, 60);
    let empty_key = seed_counter(&chain, empty, provider(2), 0, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 2);
    chain.advance(31);
    let writes_before = chain.transactions().len();

    agent.discovery_poll().await;
    let closed = counter(&chain, counted_key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 12);
    assert!(
        chain.entity(empty_key).is_none(),
        "the empty one is deleted"
    );
    assert_eq!(
        chain.transactions().len() - writes_before,
        1,
        "a close and a delete, in one batch"
    );
    assert!(agent.agreements().is_empty());
    assert!(pool.snapshot().is_empty());
}

#[tokio::test]
async fn a_final_write_that_did_not_land_leaves_the_record_open() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 60);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 2);
    chain.advance(31);

    chain.fail_sidecar("gas required exceeds allowance");
    agent.discovery_poll().await;
    assert_eq!(counter(&chain, key).await.state, CounterState::Open);
    assert!(
        agent.agreements().is_empty(),
        "the agreement is over either way"
    );
    assert!(pool.snapshot().is_empty(), "and its entry is gone with it");
}

#[tokio::test]
async fn a_record_whose_agreement_is_gone_is_closed_at_the_flush() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    // Records of agreements this LB no longer has: a final write that
    // did not land, or records found at a start.
    let counted = seed_counter(
        &chain,
        alloy_primitives::B256::repeat_byte(0x9c),
        provider(1),
        5,
        1,
    );
    let empty = seed_counter(
        &chain,
        alloy_primitives::B256::repeat_byte(0x9d),
        provider(2),
        0,
        1,
    );
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    chain.advance(3);

    agent.flush().await;
    let closed_at = chain.head();
    let closed = counter(&chain, counted).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 5, "the count it holds is all there is");
    assert_eq!(closed.closed_block, Some(chain.head()));
    assert!(chain.entity(empty).is_none(), "deleted: it never counted");

    // A closed record is not an open one, so no later flush finds it.
    let writes_before = chain.transactions().len();
    chain.advance(3);
    agent.flush().await;
    assert_eq!(chain.transactions().len(), writes_before, "nothing more");
    assert_eq!(counter(&chain, counted).await.closed_block, Some(closed_at));
}

#[tokio::test]
async fn a_gone_agreement_with_two_open_records_keeps_the_oldest_closed() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = alloy_primitives::B256::repeat_byte(0x9c);
    let oldest = seed_counter(&chain, agreement, provider(1), 7, 1);
    chain.advance(3);
    let younger = seed_counter(&chain, agreement, provider(1), 0, 4);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");

    agent.flush().await;
    assert!(chain.entity(younger).is_none(), "the younger is deleted");
    let closed = counter(&chain, oldest).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(closed.count, 7, "the count the oldest holds");
    assert_eq!(counter_records(&chain).await.len(), 1);
}

#[tokio::test]
async fn a_final_write_that_did_not_land_is_closed_at_the_next_flush() {
    let chain = FakeChain::new(LB, CHAIN_ID);
    let agreement = seed_agreement(&chain, provider(1), 20000, 60);
    let key = seed_counter(&chain, agreement, provider(1), 10, 1);
    let pool = Arc::new(Pool::new(&[]).expect("empty pool"));
    let agent = start(&chain, &marketplace(), &pool).await.expect("starts");
    serve(&pool, provider(1), 2);
    chain.advance(31);

    chain.fail_sidecar("gas required exceeds allowance");
    agent.discovery_poll().await;
    assert_eq!(counter(&chain, key).await.state, CounterState::Open);

    chain.heal();
    agent.flush().await;
    let closed = counter(&chain, key).await;
    assert_eq!(closed.state, CounterState::Closed);
    assert_eq!(
        closed.count, 10,
        "what the last flush wrote: the two since went with the entry"
    );
}
