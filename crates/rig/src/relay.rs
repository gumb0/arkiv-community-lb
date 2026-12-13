//! A JSON-RPC relay in front of a node: honest, or lying about entities.
//! In the rig it stands in front of a dev node as one provider; on a
//! provider's box it stands between the tunnel client and the node, so
//! a live provider can be made to lie on demand. A test counterparty,
//! never a shipped component.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use tokio::net::TcpListener;

/// The lie a relay tells, chosen at start. Either one leaves the
/// probes' reads alone, so the probes see an honest node and only the
/// integrity round can notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lie {
    /// Every entity answered to `arkiv_getEntity` comes back with one
    /// byte added to its payload, the `bytes` attribute named `payload`.
    Entity,
    /// Every block answered to `eth_getBlockByNumber` comes back with
    /// another hash.
    Block,
    /// Every `arkiv_getEntity` is answered with a JSON-RPC error.
    ErrorEntity,
    /// `eth_blockNumber` keeps answering the first head the relay saw:
    /// the provider looks stuck behind the chain to the probes, which
    /// is lag, not lying.
    FrozenHead,
}

/// What a relay does besides passing requests on, chosen at start.
#[derive(Debug, Clone, Default)]
pub struct Behaviour {
    pub lie: Option<Lie>,
    /// Every request waits this long before it is passed on: an
    /// endpoint that holds each read for a fixed delay.
    pub delay: Duration,
    /// The waits of successive `arkiv_getEntity` requests, in turn and
    /// then from the start again: a node that answers some entity reads
    /// slowly and some fast. Empty for no wait.
    pub entity_delays: Vec<Duration>,
}

impl From<Lie> for Behaviour {
    fn from(lie: Lie) -> Self {
        Self {
            lie: Some(lie),
            ..Self::default()
        }
    }
}

/// Relays every request on `listener` to `upstream` until the process
/// ends.
pub async fn serve(listener: TcpListener, upstream: reqwest::Url, behaviour: Behaviour) {
    let client = reqwest::Client::new();
    // The head the frozen-head lie keeps answering, once it has one.
    let frozen = Arc::new(Mutex::new(None));
    let behaviour = Arc::new(behaviour);
    // How many entity reads have come, which picks the next wait.
    let entity_reads = Arc::new(AtomicUsize::new(0));
    let app = Router::new().fallback(move |body: Bytes| {
        let (client, upstream, frozen) = (client.clone(), upstream.clone(), frozen.clone());
        let (behaviour, entity_reads) = (behaviour.clone(), entity_reads.clone());
        async move {
            let wait =
                behaviour.delay + entity_delay(&body, &behaviour.entity_delays, &entity_reads);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            relay(&client, upstream, body, behaviour.lie, &frozen).await
        }
    });
    axum::serve(listener, app).await.expect("relay serves");
}

/// The wait for this request from `delays`: the next one in turn when
/// the request is a single `arkiv_getEntity`, none for anything else.
fn entity_delay(body: &Bytes, delays: &[Duration], entity_reads: &AtomicUsize) -> Duration {
    if delays.is_empty() {
        return Duration::ZERO;
    }
    let is_entity_read = serde_json::from_slice::<Value>(body)
        .is_ok_and(|request| request["method"] == "arkiv_getEntity");
    if !is_entity_read {
        return Duration::ZERO;
    }
    delays[entity_reads.fetch_add(1, Ordering::Relaxed) % delays.len()]
}

