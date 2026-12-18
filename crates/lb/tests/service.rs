//! The service's wiring, checked from the outside: both listeners
//! bind and route independently, a zero-config boot answers
//! truthfully, shutdown completes, and a configured integrity round
//! reaches the pool.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use alloy_primitives::Address;
use lb::{
    chain::{
        records::{Agreement, Attributes, Record, Wei},
        writer::Expiry,
    },
    config::{Config, Integrity, Provider, RelayCheck},
    integrity::Verdict,
    jsonrpc::NO_HEALTHY_PROVIDER,
    pool::HealthSignal,
    sample_keys::SampleKeys,
};

mod common;
use common::{
    fake_chain::{FINALITY_LAG, FakeChain},
    fake_provider::{FakeProvider, rpc_provider_on},
};

const CHAIN_ID: u64 = 1337;

/// A config for a service started by a test: both listeners on a port
/// of the system's choosing, and a stats file of the test's own.
fn config() -> Config {
    let mut config = Config::default();
    config.listen.public = "127.0.0.1:0".parse().expect("addr");
    config.listen.admin = "127.0.0.1:0".parse().expect("addr");
    config.stats.file = common::stats_file();
    config
}

#[tokio::test]
async fn boots_serves_and_shuts_down() {
    let mut config = config();
    // No Monitor: even over an empty pool a probe round would complete
    // and flip `ready`, making its assertion below racy.
    config.health.disable_probing = true;
    let service = lb::service::start(config).await.expect("service boots");
    let public = format!("http://{}", service.public_addr);
    let admin = format!("http://{}", service.admin_addr);
    // Gives up instead of hanging the suite when a listener never answers.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client");

    // Admin liveness.
    let health = client
        .get(format!("{admin}/health"))
        .send()
        .await
        .expect("health answers");
    assert_eq!(health.status(), 200);
    let body: serde_json::Value = health.json().await.expect("json");
    assert_eq!(body["status"], "ok");
    assert_eq!(
        body["ready"], false,
        "probing is disabled, so ready must stay false"
    );

    let nodes: serde_json::Value = client
        .get(format!("{admin}/nodes"))
        .send()
        .await
        .expect("nodes answers")
        .json()
        .await
        .expect("json");
    assert_eq!(nodes, serde_json::json!([]), "an empty pool is visible");

    // An empty pool answers truthfully on the public listener.
    let response = client
        .post(&public)
        .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}))
        .send()
        .await
        .expect("public answers");
    assert_eq!(response.status(), 503); // Service Unavailable
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], NO_HEALTHY_PROVIDER);
    let message = body["error"]["message"].as_str().expect("message");
    assert!(message.starts_with("lb: "), "{message}");

    // The listeners do not leak into each other.
    let cross = client
        .get(format!("{public}/health"))
        .send()
        .await
        .expect("answers");
    assert_eq!(
        cross.status(),
        404, // Not Found
        "admin routes must not exist on the public listener"
    );
    let unknown = client
        .get(format!("{admin}/nope"))
        .send()
        .await
        .expect("answers");
    assert_eq!(unknown.status(), 404); // Not Found
    let rpc_on_admin = client
        .post(format!("{admin}/"))
        .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}))
        .send()
        .await
        .expect("answers");
    assert_eq!(
        rpc_on_admin.status(),
        404, // Not Found
        "the admin listener must not serve JSON-RPC"
    );

    tokio::time::timeout(Duration::from_secs(5), service.shutdown())
        .await
        .expect("shutdown completes");
}

#[tokio::test]
async fn shutdown_lets_an_in_flight_request_finish() {
    use axum::{Router, response::IntoResponse};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::sync::Notify;

    // A provider that answers only when the test releases it, so the
    // test controls the ordering: no timer decides anything.
    let arrived = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    let app = {
        let (arrived, release) = (arrived.clone(), release.clone());
        Router::new().fallback(move || {
            let (arrived, release) = (arrived.clone(), release.clone());
            async move {
                arrived.store(true, Ordering::Relaxed);
                release.notified().await;
                r#"{"jsonrpc":"2.0","id":1,"result":"ok"}"#.into_response()
            }
        })
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let provider_addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });

    let mut config = config();
    config.health.disable_probing = true;
    config.providers = vec![Provider {
        id: "held".into(),
        url: format!("http://{provider_addr}"),
    }];
    let service = lb::service::start(config).await.expect("service boots");
    service.pool.snapshot()[0].set_health(true);
    let public = format!("http://{}", service.public_addr);

    let request = tokio::spawn(async move {
        reqwest::Client::new()
            .post(public)
            .json(
                &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}),
            )
            .send()
            .await
            .expect("the in-flight request completes")
            .status()
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !arrived.load(Ordering::Relaxed) {
        assert!(
            std::time::Instant::now() < deadline,
            "the request never reached the provider"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // With the request held at the provider, a working drain cannot
    // finish; a broken one finishes at once.
    let shutdown = tokio::spawn(service.shutdown());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !shutdown.is_finished(),
        "shutdown must wait for the request in flight, not cut it"
    );

    release.notify_one();
    shutdown.await.expect("shutdown task");
    assert_eq!(request.await.expect("request task"), 200);
}

