//! A provider that speaks real JSON-RPC, for the suites that run the
//! LB against fake nodes: a node serving a fake chain, whose height is
//! how much of that chain it has. It answers block and entity reads
//! as an honest node would, and it can be told to lie in the ways the
//! integrity checks are meant to catch: a wrong block, a wrong entity,
//! a head kept behind. It answers the reference's reads too, so a
//! service test can run the LB against nothing but fakes.

use std::{
    net::SocketAddr,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use alloy_primitives::{Address, B256, keccak256};
use axum::{Router, body::Bytes, http::HeaderMap, response::IntoResponse};
use lb::chain::{
    ChainReader,
    reader::{BlockAt, BlockFields},
    records::ArkivEntity,
};
use serde_json::{Value, json};

use super::fake_chain::{FINALITY_LAG, FakeChain};

/// A provider that answers `eth_blockNumber` and `eth_chainId` from
/// settable state, with a switch to play dead (503 to everything), and
/// `eth_getBlockByNumber`, `arkiv_getEntity` and `arkiv_query` from the
/// chain it serves, up to its own height.
pub struct FakeProvider {
    pub height: AtomicU64,
    pub chain_id: AtomicU64,
    pub down: AtomicBool,
    /// Client requests answered. Probes send id 0, the tests' client
    /// sends id 1 — the only way to tell them apart at the fake.
    pub served: AtomicU64,
    /// Every request that arrived, probes and errors included.
    pub requests: AtomicU64,
    /// The last `Authorization` header seen, if any request carried one.
    pub authorization: std::sync::Mutex<Option<String>>,
    /// The body of the last request, as it arrived.
    pub last_body: std::sync::Mutex<Bytes>,
    /// The chain it serves. A provider made by id gets a chain of its
    /// own that nothing else writes to; one made on a shared chain
    /// serves what the reference and the other providers see.
    chain: FakeChain,
    /// Block reads answered, one of the two integrity reads.
    pub blocks: AtomicU64,
    /// The key of every entity read, the other one, in order, and the
    /// height each was answered at.
    pub asked_keys: std::sync::Mutex<Vec<B256>>,
    pub asked_at: std::sync::Mutex<Vec<u64>>,
    /// Lies, while the switch is on. A wrong block: every block
    /// answered with another hash. A wrong entity: every entity read
    /// answered with an altered payload. No entity: `null` for every
    /// entity read. Every, not one: a lie that
    /// should stop is the switch turned off between reads, and no test
    /// has needed a provider honest about some keys and not others.
    pub lie_block: AtomicBool,
    pub lie_entity: AtomicBool,
    pub hide_entities: AtomicBool,
    /// Null for every block, whatever its height: a way to be stale at
    /// will while the probes see a head at the chain's.
    pub hide_blocks: AtomicBool,
    /// Block and entity answers padded past the integrity checker's
    /// size cap, with a field the reader does not decode: valid
    /// answers too large to read.
    pub pad_answers: AtomicBool,
    /// An answer that is not the data in place of every block, or
    /// every entity; `unusable` says which kind.
    pub refuse_blocks: AtomicBool,
    pub refuse_entities: AtomicBool,
    pub unusable: std::sync::Mutex<Unusable>,
    /// Block and entity reads held back this long, to time them out
    /// while the probes, which have the shorter timeout, stay quick.
    pub delay_ms: AtomicU64,
    /// When not empty, each such read is held back by the next of
    /// these in turn, in place of `delay_ms`: a provider that is slow
    /// at some reads and fast at others.
    pub delays_ms: std::sync::Mutex<Vec<u64>>,
    /// How many reads took a delay from `delays_ms`, which picks the
    /// next one.
    delayed: AtomicU64,
    /// When set, an `arkiv_getEntity` is not answered here: its body
    /// is sent on to this URL as it came, and that answer is returned.
    /// A provider that runs no node and passes its requests on.
    pub forward_entity_reads_to: std::sync::Mutex<Option<String>>,
}

pub async fn rpc_provider(chain_id: u64) -> (SocketAddr, Arc<FakeProvider>) {
    serve(FakeChain::new(Address::ZERO, chain_id)).await
}

/// A provider serving the fake chain, at the chain's id.
pub async fn rpc_provider_on(chain: &FakeChain) -> (SocketAddr, Arc<FakeProvider>) {
    serve(chain.clone()).await
}

async fn serve(chain: FakeChain) -> (SocketAddr, Arc<FakeProvider>) {
    let rpc = Arc::new(FakeProvider {
        height: AtomicU64::new(1),
        chain_id: AtomicU64::new(chain.chain_id()),
        down: AtomicBool::new(false),
        served: AtomicU64::new(0),
        requests: AtomicU64::new(0),
        authorization: std::sync::Mutex::new(None),
        last_body: std::sync::Mutex::new(Bytes::new()),
        chain,
        blocks: AtomicU64::new(0),
        asked_keys: std::sync::Mutex::new(Vec::new()),
        asked_at: std::sync::Mutex::new(Vec::new()),
        lie_block: AtomicBool::new(false),
        lie_entity: AtomicBool::new(false),
        hide_entities: AtomicBool::new(false),
        hide_blocks: AtomicBool::new(false),
        pad_answers: AtomicBool::new(false),
        refuse_blocks: AtomicBool::new(false),
        refuse_entities: AtomicBool::new(false),
        unusable: std::sync::Mutex::new(Unusable::RpcError),
        delay_ms: AtomicU64::new(0),
        delays_ms: std::sync::Mutex::new(Vec::new()),
        delayed: AtomicU64::new(0),
        forward_entity_reads_to: std::sync::Mutex::new(None),
    });
    let state = rpc.clone();
    let app = Router::new().fallback(move |headers: HeaderMap, body: Bytes| {
        let state = state.clone();
        async move {
            state.requests.fetch_add(1, Ordering::Relaxed);
            if let Some(value) = headers.get("authorization") {
                *state.authorization.lock().expect("authorization") =
                    Some(value.to_str().unwrap_or_default().to_string());
            }
            if state.down.load(Ordering::Relaxed) {
                return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "down").into_response();
            }
            *state.last_body.lock().expect("last body") = body.clone();
            let request: Value = serde_json::from_slice(&body).expect("json request");
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            if id != json!(0) {
                state.served.fetch_add(1, Ordering::Relaxed);
            }
            let method = request.get("method").and_then(Value::as_str);
            let forward_to = state
                .forward_entity_reads_to
                .lock()
                .expect("forward")
                .clone();
            if let (Some("arkiv_getEntity"), Some(url)) = (method, forward_to) {
                return forward(&url, body).await;
            }
            let refused = match method {
                Some("eth_getBlockByNumber") => state.refuse_blocks.load(Ordering::Relaxed),
                Some("arkiv_getEntity") => state.refuse_entities.load(Ordering::Relaxed),
                _ => false,
            };
            if refused {
                let unusable = *state.unusable.lock().expect("unusable");
                return match unusable {
                    Unusable::RpcError => {
                        let error = json!({"code": -32000, "message": "refused"});
                        axum::Json(json!({"jsonrpc": "2.0", "id": id, "error": error}))
                            .into_response()
                    }
                    Unusable::Status => {
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
                    }
                    Unusable::NotJson => "not json".into_response(),
                    Unusable::WrongShape => {
                        axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": "0x1"}))
                            .into_response()
                    }
                };
            }
            let params = request.get("params").cloned().unwrap_or(Value::Null);
            let result = match request.get("method").and_then(Value::as_str) {
                Some("eth_blockNumber") => {
                    json!(format!("{:#x}", state.height.load(Ordering::Relaxed)))
                }
                Some("eth_chainId") => {
                    json!(format!("{:#x}", state.chain_id.load(Ordering::Relaxed)))
                }
                Some("eth_getBlockByNumber") => state.block(&params).await,
                Some("arkiv_getEntity") => state.entity(&params).await,
                Some("arkiv_query") => state.query(&params).await,
                other => panic!("unexpected method probed: {other:?}"),
            };
            axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    (addr, rpc)
}

/// The answers a provider can give that are not the data.
#[derive(Clone, Copy, Debug)]
pub enum Unusable {
    /// A JSON-RPC error.
    RpcError,
    /// A 500 with no body.
    Status,
    /// A 200 whose body is not JSON.
    NotJson,
    /// A JSON-RPC result that is neither a block nor an entity.
    WrongShape,
}

/// Sends `body` on to `url` and returns the answer with its status; a
/// 502 when the endpoint gave none.
async fn forward(url: &str, body: Bytes) -> axum::response::Response {
    let sent = reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    let Ok(answer) = sent else {
        return axum::http::StatusCode::BAD_GATEWAY.into_response();
    };
    let status = answer.status();
    match answer.bytes().await {
        Ok(body) => (status, [("content-type", "application/json")], body).into_response(),
        Err(_) => axum::http::StatusCode::BAD_GATEWAY.into_response(),
    }
}

impl FakeProvider {
    async fn delay(&self) {
        let delay = {
            let delays = self.delays_ms.lock().expect("delays");
            match delays.len() {
                0 => self.delay_ms.load(Ordering::Relaxed),
                len => delays[self.delayed.fetch_add(1, Ordering::Relaxed) as usize % len],
            }
        };
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }

    /// `eth_getBlockByNumber`: the chain's block, as a node renders it,
    /// or null past this provider's own height. `finalized` is the
    /// chain's margin behind this provider's height.
    async fn block(&self, params: &Value) -> Value {
        self.blocks.fetch_add(1, Ordering::Relaxed);
        self.delay().await;
        let height = self.height.load(Ordering::Relaxed);
        let number = match params[0].as_str() {
            Some("finalized") => height.saturating_sub(FINALITY_LAG),
            Some(hex) => parse_hex(hex),
            None => panic!("a block tag or number"),
        };
        if number > height || self.hide_blocks.load(Ordering::Relaxed) {
            return Value::Null;
        }
        let Some(mut block) = self
            .chain
            .block(BlockAt::Number(number))
            .await
            .expect("chain up")
        else {
            return Value::Null;
        };
        if self.lie_block.load(Ordering::Relaxed) {
            block.hash = keccak256(block.hash);
        }
        self.padded(render_block(&block))
    }

    /// The answer as it is, or with the padding field when switched on.
    fn padded(&self, mut answer: Value) -> Value {
        if self.pad_answers.load(Ordering::Relaxed) {
            answer["padding"] = Value::String("A".repeat(lb::integrity::RESPONSE_CAP));
        }
        answer
    }

    /// `arkiv_getEntity`: the entity at this provider's height, `null`
    /// when it is not alive there.
    async fn entity(&self, params: &Value) -> Value {
        self.delay().await;
        let key = B256::from_str(params[0].as_str().expect("a key")).expect("a key");
        let at = self.height.load(Ordering::Relaxed);
        self.asked_keys.lock().expect("asked keys").push(key);
        self.asked_at.lock().expect("asked at").push(at);
        if self.hide_entities.load(Ordering::Relaxed) {
            return Value::Null;
        }
        let Some(entity) = self
            .chain
            .entity(key)
            .filter(|entity| entity.expires_at > at)
        else {
            return Value::Null;
        };
        let mut entity = entity.as_arkiv_entity();
        if self.lie_entity.load(Ordering::Relaxed) {
            // One byte more on the payload attribute's hex.
            let payload = entity
                .attributes
                .iter_mut()
                .find(|a| a.name == "payload")
                .expect("every record carries a payload");
            let altered = format!("{}00", payload.value.as_str().expect("hex"));
            payload.value = Value::String(altered);
        }
        self.padded(render_entity(&entity))
    }

    /// `arkiv_query`, in the one shape the LB sends it, as a reference:
    /// the page alive past a height. Answered at this provider's height, or at
    /// `atBlock` when the read is pinned; an entity is on the answer
    /// when it is alive at that block.
    async fn query(&self, params: &Value) -> Value {
        self.delay().await;
        let text = params[0].as_str().expect("a query text");
        let at = match params[1]["atBlock"].as_str() {
            Some(hex) => parse_hex(hex),
            None => self.height.load(Ordering::Relaxed),
        };
        let Some(head) = argument(text, "$expiresAt > u64(") else {
            panic!("unexpected query: {text}");
        };
        let head: u64 = head.parse().expect("a height");
        let data: Vec<Value> = self
            .chain
            .entities()
            .iter()
            .filter(|entity| entity.expires_at > head && entity.expires_at > at)
            .map(|entity| render_entity(&entity.as_arkiv_entity()))
            .collect();
        self.padded(json!({ "data": data, "blockNumber": format!("{at:#x}") }))
    }
}

fn parse_hex(hex: &str) -> u64 {
    u64::from_str_radix(hex.trim_start_matches("0x"), 16).expect("a hex quantity")
}

/// What stands between `opener` and the next `)` in the query text.
fn argument<'a>(text: &'a str, opener: &str) -> Option<&'a str> {
    text.split(opener)
        .nth(1)
        .and_then(|rest| rest.split(')').next())
}

/// A block in the node's JSON, with the fields the reader decodes and
/// one it does not, the way a real answer has more than is read.
fn render_block(block: &BlockFields) -> Value {
    json!({
        "number": format!("{:#x}", block.number),
        "hash": block.hash,
        "parentHash": block.parent_hash,
        "stateRoot": block.state_root,
        "transactionsRoot": block.transactions_root,
        "receiptsRoot": block.receipts_root,
        "transactions": block.transactions,
        "size": "0x220",
    })
}

/// An entity as one row of a query answer.
fn render_entity(entity: &ArkivEntity) -> Value {
    let attributes: Vec<Value> = entity
        .attributes
        .iter()
        .map(|attribute| {
            json!({ "name": attribute.name, "type": attribute.type_tag, "value": attribute.value })
        })
        .collect();
    json!({
        "key": entity.key,
        "creator": entity.creator,
        "createdAt": format!("{:#x}", entity.created_at),
        "updatedAt": format!("{:#x}", entity.updated_at),
        "expiresAt": format!("{:#x}", entity.expires_at),
        "attributes": attributes,
    })
}
