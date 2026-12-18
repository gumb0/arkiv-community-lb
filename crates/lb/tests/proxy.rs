//! The forwarding path against fake providers on real sockets: the
//! credential boundary, failover, the retry budget, both timeouts, and
//! both size caps.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Router, body::Bytes, http::HeaderMap, response::IntoResponse};
use lb::{
    config::{Config, Provider},
    jsonrpc::{
        METHOD_DENIED, NO_HEALTHY_PROVIDER, REQUEST_TIMED_OUT, REQUEST_TOO_LARGE,
        RESPONSE_TOO_LARGE,
    },
};
use serde_json::{Value, json};

mod common;

/// One recorded request: the headers and body a provider saw.
type Seen = (HeaderMap, Bytes);

struct Fake {
    seen: Mutex<Vec<Seen>>,
    status: axum::http::StatusCode,
    response: Vec<u8>,
    delay: Duration,
    /// When set, only a request whose body contains this is delayed;
    /// the rest are answered at once, as a busy node still answers
    /// cheap reads beside a slow scan. Unset, every request is delayed.
    delay_only: Option<String>,
}

impl Fake {
    /// How many requests reached this provider.
    fn requests(&self) -> usize {
        self.seen.lock().expect("seen").len()
    }
}

/// A fake provider on a real socket; answers every request the same way.
async fn fake_provider(response: &[u8], delay: Duration) -> (SocketAddr, Arc<Fake>) {
    broken_provider(axum::http::StatusCode::OK, response, delay).await
}

/// Like `fake_provider`, but answering with the given HTTP status.
async fn broken_provider(
    status: axum::http::StatusCode,
    response: &[u8],
    delay: Duration,
) -> (SocketAddr, Arc<Fake>) {
    provider_with(status, response, delay, None).await
}

/// A provider that is slow for one kind of request only: those whose
/// body contains `delay_only`.
async fn slow_provider(
    response: &[u8],
    delay_only: &str,
    delay: Duration,
) -> (SocketAddr, Arc<Fake>) {
    provider_with(
        axum::http::StatusCode::OK,
        response,
        delay,
        Some(delay_only.to_string()),
    )
    .await
}

async fn provider_with(
    status: axum::http::StatusCode,
    response: &[u8],
    delay: Duration,
    delay_only: Option<String>,
) -> (SocketAddr, Arc<Fake>) {
    let fake = Arc::new(Fake {
        seen: Mutex::new(Vec::new()),
        status,
        response: response.to_vec(),
        delay,
        delay_only,
    });
    let state = fake.clone();
    let app = Router::new().fallback(move |headers: HeaderMap, body: Bytes| {
        let state = state.clone();
        async move {
            let slow = match &state.delay_only {
                None => true,
                Some(needle) => String::from_utf8_lossy(&body).contains(needle),
            };
            state.seen.lock().expect("seen").push((headers, body));
            if slow {
                tokio::time::sleep(state.delay).await;
            }
            (state.status, state.response.clone()).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    (addr, fake)
}

/// An address where every connection is accepted and closed at once. The
/// listener stays bound for the test's lifetime: a freed port can be handed
/// to a fake provider started by a parallel test, and then "dead" answers.
async fn dead_addr() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    addr
}

/// A provider speaking raw HTTP: answers `head`, then `body` chunks with a
/// pause between them, then holds the connection open forever. Used for
/// the cases a well-behaved server cannot produce. Also returns its
/// connection count: one per attempt the LB made.
async fn raw_provider(
    head: &'static [u8],
    chunks: Vec<Vec<u8>>,
    gap: Duration,
) -> (SocketAddr, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::Relaxed);
            let chunks = chunks.clone();
            tokio::spawn(async move {
                let mut scratch = vec![0u8; 8192];
                let _ = stream.read(&mut scratch).await;
                if stream.write_all(head).await.is_err() {
                    return;
                }
                for chunk in chunks {
                    tokio::time::sleep(gap).await;
                    if stream.write_all(&chunk).await.is_err() {
                        return;
                    }
                }
                // Never close: an unfinished body, not an EOF.
                std::future::pending::<()>().await
            });
        }
    });
    (addr, hits)
}

/// Boots the LB with default config over the given provider addresses,
/// everyone eligible.
async fn start_lb(addrs: &[SocketAddr]) -> (lb::service::Service, String) {
    start_lb_with(addrs, |_| {}).await
}

/// Like `start_lb`, with a hook to adjust the config first.
async fn start_lb_with(
    addrs: &[SocketAddr],
    tune: impl FnOnce(&mut Config),
) -> (lb::service::Service, String) {
    let mut config = Config::default();
    config.stats.file = common::stats_file();
    config.listen.public = "127.0.0.1:0".parse().expect("addr");
    config.listen.admin = "127.0.0.1:0".parse().expect("addr");
    // No Monitor: these tests set eligibility by hand, and a probe
    // sweep would pollute every fake's request log.
    config.health.disable_probing = true;
    config.providers = addrs
        .iter()
        .enumerate()
        .map(|(i, addr)| Provider {
            id: format!("p{i}"),
            url: format!("http://{addr}"),
        })
        .collect();
    tune(&mut config);
    let service = lb::service::start(config).await.expect("service boots");
    for provider in service.pool.snapshot().iter() {
        provider.set_health(true);
    }
    let public = format!("http://{}", service.public_addr);
    (service, public)
}