#[tokio::test]
async fn nodes_is_a_current_view_of_the_pool() {
    let mut config = config();
    config.health.disable_probing = true;
    config.providers = vec![Provider {
        id: "node-1".into(),
        url: "http://127.0.0.1:18545".into(),
    }];
    let service = lb::service::start(config).await.expect("service boots");
    let admin = format!("http://{}", service.admin_addr);
    let client = reqwest::Client::new();

    let initial: serde_json::Value = client
        .get(format!("{admin}/nodes"))
        .send()
        .await
        .expect("nodes answers")
        .json()
        .await
        .expect("json");
    assert_eq!(
        initial,
        serde_json::json!([{
            "id": "node-1",
            "source": "static",
            "url": "http://127.0.0.1:18545/",
            "agreement_id": null,
            "eligible": false,
            "ineligibility_reason": "probe",
            "chain_verified": false,
            "health_streak": 0,
            "last_height": null,
            "served_period": 0,
            "served_total": 0,
            "transport_failures": 0,
            "times": {
                "probes": {"floor_ms": null, "count": 0, "last_ms": null},
                "timed_reads": {"floor_ms": null, "count": 0, "last_secs_ago": null},
                "answers": {"floor_ms": null, "count": 0}
            },
            "integrity_verdict": null,
            "integrity_height": null
        }])
    );

    // Change the entry after the first request. The next response must
    // load the atomics again, not serve a cached snapshot.
    let provider = service.pool.snapshot()[0].clone();
    provider.record_health(false, 3, HealthSignal::Traffic);
    let delay = Duration::from_millis(150);
    provider.record_timed_read(Duration::from_millis(31), 2, delay);
    provider.record_timed_read(Duration::from_millis(18), 2, delay);
    let before_flip: serde_json::Value = client
        .get(format!("{admin}/nodes"))
        .send()
        .await
        .expect("nodes answers")
        .json()
        .await
        .expect("json");
    assert_eq!(before_flip[0]["eligible"], false);
    assert_eq!(before_flip[0]["health_streak"], -1);
    assert_eq!(
        before_flip[0]["ineligibility_reason"], "traffic",
        "the latest signal is visible even when eligibility did not flip"
    );

    provider.record_answered_probe(Duration::from_millis(7));
    provider.record_height(0);
    for _ in 0..3 {
        provider.record_health(true, 3, HealthSignal::Probe);
    }
    provider.record_served(Duration::from_millis(44));
    provider.record_served(Duration::from_millis(9));
    provider.record_transport_failure();
    provider.record_integrity(Verdict::Divergence, 1_204_000);

    let current: serde_json::Value = client
        .get(format!("{admin}/nodes"))
        .send()
        .await
        .expect("nodes answers")
        .json()
        .await
        .expect("json");
    let node = &current[0];
    assert_eq!(node["id"], "node-1");
    assert_eq!(node["source"], "static");
    assert_eq!(node["url"], "http://127.0.0.1:18545/");
    assert_eq!(node["agreement_id"], serde_json::Value::Null);
    assert_eq!(
        node["eligible"], false,
        "healthy, but found serving wrong data"
    );
    assert_eq!(node["ineligibility_reason"], "integrity");
    assert_eq!(node["integrity_verdict"], "divergence");
    assert_eq!(node["integrity_height"], 1_204_000);
    assert_eq!(node["chain_verified"], false);
    assert_eq!(node["health_streak"], 3);
    assert_eq!(node["last_height"], 0, "genesis height is not 'unknown'");
    assert_eq!(node["served_period"], 2);
    assert_eq!(node["served_total"], 2);
    assert_eq!(node["transport_failures"], 1);
    let times = &node["times"];
    assert_eq!(
        times["probes"],
        serde_json::json!({"floor_ms": 7, "count": 1, "last_ms": 7})
    );
    assert_eq!(times["timed_reads"]["floor_ms"], 18);
    assert_eq!(times["timed_reads"]["count"], 2);
    assert!(times["timed_reads"]["last_secs_ago"].is_u64());
    assert_eq!(
        times["answers"],
        serde_json::json!({"floor_ms": 9, "count": 2})
    );

    service.shutdown().await;
}