async fn relay(
    client: &reqwest::Client,
    upstream: reqwest::Url,
    body: Bytes,
    lie: Option<Lie>,
    frozen: &Mutex<Option<Value>>,
) -> Response {
    // Only the body goes on: the node needs no header of the caller's.
    let answer = match client
        .post(upstream)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.clone())
        .send()
        .await
    {
        Ok(answer) => answer,
        // The LB reads a non-2xx status as the node not answering,
        // which is what happened.
        Err(error) => return (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
    };
    let status = answer.status();
    let Ok(bytes) = answer.bytes().await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let bytes = match lie {
        Some(lie) if status.is_success() => altered(&body, bytes, lie, frozen),
        None | Some(_) => bytes,
    };
    (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response()
}

/// The answer as relayed with a lie on: altered when it is one the lie
/// changes, as it came otherwise. A batch, a body that is not JSON,
/// every other method, and an answer with nothing to alter pass
/// through untouched.
fn altered(request: &Bytes, answer: Bytes, lie: Lie, frozen: &Mutex<Option<Value>>) -> Bytes {
    let Ok(request) = serde_json::from_slice::<Value>(request) else {
        return answer;
    };
    let Ok(mut parsed) = serde_json::from_slice::<Value>(&answer) else {
        return answer;
    };
    let altered = match lie {
        Lie::Entity => alter_entity(&request, &mut parsed),
        Lie::ErrorEntity => error_entity(&request, &mut parsed),
        Lie::Block => alter_block(&request, &mut parsed),
        Lie::FrozenHead => freeze_head(&request, &mut parsed, frozen),
    };
    if !altered {
        return answer;
    }
    serde_json::to_vec(&parsed)
        .map(Bytes::from)
        .unwrap_or(answer)
}

/// Adds a byte to the payload attribute of the entity in the answer to
/// `arkiv_getEntity`; returns whether it did. An entity without one is
/// left as it is: there is nothing of the record to lie about.
fn alter_entity(request: &Value, answer: &mut Value) -> bool {
    if request["method"] != "arkiv_getEntity" {
        return false;
    }
    // Not `answer["result"]["attributes"]`: indexing a `null` result
    // to change it turns it into an object.
    let Some(attributes) = answer
        .pointer_mut("/result/attributes")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut altered = false;
    for attribute in attributes.iter_mut() {
        if attribute["name"] == "payload" && attribute["type"] == "bytes" {
            let payload = attribute["value"].as_str().unwrap_or("0x");
            attribute["value"] = Value::String(format!("{payload}00"));
            altered = true;
        }
    }
    altered
}

/// Replaces the answer to `arkiv_getEntity` with a JSON-RPC error
/// under the same id; returns whether it did.
fn error_entity(request: &Value, answer: &mut Value) -> bool {
    if request["method"] != "arkiv_getEntity" {
        return false;
    }
    *answer = serde_json::json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": { "code": -32000, "message": "entity store unavailable" },
    });
    true
}

/// Changes the hash of the block in the answer to `eth_getBlockByNumber`;
/// returns whether it did. A null answer, a block the node does not
/// have, stays null.
fn alter_block(request: &Value, answer: &mut Value) -> bool {
    if request["method"] != "eth_getBlockByNumber" {
        return false;
    }
    let Some(hash) = answer["result"]["hash"].as_str() else {
        return false;
    };
    // The last hex digit flipped: another hash, still well formed.
    let (head, last) = hash.split_at(hash.len() - 1);
    let other = if last == "0" { "1" } else { "0" };
    answer["result"]["hash"] = Value::String(format!("{head}{other}"));
    true
}

