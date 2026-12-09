//! The relay check over fakes: a fake chain the page of keys is read
//! from.

use std::{sync::Arc, time::Duration};

use alloy_primitives::Address;
use lb::{
    chain::{records::Attributes, writer::Expiry},
    config,
    pool::{Pool, Provider},
    relay_check::InFlight,
    sample_keys::SampleKeys,
};

mod common;
use common::fake_chain::FakeChain;

const CHAIN_ID: u64 = 1337;

/// A provider's pool entry, and a page of keys read from a chain with
/// `entities` live entities.
struct Setup {
    provider: Arc<Provider>,
    keys: SampleKeys,
    in_flight: Arc<InFlight>,
}

async fn setup(entities: usize) -> Setup {
    let chain = FakeChain::new(Address::ZERO, CHAIN_ID);
    chain.advance(200);
    for _ in 0..entities {
        chain.write_as(Address::ZERO, Attributes::default(), Expiry::Seconds(3600));
    }
    let pool = Pool::new(&[config::Provider {
        id: "p0".into(),
        url: "http://127.0.0.1:1".into(),
    }])
    .expect("the url parses");
    let keys = SampleKeys::new(Duration::from_secs(3600));
    keys.load_if_due(&chain, chain.head(), chain.head()).await;
    Setup {
        provider: pool.get("p0").expect("in the pool"),
        keys,
        in_flight: Arc::new(InFlight::default()),
    }
}

#[tokio::test]
async fn a_key_in_flight_is_not_claimed_again() {
    let setup = setup(2).await;
    let claim = || setup.in_flight.claim(&setup.keys, setup.provider.clone());
    let first = claim().expect("a key");
    let second = claim().expect("the other key");
    assert_ne!(first.key(), second.key());
    assert!(claim().is_none(), "both keys are in flight");
}

#[tokio::test]
async fn a_dropped_claim_takes_its_key_out_of_flight() {
    let setup = setup(1).await;
    let claim = || setup.in_flight.claim(&setup.keys, setup.provider.clone());
    let first = claim().expect("a key");
    let key = first.key();
    assert!(setup.in_flight.contains(&key));
    drop(first);
    assert!(!setup.in_flight.contains(&key));
    assert_eq!(claim().expect("the freed key").key(), key);
}

#[tokio::test]
async fn a_page_never_read_gives_no_claim() {
    let setup = setup(1).await;
    let unread = SampleKeys::new(Duration::from_secs(3600));
    assert!(
        setup
            .in_flight
            .claim(&unread, setup.provider.clone())
            .is_none()
    );
}