#[tokio::test]
async fn a_bad_reference_url_refuses_to_start() {
    let mut config = config();
    config.reference = Some("not a url".into());

    let error = lb::service::start(config)
        .await
        .expect_err("must refuse a reference that cannot be probed");
    assert!(error.to_string().contains("not a url"), "{error}");
}

#[tokio::test]
async fn an_integrity_section_without_a_reference_refuses_to_start() {
    let mut config = config();
    config.integrity = Some(lb::config::Integrity::default());

    let error = lb::service::start(config)
        .await
        .expect_err("the rounds need a reference to compare against");
    assert!(error.to_string().contains("ARKIV_RPC_URL"), "{error}");
}

/// A chain with one entity, a fake reference at its head, an honest
/// provider and one lying about the entity, and a config that probes
/// fast with the reference set; the tests add the integrity section.
struct IntegrityFleet {
    chain: FakeChain,
    reference: Arc<FakeProvider>,
    honest: Arc<FakeProvider>,
    liar: Arc<FakeProvider>,
    config: Config,
}

async fn integrity_fleet() -> IntegrityFleet {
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
    let (reference_addr, reference) = rpc_provider_on(&chain).await;
    let (honest_addr, honest) = rpc_provider_on(&chain).await;
    let (liar_addr, liar) = rpc_provider_on(&chain).await;
    for rpc in [&reference, &honest, &liar] {
        rpc.height.store(chain.head(), Ordering::Relaxed);
    }
    liar.lie_entity.store(true, Ordering::Relaxed);

    let mut config = config();
    config.reference = Some(format!("http://{reference_addr}"));
    config.health.probe_interval = Duration::from_millis(20);
    config.health.flip_after = 2;
    config.health.chain_id = Some(CHAIN_ID);
    config.providers = vec![
        Provider {
            id: "honest".into(),
            url: format!("http://{honest_addr}"),
        },
        Provider {
            id: "liar".into(),
            url: format!("http://{liar_addr}"),
        },
    ];
    IntegrityFleet {
        chain,
        reference,
        honest,
        liar,
        config,
    }
}

const INTEGRITY: Integrity = Integrity {
    interval: Duration::from_millis(500),
    confirm_after: Duration::from_millis(50),
};

async fn nodes(admin: &str) -> serde_json::Value {
    reqwest::Client::new()
        .get(format!("{admin}/nodes"))
        .send()
        .await
        .expect("nodes answers")
        .json()
        .await
        .expect("json")
}

/// The floor of the timed reads in one provider's `/nodes` entry.
fn timed_read_floor(node: &serde_json::Value) -> &serde_json::Value {
    &node["times"]["timed_reads"]["floor_ms"]
}

/// Whether the provider's window, of two in these tests, is full.
fn window_is_full(node: &serde_json::Value) -> bool {
    node["times"]["timed_reads"]["count"] == 2
}