/// Every request in this suite goes through a client that gives up:
/// a regression that never answers fails the test instead of hanging it.
const GIVE_UP_AFTER: Duration = Duration::from_secs(10);

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(GIVE_UP_AFTER)
        .build()
        .expect("client")
}

async fn post(url: &str, body: Value) -> (u16, Value) {
    let response = client()
        .post(url)
        .header("authorization", "Bearer client-secret")
        .header("x-forwarded-for", "203.0.113.9")
        .json(&body)
        .send()
        .await
        .expect("lb answers");
    let status = response.status().as_u16();
    (status, response.json().await.expect("json body"))
}

fn request(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "eth_blockNumber", "params": []})
}

#[tokio::test]
async fn relays_byte_identical_and_strips_client_headers() {
    let answer = br#"{"jsonrpc":"2.0","id":7,"result":"0x2a"}"#;
    let (addr, fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    let (status, body) = post(&public, request(7)).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "0x2a");

    let seen = fake.seen.lock().expect("seen");
    let (headers, request_body) = &seen[0];
    assert_eq!(
        serde_json::from_slice::<Value>(request_body).expect("json"),
        request(7),
        "request body crosses untouched"
    );
    assert!(
        headers.get("authorization").is_none(),
        "client credentials must not cross"
    );
    assert!(
        headers.get("x-forwarded-for").is_none(),
        "client identity must not cross"
    );
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
}

#[tokio::test]
async fn provider_error_is_an_answer_not_retried() {
    let error = br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#;
    let (err_addr, err_fake) = fake_provider(error, Duration::ZERO).await;
    let (ok_addr, ok_fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (_service, public) = start_lb(&[err_addr, ok_addr]).await;

    let (status, body) = post(&public, request(1)).await;
    assert_eq!(status, 200);
    assert_eq!(body["error"]["code"], -32601);
    assert_eq!(err_fake.requests(), 1);
    assert_eq!(
        ok_fake.requests(),
        0,
        "an answer is never retried elsewhere"
    );
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    use axum::http::{StatusCode, header};

    // A provider answers with a 308 to another address, where the LB's
    // own sidecar could be listening; the request must not go there.
    let (target, target_fake) = fake_provider(b"{}", Duration::ZERO).await;
    let redirecting = Router::new().fallback(move || async move {
        (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, format!("http://{target}/"))],
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let redirector = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, redirecting).await.expect("serve") });
    let answer = br#"{"jsonrpc":"2.0","id":9,"result":"ok"}"#;
    let (live, _live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[redirector, live]).await;

    let (status, body) = post(&public, request(9)).await;
    assert_eq!(status, 200, "a redirect fails over like any non-2xx");
    assert_eq!(body["result"], "ok");
    assert_eq!(target_fake.requests(), 0, "the redirect was not followed");
}

#[tokio::test]
async fn http_error_status_fails_over() {
    use axum::http::StatusCode;

    // A dead tunnel answers in the node's place: 502 with an HTML page.
    let (broken, broken_fake) = broken_provider(
        StatusCode::BAD_GATEWAY,
        b"<html>tunnel down</html>",
        Duration::ZERO,
    )
    .await;
    let answer = br#"{"jsonrpc":"2.0","id":8,"result":"ok"}"#;
    let (live, _live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[broken, live]).await;

    let (status, body) = post(&public, request(8)).await;
    assert_eq!(status, 200, "the client never sees the broken provider");
    assert_eq!(body["result"], "ok");
    assert_eq!(broken_fake.requests(), 1);
}

#[tokio::test]
async fn a_400_with_a_json_rpc_body_is_the_nodes_answer() {
    use axum::http::StatusCode;

    // The node refusing the request itself, as every node would:
    // passed to the client with its status, no failover, no tick.
    let refusal = br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#;
    let (refusing, refusing_fake) =
        broken_provider(StatusCode::BAD_REQUEST, refusal, Duration::ZERO).await;
    let answer = br#"{"jsonrpc":"2.0","id":4,"result":"ok"}"#;
    let (live, live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, public) = start_lb(&[refusing, live]).await;

    let (status, body) = post(&public, request(4)).await;
    assert_eq!(status, 400, "the node's status");
    assert_eq!(body["error"]["code"], -32700, "the node's body");
    assert_eq!(refusing_fake.requests(), 1);
    assert_eq!(live_fake.requests(), 0, "not retried elsewhere");
    let entry = &service.pool.snapshot()[0];
    assert_eq!(entry.health_streak.load(Ordering::Relaxed), 0);
    assert_eq!(entry.transport_failures.load(Ordering::Relaxed), 0);
    assert_eq!(entry.served_total.load(Ordering::Relaxed), 1, "an answer");
}

