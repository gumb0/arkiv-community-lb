//! What the marketplace suites share: an agent over the fake chain,
//! and the records and requests the tests seed it with.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use super::fake_chain::FakeChain;
use alloy_primitives::Address;
use lb::chain::reader::Query;
use lb::{
    chain::{
        ChainReader,
        records::{
            Agreement, CounterRecord, CounterState, Hardware, KIND_COUNTER, Offer, Record, Specs,
            Stored, Wei,
        },
        writer::Expiry,
    },
    config::Marketplace,
    marketplace::agent::{Agent, StartError},
    pool::Pool,
};

pub const LB: Address = Address::repeat_byte(0x11);
pub const RATE: Wei = Wei::new(1_000_000_000_000_000);

pub fn marketplace() -> Marketplace {
    Marketplace {
        writer_url: "http://127.0.0.1:8560/".to_owned(),
        wei_per_call: RATE,
        tunnel_server: "203.0.113.10:7000".to_owned(),
        max_providers: 100,
        remote_port_start: 20000,
        discovery_interval: Duration::from_secs(300),
        refresh_interval: Duration::from_secs(3600),
        agreement_life: Duration::from_secs(3 * 24 * 3600),
        listing_life: Duration::from_secs(30 * 24 * 3600),
        counter_record_life: Duration::from_secs(180 * 24 * 3600),
        offer_max_lifetime: Duration::from_secs(24 * 3600),
        settlement_period: Duration::from_secs(7 * 24 * 3600),
        flush_interval: Duration::from_secs(24 * 3600),
        max_calls_per_period: 10_000_000,
        gas_warn_below: Wei::new(20_000_000_000_000_000),
    }
}

pub fn capped_at(cap: u64) -> Marketplace {
    Marketplace {
        max_calls_per_period: cap,
        ..marketplace()
    }
}

pub fn provider(n: u8) -> Address {
    Address::repeat_byte(0x20 + n)
}

/// An agreement record the LB wrote before it restarted.
pub fn seed_agreement(
    chain: &FakeChain,
    provider: Address,
    port: u16,
    life: u64,
) -> alloy_primitives::B256 {
    let record = Agreement {
        provider,
        offer: alloy_primitives::B256::repeat_byte(0x0f),
        wei_per_call: RATE,
        remote_port: port,
    };
    chain.write_as(LB, record.encode(), Expiry::Seconds(life))
}

pub type FakeAgent = Agent<FakeChain, FakeChain>;

pub async fn start(
    chain: &FakeChain,
    config: &Marketplace,
    pool: &Arc<Pool>,
) -> Result<FakeAgent, StartError> {
    Agent::start(chain.clone(), chain.clone(), config.clone(), pool.clone()).await
}

pub const CHAIN_ID: u64 = 1337;
pub const DAY: u64 = 24 * 3600;

/// An offer as the tooling posts it, against the agent's listing.
pub fn offer_for(agent: &FakeAgent, chain: &FakeChain) -> Offer {
    Offer {
        lb_listing: agent.listing_key(),
        specs: Specs {
            chain_id: CHAIN_ID,
            head: chain.head(),
            el: "arkiv-reth/v0.2.0".to_owned(),
            cl: "lighthouse/v8.2.1".to_owned(),
            hw: Hardware {
                cpus: 8,
                mem_gb: 32,
            },
        },
    }
}

pub fn post(
    chain: &FakeChain,
    provider: Address,
    offer: &Offer,
    life: u64,
) -> alloy_primitives::B256 {
    chain.write_as(provider, offer.encode(), Expiry::Seconds(life))
}

/// An open counter record the LB wrote before it restarted.
pub fn seed_counter(
    chain: &FakeChain,
    agreement: alloy_primitives::B256,
    provider: Address,
    count: u64,
    opened_block: u64,
) -> alloy_primitives::B256 {
    let record = CounterRecord {
        agreement,
        provider,
        state: CounterState::Open,
        count,
        wei_per_call: RATE,
        opened_block,
        closed_block: None,
    };
    chain.write_as(LB, record.encode(), Expiry::Seconds(180 * DAY))
}

pub async fn counter_records(chain: &FakeChain) -> Vec<Stored<CounterRecord>> {
    chain
        .query(&Query::kind(KIND_COUNTER).creator(LB))
        .await
        .expect("query")
        .entities
        .iter()
        .map(|entity| Stored::<CounterRecord>::decode(entity).expect("decodes"))
        .collect()
}

/// The chain's counter record, decoded.
pub async fn counter(chain: &FakeChain, key: alloy_primitives::B256) -> CounterRecord {
    Stored::<CounterRecord>::decode(&chain.entity(key).expect("stored").as_arkiv_entity())
        .expect("decodes")
        .record
}

/// What this provider's entry has counted for its period.
pub fn served_by(pool: &Pool, address: Address) -> u64 {
    pool.get(&format!("{address:#x}"))
        .expect("in the pool")
        .served
        .load(Ordering::Relaxed)
}

/// Requests answered by this provider, the way the Proxy counts them.
pub fn serve(pool: &Pool, address: Address, requests: u64) {
    let member = pool.get(&format!("{address:#x}")).expect("in the pool");
    for _ in 0..requests {
        member.record_served(Duration::ZERO);
    }
}

/// When the entity expires, as the chain has it.
pub fn expires_at(chain: &FakeChain, key: alloy_primitives::B256) -> u64 {
    chain.entity(key).expect("stored").expires_at
}

/// Flips the marketplace provider's eligibility, the Monitor's job.
pub fn set_health(pool: &Pool, address: Address, value: bool) {
    pool.snapshot()
        .iter()
        .find(|p| p.id == format!("{address:#x}"))
        .expect("in the pool")
        .set_health(value);
}

pub fn service_config() -> lb::config::Config {
    let mut config = lb::config::Config::default();
    config.stats.file = super::stats_file();
    config.listen.public = "127.0.0.1:0".parse().expect("addr");
    config.listen.admin = "127.0.0.1:0".parse().expect("addr");
    config.health.disable_probing = true;
    config.marketplace = Some(marketplace());
    config
}

pub async fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