/// `/nodes` once `accept` is true of it, within ten seconds.
async fn nodes_until(
    admin: &str,
    accept: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let nodes = nodes(admin).await;
        if accept(&nodes) {
            return nodes;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the nodes view never showed what was waited for: {nodes}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The whole path over the wire: fake reference, fake providers, the
/// configured checker in the service, the verdict on `/nodes`.
#[tokio::test]
async fn a_configured_integrity_round_takes_a_liar_out_of_rotation() {
    let mut fleet = integrity_fleet().await;
    fleet.config.integrity = Some(INTEGRITY);
    let service = lb::service::start(fleet.config)
        .await
        .expect("service boots");
    let admin = format!("http://{}", service.admin_addr);

    // The first round runs once the probes have admitted the providers;
    // the liar's mismatch is confirmed inside it.
    let nodes = nodes_until(&admin, |nodes| {
        nodes[1]["integrity_verdict"] == "divergence"
    })
    .await;
    assert_eq!(nodes[0]["id"], "honest");
    assert_eq!(nodes[0]["integrity_verdict"], "match");
    assert_eq!(nodes[0]["eligible"], true);
    assert_eq!(nodes[1]["id"], "liar");
    assert_eq!(nodes[1]["eligible"], false);
    assert_eq!(nodes[1]["ineligibility_reason"], "integrity");
    assert_eq!(
        nodes[1]["integrity_height"],
        fleet.chain.head() - FINALITY_LAG,
        "a verdict is stamped with the round's finalized height"
    );

    service.shutdown().await;
}

/// The configured relay check in the service: its task runs, on the
/// page of keys the integrity check reads, and the window reaches
/// `/nodes`.
#[tokio::test]
async fn a_configured_relay_check_times_the_providers() {
    let mut fleet = integrity_fleet().await;
    // The liar would fail the entity check, and this test is not about
    // that.
    fleet.liar.lie_entity.store(false, Ordering::Relaxed);
    // More keys than providers, so no timed read waits for a key.
    for _ in 0..3 {
        fleet
            .chain
            .write_as(Address::ZERO, Attributes::default(), Expiry::Seconds(3600));
    }
    fleet.config.integrity = Some(INTEGRITY);
    fleet.config.relay_check = Some(RelayCheck {
        interval: Duration::from_millis(100),
        window: 2,
        admission_interval: Duration::from_millis(20),
        ..RelayCheck::default()
    });
    let service = lb::service::start(fleet.config)
        .await
        .expect("service boots");
    let admin = format!("http://{}", service.admin_addr);

    let nodes = nodes_until(&admin, |nodes| {
        window_is_full(&nodes[0]) && window_is_full(&nodes[1])
    })
    .await;
    assert!(nodes[0]["times"]["timed_reads"]["last_secs_ago"].is_u64());
    assert_eq!(
        nodes[0]["served_total"], 0,
        "a timed read is not a served request"
    );

    service.shutdown().await;
}

/// Posts `body` to the public listener and says how long the answer
/// took.
async fn timed_post(public: &str, body: &serde_json::Value) -> Duration {
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(public)
        .json(body)
        .send()
        .await
        .expect("the public listener answers");
    assert_eq!(response.status(), 200);
    response.bytes().await.expect("a body");
    started.elapsed()
}

#[tokio::test]
async fn a_request_naming_a_timed_read_in_flight_is_held_for_the_delay() {
    // Long enough to tell a held request from one that is not.
    const DELAY: Duration = Duration::from_millis(300);
    let mut fleet = integrity_fleet().await;
    fleet.liar.lie_entity.store(false, Ordering::Relaxed);
    // More keys than providers, so no timed read waits for a key.
    for _ in 0..3 {
        fleet
            .chain
            .write_as(Address::ZERO, Attributes::default(), Expiry::Seconds(3600));
    }
    fleet.config.integrity = Some(INTEGRITY);
    fleet.config.relay_check = Some(RelayCheck {
        delay: DELAY,
        // No timed read of the service's own after the start burst.
        interval: Duration::from_secs(3600),
        window: 2,
        admission_interval: Duration::from_millis(20),
    });
    let service = lb::service::start(fleet.config)
        .await
        .expect("service boots");
    let admin = format!("http://{}", service.admin_addr);
    let public = format!("http://{}", service.public_addr);
    // The start burst is over, so nothing is in flight.
    nodes_until(&admin, |nodes| {
        window_is_full(&nodes[0]) && window_is_full(&nodes[1])
    })
    .await;

    // A timed read in flight at the honest provider, held by the test.
    let keys = SampleKeys::default();
    let head = fleet.chain.head();
    keys.load_if_due(&fleet.chain, head, head).await;
    let honest = service.pool.snapshot()[0].clone();
    let claim = service
        .in_flight
        .claim(&keys, honest.clone())
        .expect("a key");
    let read = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "arkiv_getEntity",
        "params": [format!("{:#x}", claim.key())],
    });

    // Anyone can send that key. The request is held, and served.
    let held = timed_post(&public, &read).await;
    assert!(held >= DELAY, "{held:?}");
    // The hold is the LB's, before the request is sent on: it is not
    // in the time of the provider that answered.
    let answers: Vec<_> = service
        .pool
        .snapshot()
        .iter()
        .filter_map(|provider| provider.answer_times())
        .collect();
    assert_eq!(answers.len(), 1, "one provider answered it");
    assert!(answers[0].floor_ms < DELAY.as_millis() as u32);
    // The provider whose read it was is not judged by it.
    assert!(!honest.has_relay_verdict());
    assert!(honest.timed_read_floor_ms().expect("a timed read") < DELAY.as_millis() as u32);

    service.shutdown().await;
}