#[tokio::test]
async fn a_400_without_a_json_rpc_body_fails_over() {
    use axum::http::StatusCode;

    // Something in front of the node refusing in its place.
    let (page, page_fake) = broken_provider(
        StatusCode::BAD_REQUEST,
        br#"{"error":"bad request"}"#,
        Duration::ZERO,
    )
    .await;
    let answer = br#"{"jsonrpc":"2.0","id":5,"result":"ok"}"#;
    let (live, _live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, public) = start_lb(&[page, live]).await;

    let (status, body) = post(&public, request(5)).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "ok");
    assert_eq!(page_fake.requests(), 1);
    let entry = &service.pool.snapshot()[0];
    assert_eq!(entry.transport_failures.load(Ordering::Relaxed), 1);
    assert_eq!(entry.served_total.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn another_4xx_fails_over_even_with_a_json_rpc_body() {
    use axum::http::StatusCode;

    // A 413 is this provider's request cap, not every node's verdict:
    // another node may answer.
    let too_big =
        br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32701,"message":"Request is too big"}}"#;
    let (limited, limited_fake) =
        broken_provider(StatusCode::PAYLOAD_TOO_LARGE, too_big, Duration::ZERO).await;
    let answer = br#"{"jsonrpc":"2.0","id":6,"result":"ok"}"#;
    let (live, _live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[limited, live]).await;

    let (status, body) = post(&public, request(6)).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "ok");
    assert_eq!(limited_fake.requests(), 1);
}

#[tokio::test]
async fn an_answer_behind_whitespace_is_still_an_answer() {
    // The body is judged by its first non-blank byte, however far in.
    let padded = format!(
        "{}{}",
        "\n".repeat(300),
        r#"{"jsonrpc":"2.0","id":7,"result":"ok"}"#
    );
    let (addr, fake) = fake_provider(padded.as_bytes(), Duration::ZERO).await;
    let (service, public) = start_lb(&[addr]).await;

    let (status, body) = post(&public, request(7)).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "ok");
    assert_eq!(fake.requests(), 1);
    let entry = &service.pool.snapshot()[0];
    assert_eq!(entry.served_total.load(Ordering::Relaxed), 1);
    assert_eq!(entry.transport_failures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_2xx_without_a_json_body_fails_over() {
    use axum::http::StatusCode;

    // Something in front of the node answering in its place with a
    // page, and a node answering 204 with nothing: neither is an
    // answer, and the client never sees them.
    let (page, page_fake) = fake_provider(b"<html>ok</html>", Duration::ZERO).await;
    let (empty, empty_fake) = broken_provider(StatusCode::NO_CONTENT, b"", Duration::ZERO).await;
    let answer = br#"{"jsonrpc":"2.0","id":9,"result":"ok"}"#;
    let (live, _live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, public) = start_lb(&[page, empty, live]).await;

    let (status, body) = post(&public, request(9)).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "ok");
    assert_eq!(page_fake.requests(), 1);
    assert_eq!(empty_fake.requests(), 1);
    // Not served, and a health failure each, as for a non-2xx.
    for entry in &service.pool.snapshot()[..2] {
        assert_eq!(
            entry
                .served_total
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "{}",
            entry.id
        );
        assert_eq!(
            entry
                .health_streak
                .load(std::sync::atomic::Ordering::Relaxed),
            -1,
            "{}",
            entry.id
        );
    }
}

#[tokio::test]
async fn http_error_body_never_reaches_the_client() {
    use axum::http::StatusCode;

    let (broken, broken_fake) = broken_provider(
        StatusCode::SERVICE_UNAVAILABLE,
        b"<html>busy</html>",
        Duration::ZERO,
    )
    .await;
    let (_service, public) = start_lb(&[broken]).await;

    let (status, body) = post(&public, request(2)).await;
    assert_eq!(status, 503); // Service Unavailable
    assert_eq!(
        body["error"]["code"], NO_HEALTHY_PROVIDER,
        "LB envelope, not the HTML"
    );
    assert_eq!(
        broken_fake.requests(),
        3,
        "the full budget was spent trying"
    );
}

#[tokio::test]
async fn dead_provider_fails_over_invisibly() {
    let dead = dead_addr().await;
    let answer = br#"{"jsonrpc":"2.0","id":3,"result":"ok"}"#;
    let (live, fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[dead, live]).await;

    let (status, body) = post(&public, request(3)).await;
    assert_eq!(status, 200, "the client never sees the dead provider");
    assert_eq!(body["result"], "ok");
    assert_eq!(fake.requests(), 1);
}

#[tokio::test]
async fn an_answer_time_is_the_answering_providers_own() {
    // The first provider times out after 200 ms and the second
    // answers after 30 ms. The second's time is its own, without the
    // 200 ms the request lost before it; an answer slower than the
    // timeout would not be an answer, so the bound cannot be missed.
    let (slow, slow_fake) = fake_provider(b"{}", Duration::from_secs(2)).await;
    let answer = br#"{"jsonrpc":"2.0","id":4,"result":"ok"}"#;
    let (fast, _fast_fake) = fake_provider(answer, Duration::from_millis(30)).await;
    let (service, public) = start_lb_with(&[slow, fast], |config| {
        config.proxy.attempt_timeout = Duration::from_millis(200);
    })
    .await;

    let (status, _) = post(&public, request(4)).await;
    assert_eq!(status, 200);
    assert_eq!(slow_fake.requests(), 1, "the slow provider was tried");

    let providers = service.pool.snapshot();
    assert_eq!(
        providers[0].answer_times(),
        None,
        "a timeout is no answer time"
    );
    let times = providers[1].answer_times().expect("the answer's time");
    assert_eq!(times.count, 1);
    assert!(times.floor_ms >= 30, "got {} ms", times.floor_ms);
    assert!(
        times.floor_ms < 200,
        "without the first provider's timeout, got {} ms",
        times.floor_ms
    );
}

