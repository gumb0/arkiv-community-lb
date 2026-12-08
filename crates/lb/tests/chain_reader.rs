//! The read client against a fake reference: what each call sends, with
//! the bearer key, and how each answer is read.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy_primitives::{Address, B256};
use axum::{Router, body::Bytes, http::HeaderMap, response::IntoResponse, routing::post};
use lb::chain::{
    reader::{BlockAt, PAGE_LIMIT, Query, ReadError, Reader},
    records::{Agreement, KIND_AGREEMENT, Record, Stored},
};
use serde_json::{Value, json};

const LB: &str = "0x411e31d7ebbfd636af234954db5f598cd80a878c";
const KEY: &str = "0x8863000000000000000000000000000000000000000000000000000000009057";

struct Reference {
    /// Every request: the bearer header, if any, and the JSON-RPC body.
    seen: Mutex<Vec<(Option<String>, Value)>>,
    /// The JSON-RPC response body to return, whatever the method.
    response: Value,
}

async fn reference(response: Value, key: Option<&str>) -> (Reader, Arc<Reference>) {
    let state = Arc::new(Reference {
        seen: Mutex::new(Vec::new()),
        response,
    });
    let app = Router::new().route(
        "/",
        post({
            let state = state.clone();
            move |headers: HeaderMap, body: Bytes| {
                let state = state.clone();
                async move {
                    let bearer = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let body: Value = serde_json::from_slice(&body).expect("json body");
                    state.seen.lock().expect("seen").push((bearer, body));
                    axum::Json(state.response.clone()).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    let reader = Reader::new(
        reqwest::Client::new(),
        format!("http://{addr}/").parse().expect("url"),
        key.map(str::to_owned),
        Duration::from_secs(2),
    );
    (reader, state)
}

fn ok(result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "result": result })
}

fn lb() -> Address {
    LB.parse().expect("address")
}

#[tokio::test]
async fn a_query_selects_every_record_field_at_the_page_limit_with_the_key() {
    let (reader, reference) = reference(
        ok(json!({ "data": [], "blockNumber": "0x1" })),
        Some("secret"),
    )
    .await;
    let query = Query::kind(KIND_AGREEMENT).creator(lb());
    let page = reader.query(&query).await.expect("page");
    assert!(page.entities.is_empty());
    assert!(!page.more);

    let seen = reference.seen.lock().expect("seen");
    let (bearer, body) = &seen[0];
    assert_eq!(bearer.as_deref(), Some("Bearer secret"));
    assert_eq!(body["method"], "arkiv_query");
    assert_eq!(body["params"][0], query.text());
    assert_eq!(
        body["params"][1]["select"],
        json!({
            "key": true,
            "creator": true,
            "createdAt": true,
            "updatedAt": true,
            "expiresAt": true,
            "attributes": true,
        })
    );
    assert_eq!(body["params"][1]["limit"], format!("{PAGE_LIMIT:#x}"));
}

#[tokio::test]
async fn rows_parse_into_stored_records_and_a_cursor_means_more() {
    let encoded = Agreement {
        provider: Address::ZERO,
        offer: alloy_primitives::B256::ZERO,
        wei_per_call: lb::chain::records::Wei::new(5),
        remote_port: 20001,
    }
    .encode();
    let attributes: Vec<Value> = encoded
        .to_read()
        .iter()
        .map(|a| json!({ "name": a.name, "type": a.type_tag, "value": a.value }))
        .collect();
    let row = json!({
        "key": KEY,
        "creator": LB,
        "createdAt": "0x191",
        "updatedAt": "0x191",
        "expiresAt": "0x92e21",
        "attributes": attributes,
    });
    let (reader, _) = reference(
        ok(json!({ "data": [row], "cursor": "b64:more", "blockNumber": "0x1" })),
        None,
    )
    .await;
    let page = reader
        .query(&Query::kind(KIND_AGREEMENT))
        .await
        .expect("page");
    assert!(page.more);
    assert!(page.entities[0].is(KIND_AGREEMENT));
    let stored = Stored::<Agreement>::decode(&page.entities[0]).expect("decodes");
    assert_eq!(stored.creator, lb());
    assert_eq!(stored.expires_at, 0x92e21);
    assert_eq!(stored.record.remote_port, 20001);
}

#[tokio::test]
async fn an_entity_is_read_by_its_key_and_null_is_none() {
    // As the node renders it, with the two fields a query does not
    // select.
    let entity = json!({
        "key": KEY,
        "owner": LB,
        "creator": LB,
        "createdAt": "0x220",
        "updatedAt": "0x220",
        "expiresAt": "0x784f00",
        "creationFlags": { "readonly": false, "permissionlessExtension": false, "raw": 0 },
        "attributes": [{ "name": "payload", "type": "bytes", "value": "0x0102" }],
    });
    let (reader, node) = reference(ok(entity), Some("secret")).await;
    let read = reader
        .entity(KEY.parse().expect("key"))
        .await
        .expect("read")
        .expect("an entity");
    assert_eq!(read.creator, lb());
    assert_eq!(read.expires_at, 0x784f00);
    assert_eq!(read.payload().expect("a payload").to_vec(), vec![1, 2]);
    {
        let seen = node.seen.lock().expect("seen");
        let (bearer, body) = &seen[0];
        assert_eq!(bearer.as_deref(), Some("Bearer secret"));
        assert_eq!(body["method"], "arkiv_getEntity");
        assert_eq!(body["params"], json!([KEY]));
    }

    let (reader, _) = reference(ok(Value::Null), None).await;
    assert_eq!(
        reader
            .entity(KEY.parse().expect("key"))
            .await
            .expect("read"),
        None
    );
}

#[tokio::test]
async fn a_pinned_query_asks_at_the_block_and_reads_the_block_answered_at() {
    let (reader, reference) =
        reference(ok(json!({ "data": [], "blockNumber": "0x8e1ff" })), None).await;
    let query = Query::kind(KIND_AGREEMENT).at_block(0x8e1ff);
    let page = reader.query(&query).await.expect("page");
    assert_eq!(page.block, 0x8e1ff);
    let seen = reference.seen.lock().expect("seen");
    assert_eq!(seen[0].1["params"][1]["atBlock"], "0x8e1ff");
    // The pin is an option, never a condition in the text.
    assert!(!query.text().contains("8e1ff"));
}

#[tokio::test]
async fn an_unpinned_query_sends_no_block_and_reads_the_head_it_was_answered_at() {
    let (reader, reference) =
        reference(ok(json!({ "data": [], "blockNumber": "0x1b4" })), None).await;
    let page = reader
        .query(&Query::kind(KIND_AGREEMENT))
        .await
        .expect("page");
    assert_eq!(page.block, 436);
    let seen = reference.seen.lock().expect("seen");
    assert!(seen[0].1["params"][1].get("atBlock").is_none());
}

#[tokio::test]
async fn a_page_without_the_block_it_was_answered_at_is_an_unexpected_shape() {
    // The node names the block on every query; a sample cannot be
    // judged without it, so the parse says so rather than every caller.
    let (reader, _) = reference(ok(json!({ "data": [] })), None).await;
    let error = reader
        .query(&Query::kind(KIND_AGREEMENT))
        .await
        .expect_err("no block");
    assert!(matches!(error, ReadError::Unexpected(_)));
}

#[tokio::test]
async fn a_block_is_asked_by_tag_or_number_and_read_down_to_the_fields_that_identify_it() {
    // A field the node also renders, and which a newer client may
    // render differently, is not read at all.
    let block = json!({
        "number": "0x1b4",
        "hash": KEY,
        "parentHash": KEY,
        "stateRoot": KEY,
        "transactionsRoot": KEY,
        "receiptsRoot": KEY,
        "transactions": [KEY],
        "totalDifficulty": "0x0",
        "size": "0x220",
    });
    let (reader, reference) = reference(ok(block), None).await;
    let finalized = reader
        .block(BlockAt::Finalized)
        .await
        .expect("block")
        .expect("has one");
    assert_eq!(finalized.number, 436);
    assert_eq!(finalized.hash, KEY.parse::<B256>().expect("hash"));
    assert_eq!(finalized.transactions.len(), 1);
    let by_number = reader.block(BlockAt::Number(436)).await.expect("block");
    assert_eq!(by_number.as_ref(), Some(&finalized));
    let seen = reference.seen.lock().expect("seen");
    assert_eq!(seen[0].1["method"], "eth_getBlockByNumber");
    // The second parameter, false, asks for transaction hashes rather
    // than full transactions: the hashes are what is compared.
    assert_eq!(seen[0].1["params"], json!(["finalized", false]));
    assert_eq!(seen[1].1["params"], json!(["0x1b4", false]));
}

#[tokio::test]
async fn a_null_result_is_an_answer_only_for_a_block() {
    // A null result reaches every read; for the others it is still an
    // unexpected shape, said by the read that knows what it expected.
    let (reader, _) = reference(ok(Value::Null), None).await;
    let error = reader.block_number().await.expect_err("no height");
    assert!(matches!(error, ReadError::Unexpected(_)));
    assert!(error.to_string().contains("not a quantity: null"));
    let error = reader
        .query(&Query::kind(KIND_AGREEMENT))
        .await
        .expect_err("no page");
    assert!(matches!(error, ReadError::Unexpected(_)));
}

#[tokio::test]
async fn a_block_the_node_does_not_have_is_none() {
    let (reader, _) = reference(ok(Value::Null), None).await;
    let block = reader
        .block(BlockAt::Number(1))
        .await
        .expect("null is an answer");
    assert_eq!(block, None);
}

#[tokio::test]
async fn a_count_selects_the_count_alone_and_reads_a_hex_quantity() {
    let (reader, reference) = reference(
        ok(json!({ "blockNumber": "0x10", "count": "0x7", "data": [] })),
        None,
    )
    .await;
    let query = Query::kind(KIND_AGREEMENT).creator(lb());
    assert_eq!(reader.count(&query).await.expect("count"), 7);
    let seen = reference.seen.lock().expect("seen");
    assert_eq!(seen[0].0, None);
    assert_eq!(seen[0].1["method"], "arkiv_query");
    assert_eq!(seen[0].1["params"][0], query.text());
    assert_eq!(
        seen[0].1["params"][1],
        json!({ "select": { "count": true } })
    );
}

#[tokio::test]
async fn an_answer_without_a_count_is_an_error() {
    let (reader, _) = reference(ok(json!({ "blockNumber": "0x10", "data": [] })), None).await;
    let query = Query::kind(KIND_AGREEMENT).creator(lb());
    assert!(reader.count(&query).await.is_err());
}

#[tokio::test]
async fn the_head_height_is_a_hex_quantity() {
    let (reader, reference) = reference(ok(json!("0x1b4")), None).await;
    assert_eq!(reader.block_number().await.expect("head"), 436);
    let seen = reference.seen.lock().expect("seen");
    assert_eq!(seen[0].1["method"], "eth_blockNumber");
}

#[tokio::test]
async fn a_balance_is_asked_at_the_head_and_read_as_wei() {
    // 0.02 GLM.
    let (reader, reference) = reference(ok(json!("0x470de4df820000")), None).await;
    let balance = reader.balance(lb()).await.expect("balance");
    assert_eq!(
        balance,
        alloy_primitives::U256::from(20_000_000_000_000_000u64)
    );
    let seen = reference.seen.lock().expect("seen");
    assert_eq!(seen[0].1["method"], "eth_getBalance");
    assert_eq!(seen[0].1["params"], json!([LB, "latest"]));
}

#[tokio::test]
async fn a_json_rpc_error_is_reported_with_its_code() {
    let (reader, _) = reference(
        json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32002, "message": "limit above the maximum" } }),
        None,
    )
    .await;
    let error = reader
        .count(&Query::kind(KIND_AGREEMENT))
        .await
        .expect_err("error");
    assert!(matches!(error, ReadError::Rpc { code: -32002, .. }));
    assert!(error.to_string().contains("limit above the maximum"));
}