#[tokio::test]
async fn a_provider_that_passes_its_reads_on_to_the_lb_gets_a_relay_verdict() {
    let mut fleet = integrity_fleet().await;
    fleet.liar.lie_entity.store(false, Ordering::Relaxed);
    // More keys than providers, so no timed read waits for a key.
    for _ in 0..3 {
        fleet
            .chain
            .write_as(Address::ZERO, Attributes::default(), Expiry::Seconds(3600));
    }
    fleet.config.integrity = Some(INTEGRITY);
    fleet.config.relay_check = Some(RelayCheck {
        interval: Duration::from_millis(100),
        window: 2,
        admission_interval: Duration::from_millis(20),
        ..RelayCheck::default()
    });
    let delay = RelayCheck::default().delay;
    let service = lb::service::start(fleet.config)
        .await
        .expect("service boots");
    let admin = format!("http://{}", service.admin_addr);
    // The second provider runs no node for entity reads: it sends
    // them to the LB's own public listener.
    let relay = fleet.liar;
    *relay.forward_entity_reads_to.lock().expect("forward") =
        Some(format!("http://{}", service.public_addr));

    // Each of its timed reads comes back to the LB, is held for the
    // delay there, and so is as slow as the delay.
    let nodes = nodes_until(&admin, |nodes| nodes[1]["ineligibility_reason"] == "relay").await;
    assert!(timed_read_floor(&nodes[1]).as_u64().expect("a floor") >= delay.as_millis() as u64);
    assert_eq!(nodes[0]["eligible"], true, "the node is not judged by it");
    assert!(timed_read_floor(&nodes[0]).as_u64().expect("a floor") < delay.as_millis() as u64);

    service.shutdown().await;
}