#[tokio::test]
async fn exhausted_budget_answers_no_provider_with_the_request_id() {
    let addrs = [dead_addr().await, dead_addr().await, dead_addr().await];
    let (_service, public) = start_lb(&addrs).await;

    let (status, body) = post(&public, request(9)).await;
    assert_eq!(status, 503); // Service Unavailable
    assert_eq!(body["error"]["code"], NO_HEALTHY_PROVIDER);
    assert_eq!(body["id"], 9, "error envelopes echo the request id");
    let message = body["error"]["message"].as_str().expect("message");
    assert!(message.starts_with("lb: "), "{message}");
}

#[tokio::test]
async fn slow_provider_times_out_and_fails_over() {
    let (slow, slow_fake) = fake_provider(b"{}", Duration::from_millis(500)).await;
    let answer = br#"{"jsonrpc":"2.0","id":4,"result":"fast"}"#;
    let (fast, _fast_fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb_with(&[slow, fast], |config| {
        config.proxy.attempt_timeout = Duration::from_millis(100);
    })
    .await;

    let started = std::time::Instant::now();
    let (status, body) = post(&public, request(4)).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "fast");
    assert!(
        started.elapsed() < Duration::from_millis(450),
        "failover, not waiting out the sleep"
    );
    assert_eq!(slow_fake.requests(), 1);
}

#[tokio::test]
async fn a_slow_provider_that_still_answers_keeps_its_health() {
    // One provider, slow on the heavy query and quick on everything
    // else, as a busy node is. Each heavy request is one attempt that
    // times out on it; with a cheap request answered while it waits,
    // the timeout is the request's problem and not the provider's.
    let answer = br#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
    let (slow, fake) = slow_provider(answer, "arkiv_query", Duration::from_millis(500)).await;
    let (service, public) = start_lb_with(&[slow], |config| {
        config.proxy.attempt_timeout = Duration::from_millis(100);
        config.proxy.max_retries = 0;
    })
    .await;
    let provider = &service.pool.snapshot()[0];
    let heavy =
        json!({"jsonrpc": "2.0", "id": 2, "method": "arkiv_query", "params": ["$key = key(0x01)"]});

    for _ in 0..3 {
        let ((heavy_status, heavy_body), (cheap_status, _)) =
            tokio::join!(post(&public, heavy.clone()), post(&public, request(1)));
        assert_eq!(cheap_status, 200, "a cheap read is answered");
        assert_eq!(heavy_status, 503, "the heavy one is not");
        assert_eq!(heavy_body["error"]["code"], NO_HEALTHY_PROVIDER);
    }

    assert!(provider.is_eligible(), "slow is not down");
    assert_eq!(provider.health_streak.load(Ordering::Relaxed), 0);
    assert_eq!(
        provider.transport_failures.load(Ordering::Relaxed),
        3,
        "the timed-out attempts are still counted"
    );
    assert_eq!(fake.requests(), 6);
}

#[tokio::test]
async fn a_provider_that_times_out_without_answering_anything_is_quarantined() {
    let (slow, _fake) = fake_provider(b"{}", Duration::from_millis(500)).await;
    let (service, public) = start_lb_with(&[slow], |config| {
        config.proxy.attempt_timeout = Duration::from_millis(100);
        config.proxy.max_retries = 0;
    })
    .await;
    let provider = &service.pool.snapshot()[0];

    for _ in 0..3 {
        let (status, _) = post(&public, request(1)).await;
        assert_eq!(status, 503);
    }
    assert!(!provider.is_eligible(), "silent for three attempts: out");
}

#[tokio::test]
async fn deadline_wins_over_remaining_budget() {
    let (slow, _fake) = fake_provider(b"{}", Duration::from_secs(5)).await;
    let (_service, public) = start_lb_with(&[slow], |config| {
        config.proxy.attempt_timeout = Duration::from_millis(150);
        config.proxy.request_timeout = Duration::from_millis(250);
        config.proxy.max_retries = 10;
    })
    .await;

    let (status, body) = post(&public, request(5)).await;
    assert_eq!(status, 504); // Gateway Timeout
    assert_eq!(body["error"]["code"], REQUEST_TIMED_OUT);
    assert_eq!(
        _service.pool.lb_outcomes.timed_out.load(Ordering::Relaxed),
        1
    );
}