#[tokio::test]
async fn an_unexpected_answer_is_reported_as_such() {
    let (reader, _) = reference(ok(json!("seven")), None).await;
    let error = reader
        .count(&Query::kind(KIND_AGREEMENT))
        .await
        .expect_err("error");
    assert!(matches!(error, ReadError::Unexpected(_)));
}

/// A node that answers every request with the same bytes, sent in
/// chunks with no declared length, so the cap is met as the body
/// arrives rather than in its header.
async fn chunked(body: Vec<u8>) -> Reader {
    let app = Router::new().route(
        "/",
        post(move || {
            let chunks: Vec<Result<Bytes, std::io::Error>> = body
                .chunks(1024)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                .collect();
            async move { axum::body::Body::from_stream(futures::stream::iter(chunks)) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    Reader::new(
        reqwest::Client::new(),
        format!("http://{addr}/").parse().expect("url"),
        None,
        Duration::from_secs(2),
    )
}

#[tokio::test]
async fn a_capped_reader_refuses_an_answer_over_the_cap() {
    let cap = 4 * 1024;
    let padded = ok(json!({ "data": [], "blockNumber": "0x1", "padding": "A".repeat(2 * cap) }));
    let query = Query::kind(KIND_AGREEMENT);

    // Declared length over the cap: refused from the header alone.
    let (reader, reference) = reference(padded.clone(), None).await;
    let error = reader
        .clone()
        .with_response_cap(cap)
        .query(&query)
        .await
        .expect_err("over the cap");
    assert!(
        matches!(error, ReadError::TooLarge { cap: c } if c == cap),
        "{error}"
    );
    assert_eq!(reference.seen.lock().expect("seen").len(), 1, "asked once");
    // The same answer under a higher cap, and without a cap, is read.
    reader
        .clone()
        .with_response_cap(4 * cap)
        .query(&query)
        .await
        .expect("under the cap");
    reader.query(&query).await.expect("unbounded");

    // No declared length: refused once the bytes read pass the cap.
    let reader = chunked(serde_json::to_vec(&padded).expect("json")).await;
    let error = reader
        .clone()
        .with_response_cap(cap)
        .query(&query)
        .await
        .expect_err("over the cap");
    assert!(matches!(error, ReadError::TooLarge { .. }), "{error}");
    reader.query(&query).await.expect("unbounded");
}

#[tokio::test]
async fn an_unreachable_reference_is_a_transport_error() {
    let reader = Reader::new(
        reqwest::Client::new(),
        "http://127.0.0.1:1/".parse().expect("url"),
        None,
        Duration::from_secs(2),
    );
    let error = reader.block_number().await.expect_err("unreachable");
    assert!(matches!(error, ReadError::Transport(_)));
    // The reason, not only "error sending request".
    assert!(
        error.to_string().to_lowercase().contains("refused"),
        "{error}"
    );
}