#[tokio::test]
async fn without_an_integrity_section_nobody_is_checked() {
    let fleet = integrity_fleet().await;
    assert!(fleet.config.integrity.is_none());
    let service = lb::service::start(fleet.config)
        .await
        .expect("service boots");
    let admin = format!("http://{}", service.admin_addr);

    // Admitted by the probes, the point at which a configured checker
    // would run its first round; a little longer, so a round that did
    // run would have left its reads on the reference.
    nodes_until(&admin, |nodes| {
        nodes[0]["eligible"] == true && nodes[1]["eligible"] == true
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let nodes = nodes(&admin).await;
    assert_eq!(nodes[1]["id"], "liar");
    assert_eq!(nodes[1]["eligible"], true, "a liar nobody checks serves");
    assert_eq!(nodes[1]["integrity_verdict"], serde_json::Value::Null);
    assert_eq!(fleet.reference.blocks.load(Ordering::Relaxed), 0);
    assert!(fleet.reference.asked_keys.lock().expect("keys").is_empty());
    assert_eq!(fleet.liar.blocks.load(Ordering::Relaxed), 0);

    service.shutdown().await;
}

/// The probes keep their short timeout while the round's reads, which
/// are heavier, run under the client's: a fleet that answers integrity
/// reads slower than a probe may wait is still judged.
#[tokio::test]
async fn integrity_reads_run_under_the_client_timeout_not_the_probes() {
    let mut fleet = integrity_fleet().await;
    // Long enough that the round, slowed by the delays, ends before the
    // next is due, or shutdown would wait for a second round.
    fleet.config.integrity = Some(Integrity {
        interval: Duration::from_secs(5),
        ..INTEGRITY
    });
    fleet.config.health.probe_timeout = Duration::from_millis(100);
    fleet.config.proxy.attempt_timeout = Duration::from_secs(2);
    for rpc in [&fleet.reference, &fleet.honest, &fleet.liar] {
        rpc.delay_ms.store(300, Ordering::Relaxed);
    }
    let service = lb::service::start(fleet.config)
        .await
        .expect("service boots");
    let admin = format!("http://{}", service.admin_addr);

    // A read cut off by the probe's timeout would be unknown, never a
    // match.
    let nodes = nodes_until(&admin, |nodes| nodes[0]["integrity_verdict"] == "match").await;
    assert_eq!(nodes[0]["id"], "honest");
    assert_eq!(nodes[0]["eligible"], true, "probes stayed quick");

    service.shutdown().await;
}

#[tokio::test]
async fn the_hourly_tick_closes_a_bucket_with_what_was_served() {
    let (provider_addr, _provider) = common::fake_provider::rpc_provider(CHAIN_ID).await;
    let mut config = config();
    config.health.disable_probing = true;
    config.providers = vec![Provider {
        id: "p0".into(),
        url: format!("http://{provider_addr}"),
    }];
    // An hour of one second, so a bucket closes within the test.
    config.stats.period = Some(Duration::from_secs(1));
    let file = config.stats.file.clone();
    let service = lb::service::start(config).await.expect("service boots");
    service.pool.snapshot()[0].set_health(true);
    let public = format!("http://{}", service.public_addr);

    let client = reqwest::Client::new();
    for id in 1..=3 {
        let status = client
            .post(&public)
            .json(&serde_json::json!({"jsonrpc":"2.0","id":id,"method":"eth_blockNumber","params":[]}))
            .send()
            .await
            .expect("answered")
            .status();
        assert_eq!(status, 200);
    }

    // The three land in the bucket of the second they were served in,
    // or across two; what is closed within a few ticks adds up to
    // three, and the first bucket is the partial one a start leaves.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let served = loop {
        let served: Vec<lb::stats::Bucket> = {
            let stats = service.stats.lock().expect("stats");
            stats
                .providers
                .get("p0")
                .map(|rings| rings.served.since(0).copied().collect())
                .unwrap_or_default()
        };
        if served.iter().map(|bucket| bucket.count).sum::<u64>() == 3 {
            break served;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no bucket closed with the three requests: {served:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(served[0].partial, "the first bucket is cut by the start");
    assert!(served.iter().skip(1).all(|bucket| !bucket.partial));
    assert!(
        served
            .windows(2)
            .all(|pair| pair[1].start == pair[0].start + 1),
        "one bucket per period, in order: {served:?}"
    );
    let lb = service.stats.lock().expect("stats").lb.clone();
    assert!(
        lb.no_healthy_provider
            .since(0)
            .all(|bucket| bucket.count == 0),
        "the LB answered nothing itself"
    );

    service.shutdown().await;
    assert!(file.exists(), "a stop saves the rings");
}

#[tokio::test]
async fn a_start_reads_the_rings_back_from_the_file() {
    let mut config = config();
    config.health.disable_probing = true;
    let mut saved = lb::stats::Stats::default();
    let ring = &mut saved.providers.entry("p0".into()).or_default().served;
    ring.tick(3_600, 10);
    ring.tick(7_200, 25);
    saved.save(&config.stats.file).expect("saved");

    let service = lb::service::start(config).await.expect("service boots");

    let stats = service.stats.lock().expect("stats").clone();
    let counts: Vec<u64> = stats.providers["p0"]
        .served
        .since(0)
        .map(|b| b.count)
        .collect();
    assert_eq!(counts, vec![10, 15], "the history is there before any tick");
}

#[tokio::test]
async fn a_stop_keeps_what_the_hour_in_progress_served() {
    let (provider_addr, _provider) = common::fake_provider::rpc_provider(CHAIN_ID).await;
    let mut config = config();
    config.health.disable_probing = true;
    config.providers = vec![Provider {
        id: "p0".into(),
        url: format!("http://{provider_addr}"),
    }];
    config.stats.period = Some(Duration::from_secs(1));
    let request =
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]});
    let client = reqwest::Client::new();

    // Two served, then a stop, most likely before any tick.
    let service = lb::service::start(config.clone())
        .await
        .expect("service boots");
    service.pool.snapshot()[0].set_health(true);
    let public = format!("http://{}", service.public_addr);
    for _ in 0..2 {
        client
            .post(&public)
            .json(&request)
            .send()
            .await
            .expect("answered");
    }
    service.shutdown().await;

    // One more from the next process; a tick later, all three are in
    // the buckets, and no hour appears twice.
    let service = lb::service::start(config)
        .await
        .expect("service boots again");
    service.pool.snapshot()[0].set_health(true);
    let public = format!("http://{}", service.public_addr);
    client
        .post(&public)
        .json(&request)
        .send()
        .await
        .expect("answered");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let served = loop {
        let served: Vec<lb::stats::Bucket> = service.stats.lock().expect("stats").providers["p0"]
            .served
            .since(0)
            .copied()
            .collect();
        if served.iter().map(|bucket| bucket.count).sum::<u64>() == 3 {
            break served;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the stop's two and the restart's one never added up: {served:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        served.windows(2).all(|pair| pair[1].start > pair[0].start),
        "one bucket per hour: {served:?}"
    );
    service.shutdown().await;
}

#[tokio::test]
async fn the_stats_route_serves_the_hourly_buckets() {
    let (provider_addr, _provider) = common::fake_provider::rpc_provider(CHAIN_ID).await;
    let mut config = config();
    config.health.disable_probing = true;
    config.providers = vec![Provider {
        id: "p0".into(),
        url: format!("http://{provider_addr}"),
    }];
    config.stats.period = Some(Duration::from_secs(1));
    let service = lb::service::start(config).await.expect("service boots");
    service.pool.snapshot()[0].set_health(true);
    let public = format!("http://{}", service.public_addr);
    let admin = format!("http://{}", service.admin_addr);
    let client = reqwest::Client::new();

    let request =
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]});
    for _ in 0..2 {
        client
            .post(&public)
            .json(&request)
            .send()
            .await
            .expect("answered");
    }
    // One answered by the LB itself: nobody eligible.
    service.pool.snapshot()[0].set_health(false);
    client
        .post(&public)
        .json(&request)
        .send()
        .await
        .expect("refused");
    service.pool.snapshot()[0].set_health(true);

    // Wait for a closed bucket to carry the two, then read the report.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let report: serde_json::Value = loop {
        let report: serde_json::Value = client
            .get(format!("{admin}/stats"))
            .send()
            .await
            .expect("stats answers")
            .json()
            .await
            .expect("json");
        // The provider appears at its first completed hour; two
        // buckets with both served means the start's cut hour closed
        // and a whole one after it.
        let buckets = report["providers"][0]["buckets"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let served: u64 = buckets
            .iter()
            .map(|bucket| bucket["served"].as_u64().expect("served"))
            .sum();
        if buckets.len() >= 2 && served == 2 {
            break report;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no tick with both served: {report}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    assert_eq!(
        report["lb"],
        serde_json::Value::Null,
        "no marketplace, no address"
    );
    assert_eq!(report["bucket"], "1h");
    assert_eq!(report["since"], "1970-01-01T00:00:00Z");
    let generated = report["generated_at"].as_str().expect("generated_at");
    assert!(
        generated.ends_with('Z') && generated.len() == 20,
        "{generated}"
    );
    let provider = &report["providers"][0];
    assert_eq!(provider["id"], "p0");
    assert_eq!(provider["agreement_id"], serde_json::Value::Null);
    let buckets = provider["buckets"].as_array().expect("buckets");
    assert_eq!(
        buckets[0]["partial"], true,
        "the first hour is cut by the start"
    );
    assert!(
        buckets[1..]
            .iter()
            .all(|bucket| bucket["partial"].is_null()),
        "whole hours after it: {buckets:?}"
    );
    assert!(
        buckets.iter().all(
            |bucket| bucket["hour"].as_str().expect("hour").ends_with(":00Z")
                || bucket["hour"].as_str().expect("hour").len() == 20
        ),
        "hours as ISO: {buckets:?}"
    );
    let refused: u64 = report["lb_outcomes"]
        .as_array()
        .expect("lb_outcomes")
        .iter()
        .map(|row| row["no_healthy_provider"].as_u64().expect("count"))
        .sum();
    assert_eq!(refused, 1, "{}", report["lb_outcomes"]);

    // since cuts; a bad since is refused.
    let later: serde_json::Value = client
        .get(format!("{admin}/stats?since=2100-01-01T00:00:00Z"))
        .send()
        .await
        .expect("answers")
        .json()
        .await
        .expect("json");
    assert!(
        later["providers"][0]["buckets"]
            .as_array()
            .expect("buckets")
            .is_empty()
    );
    let status = client
        .get(format!("{admin}/stats?since=yesterday"))
        .send()
        .await
        .expect("answers")
        .status();
    assert_eq!(status, 400);
    service.shutdown().await;
}