#[tokio::test]
async fn the_answers_the_lb_gives_itself_are_counted() {
    let addrs = [dead_addr().await, dead_addr().await];
    let (service, public) = start_lb(&addrs).await;
    let outcomes = &service.pool.lb_outcomes;

    // Both providers dead: the budget runs out with no answer.
    let (status, _) = post(&public, request(1)).await;
    assert_eq!(status, 503);
    assert_eq!(outcomes.no_provider_answered.load(Ordering::Relaxed), 1);

    // Nobody eligible: refused before any attempt.
    for provider in service.pool.snapshot().iter() {
        provider.set_health(false);
    }
    let (status, _) = post(&public, request(2)).await;
    assert_eq!(status, 503);
    assert_eq!(outcomes.no_healthy_provider.load(Ordering::Relaxed), 1);
    assert_eq!(outcomes.no_provider_answered.load(Ordering::Relaxed), 1);
    assert_eq!(outcomes.timed_out.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn oversized_response_is_terminal_not_retried() {
    let huge = vec![b'x'; 4096];
    let (big, _big_fake) = fake_provider(&huge, Duration::ZERO).await;
    let (ok, ok_fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (service, public) = start_lb_with(&[big, ok], |config| {
        config.proxy.max_response_size = bytesize::ByteSize::b(1024);
    })
    .await;

    let (status, body) = post(&public, request(6)).await;
    assert_eq!(status, 502); // Bad Gateway
    assert_eq!(body["error"]["code"], RESPONSE_TOO_LARGE);
    assert_eq!(
        ok_fake.requests(),
        0,
        "re-downloading elsewhere helps nobody"
    );
    assert_eq!(
        service.pool.snapshot()[0]
            .health_streak
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "a cap breach may be the query's fault, so it costs no health tick"
    );
}

#[tokio::test]
async fn oversized_request_is_refused_before_any_provider() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (_service, public) = start_lb_with(&[addr], |config| {
        config.proxy.max_request_size = bytesize::ByteSize::b(256);
    })
    .await;

    let big =
        json!({"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": ["x".repeat(1024)]});
    let (status, body) = post(&public, big).await;
    assert_eq!(status, 413); // Payload Too Large
    assert_eq!(body["error"]["code"], REQUEST_TOO_LARGE);
    assert_eq!(fake.requests(), 0);
}

#[tokio::test]
async fn truncated_body_is_not_reported_as_too_large() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;
    let authority = public.strip_prefix("http://").expect("http url");

    // Promise 100 bytes, deliver 8, close the write half; the read half
    // stays open for the answer.
    let mut stream = tokio::net::TcpStream::connect(authority)
        .await
        .expect("connect");
    stream
        .write_all(
            b"POST / HTTP/1.1\r\nHost: lb\r\nContent-Type: application/json\r\n\
              Content-Length: 100\r\n\r\n{\"id\":1,",
        )
        .await
        .expect("send partial body");
    stream.shutdown().await.expect("close write half");

    let mut answer = String::new();
    tokio::time::timeout(GIVE_UP_AFTER, stream.read_to_string(&mut answer))
        .await
        .expect("the LB answers a truncated body instead of waiting for the rest")
        .expect("read answer");
    assert!(
        answer.starts_with("HTTP/1.1 400"), // Bad Request
        "a truncated body is a bad request, not a size verdict: {answer:?}"
    );
    assert!(
        !answer.contains(&REQUEST_TOO_LARGE.to_string()),
        "{answer:?}"
    );
    assert_eq!(fake.requests(), 0, "nothing reached a provider");
}

#[tokio::test]
async fn stalled_body_read_times_out_and_fails_over() {
    // Headers and a first fragment arrive fast, then the body stops.
    // Only the attempt timeout can end this; the deadline is checked
    // between attempts, not during one.
    let (stalling, stall_hits) = raw_provider(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n",
        vec![b"{\"jsonrpc\":\"2.0\",".to_vec()],
        Duration::ZERO,
    )
    .await;
    let answer = br#"{"jsonrpc":"2.0","id":11,"result":"ok"}"#;
    let (live, live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb_with(&[stalling, live], |config| {
        config.proxy.attempt_timeout = Duration::from_millis(150);
        config.proxy.request_timeout = Duration::from_secs(30);
    })
    .await;

    let started = std::time::Instant::now();
    let (status, body) = post(&public, request(11)).await;
    assert_eq!(status, 200);
    assert_eq!(body["result"], "ok");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(150),
        "the stall must actually have been waited out: {elapsed:?}"
    );
    assert_eq!(stall_hits.load(Ordering::Relaxed), 1);
    assert_eq!(
        live_fake.requests(),
        1,
        "one failover, one request to the live provider"
    );
}

#[tokio::test]
async fn chunked_response_over_the_cap_is_refused() {
    // No content-length to check: only the running total while reading
    // can catch this one.
    let chunk = format!("400\r\n{}\r\n", "x".repeat(1024)).into_bytes();
    let (flood, flood_hits) = raw_provider(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        vec![chunk; 8],
        Duration::from_millis(5),
    )
    .await;
    let (_service, public) = start_lb_with(&[flood], |config| {
        config.proxy.max_response_size = bytesize::ByteSize::b(2048);
        config.proxy.attempt_timeout = Duration::from_secs(5);
    })
    .await;

    let (status, body) = post(&public, request(12)).await;
    assert_eq!(status, 502); // Bad Gateway
    assert_eq!(body["error"]["code"], RESPONSE_TOO_LARGE);
    assert_eq!(
        flood_hits.load(Ordering::Relaxed),
        1,
        "too large is terminal: the same provider is not asked again"
    );
}

#[tokio::test]
async fn no_retries_means_one_attempt() {
    use axum::http::StatusCode;

    let (broken, broken_fake) =
        broken_provider(StatusCode::BAD_GATEWAY, b"nope", Duration::ZERO).await;
    let (_service, public) = start_lb_with(&[broken], |config| {
        config.proxy.max_retries = 0;
    })
    .await;

    let (status, _body) = post(&public, request(13)).await;
    assert_eq!(status, 503); // Service Unavailable
    assert_eq!(
        broken_fake.requests(),
        1,
        "max_retries = 0 is one attempt, not zero and not two"
    );
}

#[tokio::test]
async fn get_is_answered_by_the_lb_not_a_provider() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    let response = client().get(&public).send().await.expect("lb answers");
    assert_eq!(response.status(), 405); // Method Not Allowed
    assert_eq!(
        response
            .headers()
            .get("allow")
            .and_then(|v| v.to_str().ok()),
        Some("POST, OPTIONS")
    );
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(content_type.starts_with("text/plain"), "{content_type}");
    assert!(response.text().await.expect("body").contains("POST"));
    assert_eq!(
        fake.requests(),
        0,
        "a browser visit must not cost a provider request"
    );
}

