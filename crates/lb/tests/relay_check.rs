//! The relay check over fakes: a fake chain the page of keys is read
//! from, and a fake provider serving it.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use alloy_primitives::Address;
use lb::{
    chain::{records::Attributes, writer::Expiry},
    config::{self, TIMED_READ_TIMEOUT},
    pool::{Pool, Provider},
    relay_check::{InFlight, RelayChecker, timed_read},
    sample_keys::SampleKeys,
};
use tokio::sync::watch;

mod common;
use common::{
    fake_chain::FakeChain,
    fake_provider::{FakeProvider, rpc_provider_on},
};

const CHAIN_ID: u64 = 1337;

/// A chain with `entities` live entities, a provider serving it at its
/// head, the provider's pool entry, and a page of keys read from the
/// chain.
struct Setup {
    fake: Arc<FakeProvider>,
    provider: Arc<Provider>,
    keys: SampleKeys,
    in_flight: Arc<InFlight>,
    client: reqwest::Client,
}

async fn setup(entities: usize) -> Setup {
    let chain = FakeChain::new(Address::ZERO, CHAIN_ID);
    chain.advance(200);
    for _ in 0..entities {
        chain.write_as(Address::ZERO, Attributes::default(), Expiry::Seconds(3600));
    }
    let (addr, fake) = rpc_provider_on(&chain).await;
    fake.height.store(chain.head(), Ordering::Relaxed);
    let pool = Pool::new(&[config::Provider {
        id: "p0".into(),
        url: format!("http://{addr}"),
    }])
    .expect("the url parses");
    let keys = SampleKeys::new(Duration::from_secs(3600));
    keys.load_if_due(&chain, chain.head(), chain.head()).await;
    Setup {
        fake,
        provider: pool.get("p0").expect("in the pool"),
        keys,
        in_flight: Arc::new(InFlight::default()),
        client: reqwest::Client::new(),
    }
}

impl Setup {
    async fn read(&self) -> Option<Duration> {
        let claim = self
            .in_flight
            .claim(&self.keys, self.provider.clone())
            .expect("a key");
        timed_read(&self.client, claim).await
    }
}

#[tokio::test]
async fn an_answer_is_timed() {
    let setup = setup(1).await;
    setup.fake.delay_ms.store(100, Ordering::Relaxed);
    let took = setup.read().await.expect("an answer");
    assert!(took >= Duration::from_millis(100), "{took:?}");
    assert!(took < TIMED_READ_TIMEOUT, "{took:?}");
    assert_eq!(setup.fake.asked_keys.lock().expect("asked keys").len(), 1);
}

#[tokio::test]
async fn no_answer_within_the_timeout_counts_as_the_timeout() {
    let setup = setup(1).await;
    setup.fake.delay_ms.store(
        (TIMED_READ_TIMEOUT + Duration::from_millis(500)).as_millis() as u64,
        Ordering::Relaxed,
    );
    assert_eq!(setup.read().await, Some(TIMED_READ_TIMEOUT));
}

#[tokio::test]
async fn an_answer_too_large_is_timed_like_any_other() {
    let setup = setup(1).await;
    setup.fake.pad_answers.store(true, Ordering::Relaxed);
    let took = setup.read().await.expect("an answer");
    assert!(took < TIMED_READ_TIMEOUT, "{took:?}");
}

#[tokio::test]
async fn a_provider_that_does_not_answer_gives_no_time() {
    let setup = setup(1).await;
    setup.fake.down.store(true, Ordering::Relaxed);
    assert_eq!(setup.read().await, None);
}

#[tokio::test]
async fn a_timed_read_carries_no_key_and_leaves_the_entry_alone() {
    let setup = setup(1).await;
    setup.read().await.expect("an answer");
    assert_eq!(*setup.fake.authorization.lock().expect("header"), None);
    assert_eq!(setup.provider.served.load(Ordering::Relaxed), 0);
    assert_eq!(setup.provider.health_streak.load(Ordering::Relaxed), 0);
}