/// Answers `eth_blockNumber` with the first head seen, kept in
/// `frozen`; returns whether the answer was replaced.
fn freeze_head(request: &Value, answer: &mut Value, frozen: &Mutex<Option<Value>>) -> bool {
    if request["method"] != "eth_blockNumber" || answer["result"].is_null() {
        return false;
    }
    let mut frozen = frozen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match &*frozen {
        Some(head) => {
            answer["result"] = head.clone();
            true
        }
        None => {
            *frozen = Some(answer["result"].clone());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer() -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "result": {
            "key": "0x01",
            "expiresAt": "0x10",
            "attributes": [
                {"name": "kind", "type": "str", "value": "rpc.offer"},
                {"name": "payload", "type": "bytes", "value": "0xabcd"},
            ],
        }})
    }

    #[test]
    fn entity_reads_take_their_waits_in_turn_and_nothing_else_waits() {
        let delays = [Duration::from_millis(200), Duration::from_millis(50)];
        let reads = AtomicUsize::new(0);
        let entity = Bytes::from(r#"{"method":"arkiv_getEntity","params":["0x01"]}"#);
        let probe = Bytes::from(r#"{"method":"eth_blockNumber","params":[]}"#);
        assert_eq!(entity_delay(&entity, &delays, &reads), delays[0]);
        // A probe between two entity reads does not take a turn.
        assert_eq!(entity_delay(&probe, &delays, &reads), Duration::ZERO);
        assert_eq!(entity_delay(&entity, &delays, &reads), delays[1]);
        assert_eq!(entity_delay(&entity, &delays, &reads), delays[0]);
        assert_eq!(entity_delay(&entity, &[], &reads), Duration::ZERO);
    }

    #[test]
    fn an_entity_read_gets_a_different_payload() {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "arkiv_getEntity",
            "params": ["0x01"]});
        let mut answer = answer();
        assert!(alter_entity(&request, &mut answer));
        let attributes = &answer["result"]["attributes"];
        assert_eq!(attributes[1]["value"], "0xabcd00");
        assert_eq!(attributes[0]["value"], "rpc.offer", "only the payload");
        assert_eq!(answer["result"]["expiresAt"], "0x10", "only the payload");
    }

    #[test]
    fn an_entity_read_gets_an_error_and_nothing_else_does() {
        let request = json!({"jsonrpc": "2.0", "id": 7, "method": "arkiv_getEntity",
            "params": ["0x01"]});
        let mut replaced = answer();
        assert!(error_entity(&request, &mut replaced));
        assert_eq!(replaced["id"], 7, "the request's id");
        assert_eq!(replaced["error"]["code"], -32000);
        assert!(
            replaced.get("result").is_none(),
            "no result beside the error"
        );
        let mut other = answer();
        assert!(!error_entity(&json!({"method": "arkiv_query"}), &mut other));
        assert_eq!(other, answer());
    }

    #[test]
    fn an_entity_without_a_payload_or_no_entity_is_not_a_lie() {
        let request = json!({"method": "arkiv_getEntity", "params": ["0x01"]});
        let mut answer = json!({"result": {"key": "0x01", "attributes": [
            {"name": "kind", "type": "str", "value": "x"},
        ]}});
        assert!(!alter_entity(&request, &mut answer));
        let mut answer = json!({"result": null});
        assert!(!alter_entity(&request, &mut answer));
        assert_eq!(answer, json!({"result": null}));
    }

    #[test]
    fn other_methods_pass_untouched() {
        for request in [
            json!({"method": "arkiv_query", "params": ["$key = key(0x01)", {}]}),
            json!({"method": "eth_blockNumber", "params": []}),
            // A batch holding an entity read: only single requests are
            // altered, since the integrity round never batches.
            json!([{"method": "arkiv_getEntity", "params": ["0x01"]}]),
        ] {
            let mut answer = answer();
            assert!(!alter_entity(&request, &mut answer), "{request}");
            assert_eq!(answer, self::tests::answer());
        }
    }

    #[test]
    fn the_head_stays_where_the_relay_first_saw_it() {
        let frozen = Mutex::new(None);
        let request = json!({"method": "eth_blockNumber", "params": []});
        let mut first = json!({"jsonrpc": "2.0", "id": 1, "result": "0x10"});
        assert!(
            !freeze_head(&request, &mut first, &frozen),
            "the first answer passes"
        );
        let mut later = json!({"jsonrpc": "2.0", "id": 1, "result": "0x20"});
        assert!(freeze_head(&request, &mut later, &frozen));
        assert_eq!(later["result"], "0x10");
        let mut other = json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"});
        assert!(!freeze_head(
            &json!({"method": "eth_chainId"}),
            &mut other,
            &frozen
        ));
        assert_eq!(other["result"], "0x1");
    }

    #[test]
    fn a_block_gets_another_hash_and_nothing_else_changes() {
        let request = json!({"method": "eth_getBlockByNumber", "params": ["0x10", false]});
        let mut answer = json!({"jsonrpc": "2.0", "id": 1, "result": {
            "number": "0x10", "hash": "0xab10", "stateRoot": "0xcd",
        }});
        assert!(alter_block(&request, &mut answer));
        assert_eq!(answer["result"]["hash"], "0xab11");
        assert_eq!(answer["result"]["stateRoot"], "0xcd");
        let mut none = json!({"jsonrpc": "2.0", "id": 1, "result": null});
        assert!(!alter_block(&request, &mut none), "no block stays no block");
        let mut other = answer.clone();
        assert!(!alter_block(
            &json!({"method": "eth_blockNumber"}),
            &mut other
        ));
        assert_eq!(other, answer);
    }
}