#[tokio::test]
async fn only_the_root_path_serves_on_the_public_listener() {
    let answer = br#"{"jsonrpc":"2.0","id":23,"result":"ok"}"#;
    let (addr, fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    // Admin paths on the wrong port: /node/{id} in particular would
    // otherwise be load-balanced and look like a pinned answer.
    for path in ["/nodes", "/node/p0", "/rpc"] {
        let response = client()
            .post(format!("{public}{path}"))
            .json(&request(23))
            .send()
            .await
            .expect("lb answers");
        assert_eq!(response.status(), 404, "{path}"); // Not Found
    }
    assert_eq!(fake.requests(), 0, "nothing off the root path is forwarded");

    let (status, body) = post(&public, request(23)).await;
    assert_eq!(status, 200, "the root path still serves");
    assert_eq!(body["result"], "ok");
}

#[tokio::test]
async fn empty_body_is_refused_without_spending_the_budget() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    let response = client()
        .post(&public)
        .header("content-type", "application/json")
        .body("")
        .send()
        .await
        .expect("lb answers");

    assert_eq!(response.status(), 400); // Bad Request
    assert_eq!(
        fake.requests(),
        0,
        "nodes answer an empty body with 400, which would burn every attempt"
    );
}

#[tokio::test]
async fn a_body_that_is_not_json_rpc_is_refused_without_spending_the_budget() {
    // A node answers 400 to a body whose first byte is not `{` or `[`,
    // before it parses anything; the LB refuses it the same way, so no
    // provider is tried or ticked for it. A truncated object is a
    // node's business: it starts right and gets a parse error answer.
    let answer = br#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
    let (addr, fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, public) = start_lb(&[addr]).await;

    for junk in ["ping", "  null", "method=eth_blockNumber", "\"{\""] {
        let response = client()
            .post(&public)
            .header("content-type", "application/json")
            .body(junk)
            .send()
            .await
            .expect("lb answers");
        assert_eq!(response.status(), 400, "{junk:?}");
    }
    assert_eq!(fake.requests(), 0, "no node saw them");
    let entry = &service.pool.snapshot()[0];
    assert_eq!(entry.health_streak.load(Ordering::Relaxed), 0);
    assert!(entry.is_eligible());

    let (status, _) = post(&public, request(1)).await;
    assert_eq!(status, 200, "a request that starts right is forwarded");
    assert_eq!(fake.requests(), 1);

    // Leading whitespace of any length is skipped, as a node skips it.
    let padded = format!("{}{}", " ".repeat(300), request(1));
    let response = client()
        .post(&public)
        .header("content-type", "application/json")
        .body(padded)
        .send()
        .await
        .expect("lb answers");
    assert_eq!(response.status(), 200);
    assert_eq!(fake.requests(), 2);
}

#[tokio::test]
async fn denied_method_is_refused_before_any_provider() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    let denied = json!({"jsonrpc": "2.0", "id": 21, "method": "admin_peers", "params": []});
    let (status, body) = post(&public, denied).await;
    assert_eq!(status, 200, "a denial is an answered request");
    assert_eq!(body["error"]["code"], METHOD_DENIED);
    assert_eq!(body["id"], 21);
    let message = body["error"]["message"].as_str().expect("message");
    assert_eq!(message, "lb: method not supported: admin_", "{message}");
    assert_eq!(
        fake.requests(),
        0,
        "a refused request must not reach a node"
    );
}