/// The SDK's client writes `jsonrpc`, `id`, `method`, `params`, in
/// that order and with no spaces, and counts its ids up.
#[tokio::test]
async fn a_timed_read_is_the_request_the_sdk_sends() {
    let setup = setup(1).await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let claim = setup
            .in_flight
            .claim(&setup.keys, setup.provider.clone())
            .expect("a key");
        let key = claim.key();
        timed_read(&setup.client, claim).await.expect("an answer");
        let body = setup.fake.last_body.lock().expect("last body").clone();
        let body = std::str::from_utf8(&body).expect("text").to_string();
        let (head, rest) = body
            .strip_prefix(r#"{"jsonrpc":"2.0","id":"#)
            .and_then(|rest| rest.split_once(','))
            .unwrap_or_else(|| panic!("{body}"));
        ids.push(head.parse::<u64>().expect("a number"));
        assert_eq!(
            rest,
            format!(r#""method":"arkiv_getEntity","params":["{key:#x}"]}}"#)
        );
    }
    // Other tests in this binary read too, so the ids need not be
    // neighbours.
    assert!(ids[0] < ids[1], "{ids:?}");
}

#[tokio::test]
async fn a_key_is_in_flight_until_its_read_ends() {
    let setup = setup(1).await;
    let claim = setup
        .in_flight
        .claim(&setup.keys, setup.provider.clone())
        .expect("a key");
    let key = claim.key();
    timed_read(&setup.client, claim).await.expect("an answer");
    assert!(!setup.in_flight.contains(&key));
}

#[tokio::test]
async fn a_cancelled_read_takes_its_key_out_of_flight() {
    let setup = setup(1).await;
    setup.fake.delay_ms.store(1000, Ordering::Relaxed);
    let claim = setup
        .in_flight
        .claim(&setup.keys, setup.provider.clone())
        .expect("a key");
    let key = claim.key();
    let cut =
        tokio::time::timeout(Duration::from_millis(100), timed_read(&setup.client, claim)).await;
    assert!(cut.is_err(), "the read was still waiting");
    assert!(!setup.in_flight.contains(&key));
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

/// How often the task looks for due reads.
const TICK: Duration = Duration::from_millis(200);
/// The interval the task's tests run at. With the tick, the waits of
/// 100 to 300 ms come out as 200 or 400 ms.
const INTERVAL: Duration = Duration::from_millis(200);
const WINDOW: usize = 3;
/// The gap between the reads of a burst.
const ADMISSION_INTERVAL: Duration = Duration::from_millis(50);

/// Two fake providers on one chain, both healthy in the pool, a page of
/// keys not read yet, and the relay check's task running over them.
struct Fleet {
    chain: FakeChain,
    fakes: Vec<Arc<FakeProvider>>,
    pool: Arc<Pool>,
    keys: Arc<SampleKeys>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

async fn fleet(interval: Duration, admission_interval: Duration) -> Fleet {
    let chain = FakeChain::new(Address::ZERO, CHAIN_ID);
    chain.advance(200);
    for _ in 0..4 {
        chain.write_as(Address::ZERO, Attributes::default(), Expiry::Seconds(3600));
    }
    let mut fakes = Vec::new();
    let mut entries = Vec::new();
    for i in 0..2 {
        let (addr, fake) = rpc_provider_on(&chain).await;
        fake.height.store(chain.head(), Ordering::Relaxed);
        fakes.push(fake);
        entries.push(config::Provider {
            id: format!("p{i}"),
            url: format!("http://{addr}"),
        });
    }
    let pool = Arc::new(Pool::new(&entries).expect("the urls parse"));
    for provider in pool.snapshot().iter() {
        provider.set_health(true);
    }
    let keys = Arc::new(SampleKeys::default());
    let checker = Arc::new(RelayChecker::new(
        pool.clone(),
        reqwest::Client::new(),
        keys.clone(),
        config::RelayCheck {
            interval,
            window: WINDOW,
            admission_interval,
            ..config::RelayCheck::default()
        },
    ));
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(checker.run(shutdown));
    Fleet {
        chain,
        fakes,
        pool,
        keys,
        stop,
        task,
    }
}

impl Fleet {
    /// Reads the page, as the integrity check's first round does.
    async fn read_page(&self) {
        let head = self.chain.head();
        self.keys.load_if_due(&self.chain, head, head).await;
    }

    fn reads(&self, provider: usize) -> usize {
        self.fakes[provider]
            .asked_keys
            .lock()
            .expect("asked keys")
            .len()
    }

    async fn shutdown(self) {
        self.stop.send(true).expect("the task listens");
        tokio::time::timeout(Duration::from_secs(2), self.task)
            .await
            .expect("the task returns at shutdown")
            .expect("no panic");
    }
}

#[tokio::test]
async fn no_timed_read_goes_out_before_the_page_is_read() {
    let fleet = fleet(INTERVAL, ADMISSION_INTERVAL).await;
    tokio::time::sleep(INTERVAL * 5).await;
    assert_eq!(fleet.reads(0) + fleet.reads(1), 0, "no key to ask for");
    fleet.read_page().await;
    tokio::time::sleep(INTERVAL * 5).await;
    assert!(fleet.reads(0) > 0 && fleet.reads(1) > 0);
    fleet.shutdown().await;
}

#[tokio::test]
async fn a_healthy_provider_is_read_about_once_an_interval() {
    let fleet = fleet(INTERVAL, ADMISSION_INTERVAL).await;
    fleet.pool.snapshot()[1].set_health(false);
    fleet.read_page().await;
    let watched = INTERVAL * 15;
    tokio::time::sleep(watched).await;
    // Bounds from the interval, not a count: a wait is 0.5 to 1.5
    // intervals, and the task notices a due read up to one tick late.
    // One read of slack at each end, for the first wait and the last.
    let shortest_wait = INTERVAL / 2;
    let longest_wait = INTERVAL * 3 / 2 + TICK;
    let fewest = (watched.as_millis() / longest_wait.as_millis()) as usize - 1;
    let most = (watched.as_millis() / shortest_wait.as_millis()) as usize + 1;
    // The burst at the start is on top of the schedule's reads.
    let reads = fleet.reads(0) - WINDOW;
    assert!(
        (fewest..=most).contains(&reads),
        "{reads} reads, expected {fewest} to {most}"
    );
    assert_eq!(fleet.reads(1), 0, "an unhealthy provider is not read");
    assert_eq!(fleet.pool.snapshot()[1].last_timed_read(), None);
    fleet.shutdown().await;
}

#[tokio::test]
async fn a_provider_unhealthy_when_due_is_read_once_it_is_healthy_again() {
    let interval = Duration::from_secs(2);
    let fleet = fleet(interval, ADMISSION_INTERVAL).await;
    fleet.pool.snapshot()[1].set_health(false);
    fleet.read_page().await;
    // Past the longest wait, so its read is due.
    tokio::time::sleep(interval * 3 / 2 + TICK * 2).await;
    assert_eq!(fleet.reads(1), 0, "an unhealthy provider is not read");
    fleet.pool.snapshot()[1].set_health(true);
    // Well within the shortest wait: it kept its place in the schedule
    // and did not start a new wait.
    tokio::time::timeout(interval / 2 - TICK, async {
        while fleet.reads(1) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the read that was due goes out");
    fleet.shutdown().await;
}

#[tokio::test]
async fn every_healthy_provider_gets_a_burst_once_the_page_is_read() {
    // An interval no schedule read fits into, so every read counted
    // here is the burst's.
    let fleet = fleet(Duration::from_secs(3600), ADMISSION_INTERVAL).await;
    fleet.pool.snapshot()[1].set_health(false);
    fleet.read_page().await;
    // Waits for the window to be full, which is after the burst's last
    // answer. The limit is far below the interval, so the schedule
    // cannot have filled it.
    let snapshot = fleet.pool.snapshot();
    tokio::time::timeout(Duration::from_secs(10), async {
        while snapshot[0].timed_read_floor_ms().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the burst fills the window");
    assert_eq!(fleet.reads(0), WINDOW, "one whole window");
    assert_eq!(fleet.reads(1), 0, "an unhealthy provider gets no burst");
    tokio::time::sleep(ADMISSION_INTERVAL * WINDOW as u32).await;
    assert_eq!(fleet.reads(0), WINDOW, "one burst, and then the schedule");
    fleet.shutdown().await;
}