#[tokio::test]
async fn near_miss_methods_are_served() {
    let answer = br#"{"jsonrpc":"2.0","id":22,"result":"ok"}"#;
    let (addr, fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    for method in ["eth_sendRawTransaction", "eth_getProof", "debug_traceBlock"] {
        let call = json!({"jsonrpc": "2.0", "id": 22, "method": method, "params": []});
        let (status, body) = post(&public, call).await;
        assert_eq!(status, 200, "{method}");
        assert_eq!(body["result"], "ok", "{method} must reach a node");
    }
    assert_eq!(fake.requests(), 3);
}

#[tokio::test]
async fn traffic_failures_alone_quarantine_a_provider() {
    // Probing is disabled here: this flip comes from traffic outcomes only.
    let dead = dead_addr().await;
    let answer = br#"{"jsonrpc":"2.0","id":31,"result":"ok"}"#;
    let (live, _live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, public) = start_lb_with(&[dead, live], |config| {
        config.health.flip_after = 2;
    })
    .await;

    // Each request tries the dead provider first: the cursor comes back
    // around to it every time while it is still eligible.
    let providers = service.pool.snapshot();
    let (status, _body) = post(&public, request(31)).await;
    assert_eq!(status, 200, "the live provider carries the request");
    assert!(
        providers[0].is_eligible(),
        "one failure is not yet a verdict"
    );

    let (status, _body) = post(&public, request(31)).await;
    assert_eq!(status, 200);
    assert!(
        !providers[0].is_eligible(),
        "two failures in a row take the dead provider out of rotation"
    );

    for _ in 0..2 {
        let (status, _body) = post(&public, request(31)).await;
        assert_eq!(status, 200);
        assert!(!providers[0].is_eligible(), "and it stays out");
    }
    assert!(
        providers[1].is_eligible(),
        "the answering provider stays in"
    );
}

#[tokio::test]
async fn answered_traffic_earns_no_health_credit() {
    use std::sync::atomic::Ordering;

    let answer = br#"{"jsonrpc":"2.0","id":51,"result":"ok"}"#;
    let (live, _fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, public) = start_lb(&[live]).await;

    for _ in 0..5 {
        let (status, _body) = post(&public, request(51)).await;
        assert_eq!(status, 200);
    }

    let provider = service.pool.snapshot()[0].clone();
    assert_eq!(
        provider.health_streak.load(Ordering::Relaxed),
        0,
        "served answers must not build a success streak: only probes admit"
    );
    assert_eq!(
        provider.served.load(Ordering::Relaxed),
        5,
        "billing still counts every answer"
    );
}

#[tokio::test]
async fn the_served_counter_follows_answers_not_attempts() {
    use std::sync::atomic::Ordering;

    let dead = dead_addr().await;
    let answer = br#"{"jsonrpc":"2.0","id":32,"result":"ok"}"#;
    let (live, _live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, public) = start_lb(&[dead, live]).await;

    for _ in 0..3 {
        let (status, _body) = post(&public, request(32)).await;
        assert_eq!(status, 200);
    }

    let providers = service.pool.snapshot();
    assert_eq!(
        providers[0].served.load(Ordering::Relaxed),
        0,
        "a provider that never answered bills nothing, though it was tried"
    );
    assert_eq!(providers[1].served.load(Ordering::Relaxed), 3);
    assert_eq!(providers[0].transport_failures.load(Ordering::Relaxed), 3);
    assert_eq!(providers[1].transport_failures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_quarantined_provider_stops_receiving_traffic() {
    use axum::http::StatusCode;

    let (broken, broken_fake) =
        broken_provider(StatusCode::BAD_GATEWAY, b"nope", Duration::ZERO).await;
    let answer = br#"{"jsonrpc":"2.0","id":41,"result":"ok"}"#;
    let (live, live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb_with(&[broken, live], |config| {
        config.health.flip_after = 2;
    })
    .await;

    // The first two requests each fail on the broken provider before
    // reaching the live one; the other four must never touch it.
    for _ in 0..6 {
        let (status, _body) = post(&public, request(41)).await;
        assert_eq!(status, 200);
    }

    assert_eq!(
        broken_fake.requests(),
        2,
        "two failures flip the provider out; after that it gets nothing"
    );
    assert_eq!(
        live_fake.requests(),
        6,
        "the live provider carried every request"
    );
}

#[tokio::test]
async fn preflight_is_answered_without_a_provider() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    // What a browser sends before a cross-origin POST.
    let response = client()
        .request(reqwest::Method::OPTIONS, &public)
        .header("origin", "https://example.org")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "content-type")
        .send()
        .await
        .expect("lb answers");
    assert!(
        response.status().is_success(),
        "preflight must succeed: {}",
        response.status()
    );
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*"),
        "browser clients are part of the contract"
    );
    assert_eq!(fake.requests(), 0);
}

/// The admin listener's pinned forward: `POST /node/{id}`.
async fn post_pinned(service: &lb::service::Service, id: &str, body: Value) -> (u16, Value) {
    let url = format!("http://{}/node/{id}", service.admin_addr);
    post(&url, body).await
}

#[tokio::test]
async fn pinned_forward_reaches_an_ineligible_provider_and_changes_nothing() {
    let answer = br#"{"jsonrpc":"2.0","id":61,"result":"0x2a"}"#;
    let (addr, fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, _public) = start_lb(&[addr]).await;
    let provider = service.pool.snapshot()[0].clone();
    provider.set_health(false);

    let (status, body) = post_pinned(&service, "p0", request(61)).await;
    assert_eq!(status, 200, "eligibility does not gate a pinned forward");
    assert_eq!(body["result"], "0x2a");

    let seen = fake.seen.lock().expect("seen");
    let (headers, request_body) = &seen[0];
    assert_eq!(
        serde_json::from_slice::<Value>(request_body).expect("json"),
        request(61),
        "request body crosses untouched"
    );
    assert!(
        headers.get("authorization").is_none(),
        "client credentials must not cross here either"
    );
    assert!(
        !provider.is_eligible(),
        "a diagnostic answer readmits nobody"
    );
    assert_eq!(
        provider.served.load(Ordering::Relaxed),
        0,
        "diagnostics are not billed"
    );
    assert_eq!(provider.health_streak.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn pinned_forward_to_an_unknown_id_is_404() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (service, _public) = start_lb(&[addr]).await;

    let (status, body) = post_pinned(&service, "nope", request(62)).await;
    assert_eq!(status, 404); // Not Found
    let message = body["error"].as_str().expect("message");
    assert!(message.contains("nope"), "{message}");
    assert_eq!(fake.requests(), 0);
}

#[tokio::test]
async fn pinned_forward_still_refuses_denied_methods() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (service, _public) = start_lb(&[addr]).await;

    let denied = json!({"jsonrpc": "2.0", "id": 63, "method": "admin_peers", "params": []});
    let (status, body) = post_pinned(&service, "p0", denied).await;
    assert_eq!(status, 200, "same envelope as the public endpoint");
    assert_eq!(body["error"]["code"], METHOD_DENIED);
    assert_eq!(body["id"], 63);
    assert_eq!(
        fake.requests(),
        0,
        "the admin port is not a way around the denylist"
    );
}

#[tokio::test]
async fn pinned_forward_to_a_dead_provider_answers_502_without_failover() {
    let dead = dead_addr().await;
    let answer = br#"{"jsonrpc":"2.0","id":64,"result":"ok"}"#;
    let (live, live_fake) = fake_provider(answer, Duration::ZERO).await;
    let (service, _public) = start_lb(&[dead, live]).await;

    let (status, body) = post_pinned(&service, "p0", request(64)).await;
    assert_eq!(status, 502); // Bad Gateway
    assert_eq!(body["error"], "provider did not answer");
    assert_eq!(
        live_fake.requests(),
        0,
        "no failover: the operator asked this node in particular"
    );
    let provider = service.pool.snapshot()[0].clone();
    assert!(
        provider.is_eligible(),
        "a failed diagnostic quarantines nobody"
    );
    assert_eq!(provider.transport_failures.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn pinned_forward_refuses_an_oversized_request_like_the_public_endpoint() {
    let (addr, fake) = fake_provider(b"{}", Duration::ZERO).await;
    let (service, _public) = start_lb_with(&[addr], |config| {
        config.proxy.max_request_size = bytesize::ByteSize::b(256);
    })
    .await;

    let big =
        json!({"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": ["x".repeat(1024)]});
    let (status, body) = post_pinned(&service, "p0", big).await;
    assert_eq!(status, 413); // Payload Too Large
    assert_eq!(
        body["error"]["code"], REQUEST_TOO_LARGE,
        "the public envelope, so the operator sees what a client would see"
    );
    assert_eq!(fake.requests(), 0);
}

#[tokio::test]
async fn pinned_forward_answers_an_oversized_response_with_the_public_envelope() {
    let huge = vec![b'x'; 4096];
    let (big, _fake) = fake_provider(&huge, Duration::ZERO).await;
    let (service, _public) = start_lb_with(&[big], |config| {
        config.proxy.max_response_size = bytesize::ByteSize::b(1024);
    })
    .await;

    let (status, body) = post_pinned(&service, "p0", request(65)).await;
    assert_eq!(status, 502); // Bad Gateway
    assert_eq!(body["error"]["code"], RESPONSE_TOO_LARGE);
    assert_eq!(body["id"], 65, "the envelope echoes the request id");
}

#[tokio::test]
async fn a_batch_relays_untouched() {
    let answer =
        br#"[{"jsonrpc":"2.0","id":1,"result":"0x1"},{"jsonrpc":"2.0","id":2,"result":"0x2"}]"#;
    let (addr, fake) = fake_provider(answer, Duration::ZERO).await;
    let (_service, public) = start_lb(&[addr]).await;

    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []},
        {"jsonrpc": "2.0", "id": 2, "method": "eth_chainId", "params": []},
    ]);
    let (status, body) = post(&public, batch.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(body[0]["result"], "0x1");
    assert_eq!(body[1]["result"], "0x2");

    let seen = fake.seen.lock().expect("seen");
    assert_eq!(seen.len(), 1, "one batch is one provider request");
    assert_eq!(
        serde_json::from_slice::<Value>(&seen[0].1).expect("json"),
        batch,
        "the array crosses as one body, never split or re-encoded"
    );
}
