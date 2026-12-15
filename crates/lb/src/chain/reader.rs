//! The read client: plain JSON-RPC against the reference endpoint,
//! with its bearer key, for everything the LB reads from the chain —
//! marketplace records, the entity count behind them, the head height.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use alloy_primitives::{Address, B256, U256};
use reqwest::{Url, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::records::{ArkivEntity, AttributeValue, EntityKey, SCHEMA_VERSION, parse_u64};

/// The node's page maximum. Asking for more is an error, not a smaller
/// page, so no read ever asks for more.
pub const PAGE_LIMIT: u64 = 100;

/// A filter for `arkiv_query`. Built from typed conditions, so that a
/// fake chain can evaluate the same query the node is sent; `text()`
/// renders them in the node's query language, joined by `AND`. Every
/// query of the LB's own records starts from a record kind at the
/// schema version this code understands, so a newer record never takes
/// a row of the page or a unit of the count. The one exception is the
/// integrity checker's page of keys, which samples entities of any
/// writer.
#[derive(Debug, Clone)]
pub struct Query {
    pub conditions: Vec<Condition>,
    /// The block the query is answered at, instead of the head. Not a
    /// condition: it goes in the request's options, not its text.
    pub at_block: Option<u64>,
    /// Whether the rows come sorted by key, lowest first. Without it
    /// the node answers in creation order.
    pub by_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// `$key = key(…)`: one entity.
    Key(EntityKey),
    /// `$key > key(…)`: with the sort by key, the rows that follow
    /// this point of the key space.
    KeyAfter(EntityKey),
    Creator(Address),
    Attribute(&'static str, AttributeValue),
    /// `$expiresAt > head`: only records still alive at `head`. The node
    /// hides expired records anyway; this is boundary exactness.
    ExpiresAfter(u64),
    /// `$expiresAt <= block`: how discovery ignores offers with a
    /// lifetime longer than it accepts.
    ExpiresBy(u64),
}

impl Query {
    pub fn kind(kind: &str) -> Self {
        Self {
            conditions: vec![
                Condition::Attribute("kind", AttributeValue::Str(kind.to_owned())),
                Condition::Attribute("v", AttributeValue::I32(SCHEMA_VERSION)),
            ],
            at_block: None,
            by_key: false,
        }
    }

    /// Entities of any writer and kind that are alive past `height`,
    /// sorted by key.
    pub fn live_by_key(height: u64) -> Self {
        Self {
            conditions: vec![Condition::ExpiresAfter(height)],
            at_block: None,
            by_key: true,
        }
    }

    /// Only the rows whose key is greater than this one.
    pub fn key_after(mut self, key: EntityKey) -> Self {
        self.conditions.push(Condition::KeyAfter(key));
        self
    }

    /// Answered at this block rather than at the head.
    pub fn at_block(mut self, block: u64) -> Self {
        self.at_block = Some(block);
        self
    }

    pub fn creator(mut self, creator: Address) -> Self {
        self.conditions.push(Condition::Creator(creator));
        self
    }

    /// Narrows the query to the one entity with this key.
    pub fn key(mut self, key: EntityKey) -> Self {
        self.conditions.push(Condition::Key(key));
        self
    }

    pub fn attr_addr(self, name: &'static str, value: Address) -> Self {
        self.attribute(name, AttributeValue::Addr(value))
    }

    pub fn attr_str(self, name: &'static str, value: &str) -> Self {
        self.attribute(name, AttributeValue::Str(value.to_owned()))
    }

    pub fn attr_u64(self, name: &'static str, value: u64) -> Self {
        self.attribute(name, AttributeValue::U64(value))
    }

    pub fn attr_key(self, name: &'static str, value: EntityKey) -> Self {
        self.attribute(name, AttributeValue::Key(value))
    }

    fn attribute(mut self, name: &'static str, value: AttributeValue) -> Self {
        self.conditions.push(Condition::Attribute(name, value));
        self
    }

    pub fn expires_after(mut self, head: u64) -> Self {
        self.conditions.push(Condition::ExpiresAfter(head));
        self
    }

    pub fn expires_by(mut self, block: u64) -> Self {
        self.conditions.push(Condition::ExpiresBy(block));
        self
    }

    pub fn text(&self) -> String {
        let filter = self
            .conditions
            .iter()
            .map(Condition::text)
            .collect::<Vec<_>>()
            .join(" AND ");
        if self.by_key {
            format!("{filter} ORDER BY $key")
        } else {
            filter
        }
    }
}

impl Condition {
    fn text(&self) -> String {
        match self {
            Self::Key(key) => format!("$key = key({key:#x})"),
            Self::KeyAfter(key) => format!("$key > key({key:#x})"),
            Self::Creator(creator) => format!("$creator = addr({creator:#x})"),
            Self::Attribute(name, value) => format!("{name} = {}", literal(value)),
            Self::ExpiresAfter(head) => format!("$expiresAt > u64({head})"),
            Self::ExpiresBy(block) => format!("$expiresAt <= u64({block})"),
        }
    }
}

/// A typed literal in the query language. A string's only escape is a
/// quote doubled.
fn literal(value: &AttributeValue) -> String {
    match value {
        AttributeValue::Str(s) => format!("str('{}')", s.replace('\'', "''")),
        AttributeValue::I32(n) => format!("i32({n})"),
        AttributeValue::U64(n) => format!("u64({n})"),
        AttributeValue::Addr(a) => format!("addr({a:#x})"),
        AttributeValue::Key(k) => format!("key({k:#x})"),
        // Bytes are never indexed, so no query filters on one; the node
        // refuses the comparison, and so does this.
        AttributeValue::Bytes(_) => unreachable!("a bytes attribute cannot be filtered on"),
    }
}

/// One page of a query. `more` means the node had rows beyond the page
/// limit; the callers that must see everything check the count first.
/// `block` is the block the node answered at: the head, unless the
/// query was pinned.
#[derive(Debug, Clone)]
pub struct Page {
    pub entities: Vec<ArkivEntity>,
    pub more: bool,
    pub block: u64,
}

/// Which block to read: the latest finalized one, or one by number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockAt {
    Finalized,
    Number(u64),
}

/// The fields of a block that say whether two nodes hold the same one:
/// the hashes and roots the header commits to, and the transaction
/// hashes the body is made of. Nothing else, so the JSON rendering of
/// other fields, which differs between client versions, plays no part.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockFields {
    #[serde(deserialize_with = "super::records::deserialize_quantity")]
    pub number: u64,
    pub hash: B256,
    pub parent_hash: B256,
    pub state_root: B256,
    pub transactions_root: B256,
    pub receipts_root: B256,
    pub transactions: Vec<B256>,
}

impl BlockAt {
    fn param(self) -> Value {
        match self {
            Self::Finalized => json!("finalized"),
            Self::Number(number) => json!(format!("{number:#x}")),
        }
    }
}

/// What the LB reads from the chain. `Reader` is the real one; a test
/// implements it over an in-memory store. The futures are `Send` so a
/// generic caller can run under `tokio::spawn`.
pub trait ChainReader: Send + Sync {
    fn block_number(&self) -> impl Future<Output = Result<u64, ReadError>> + Send;
    fn block(
        &self,
        at: BlockAt,
    ) -> impl Future<Output = Result<Option<BlockFields>, ReadError>> + Send;
    fn balance(&self, account: Address) -> impl Future<Output = Result<U256, ReadError>> + Send;
    fn query(&self, query: &Query) -> impl Future<Output = Result<Page, ReadError>> + Send;
    fn count(&self, query: &Query) -> impl Future<Output = Result<u64, ReadError>> + Send;
    fn entity(
        &self,
        key: EntityKey,
    ) -> impl Future<Output = Result<Option<ArkivEntity>, ReadError>> + Send;
}

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("the reference could not be reached: {}", super::transport_causes(.0))]
    Transport(#[from] reqwest::Error),
    #[error("the reference answered {0}")]
    Status(u16),
    #[error("the reference returned an error: {code} {message}")]
    Rpc { code: i64, message: String },
    #[error("the reference answered with an unexpected shape: {0}")]
    Unexpected(String),
    #[error("the answer exceeded {cap} bytes")]
    TooLarge { cap: usize },
}

/// The id of the next request, one counter for every reader.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A request, its fields in the order the SDK's client writes them.
#[derive(Serialize)]
struct Request<'a> {
    jsonrpc: &'a str,
    id: u64,
    method: &'a str,
    params: Value,
}

#[derive(Deserialize)]
struct RpcResponse {
    result: Option<Value>,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    code: i64,
    message: String,
}

#[derive(Deserialize)]
struct QueryResult {
    #[serde(default)]
    data: Vec<ArkivEntity>,
    cursor: Option<String>,
    #[serde(rename = "blockNumber")]
    block_number: Value,
}

#[derive(Clone)]
pub struct Reader {
    client: reqwest::Client,
    url: Url,
    key: Option<String>,
    timeout: Duration,
    /// The most bytes an answer may have; unbounded unless set.
    response_cap: usize,
}

impl Reader {
    /// The client is the service's shared one; the timeout applies per
    /// request.
    pub fn new(client: reqwest::Client, url: Url, key: Option<String>, timeout: Duration) -> Self {
        Self {
            client,
            url,
            key,
            timeout,
            response_cap: usize::MAX,
        }
    }

    /// Refuses an answer larger than this, by its declared length or as
    /// it arrives, instead of buffering it. For reads of nodes that are
    /// not trusted; the reference's reads stay unbounded.
    pub fn with_response_cap(mut self, bytes: usize) -> Self {
        self.response_cap = bytes;
        self
    }

    /// The head height.
    pub async fn block_number(&self) -> Result<u64, ReadError> {
        let result = self.call("eth_blockNumber", json!([])).await?;
        parse_u64(&result).ok_or_else(|| ReadError::Unexpected(format!("not a quantity: {result}")))
    }

    /// The fields that identify a block, with its transactions as
    /// hashes; `None` when the node does not have the block.
    pub async fn block(&self, at: BlockAt) -> Result<Option<BlockFields>, ReadError> {
        let result = self
            .call("eth_getBlockByNumber", json!([at.param(), false]))
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        serde_json::from_value(result)
            .map(Some)
            .map_err(|e| ReadError::Unexpected(format!("not a block: {e}")))
    }

    /// An account's balance in wei, at the head. The LB asks about its
    /// own key: a dry key stops every write.
    pub async fn balance(&self, account: Address) -> Result<U256, ReadError> {
        let params = json!([format!("{account:#x}"), "latest"]);
        let result = self.call("eth_getBalance", params).await?;
        // alloy's U256 reads the JSON-RPC hex quantity itself.
        serde_json::from_value(result.clone())
            .map_err(|_| ReadError::Unexpected(format!("not a hex quantity: {result}")))
    }

    /// One page of records matching the query, with every field a record
    /// needs selected. The payload is one of the attributes.
    pub async fn query(&self, query: &Query) -> Result<Page, ReadError> {
        let mut options = json!({
            "select": {
                "key": true,
                "creator": true,
                "createdAt": true,
                "updatedAt": true,
                "expiresAt": true,
                "attributes": true,
            },
            "limit": format!("{PAGE_LIMIT:#x}"),
        });
        if let Some(block) = query.at_block {
            options["atBlock"] = json!(format!("{block:#x}"));
        }
        let result = self
            .call("arkiv_query", json!([query.text(), options]))
            .await?;
        let result: QueryResult =
            serde_json::from_value(result).map_err(|e| ReadError::Unexpected(e.to_string()))?;
        let block = parse_u64(&result.block_number).ok_or_else(|| {
            ReadError::Unexpected(format!(
                "blockNumber is not a quantity: {}",
                result.block_number
            ))
        })?;
        Ok(Page {
            entities: result.data,
            more: result.cursor.is_some(),
            block,
        })
    }

    /// How many records match the query, without paging.
    pub async fn count(&self, query: &Query) -> Result<u64, ReadError> {
        // The count projection of a query, the way the node's API documents
        // counting; with nothing else selected, no rows come back.
        let result = self
            .call(
                "arkiv_query",
                json!([query.text(), { "select": { "count": true } }]),
            )
            .await?;
        parse_u64(&result["count"])
            .ok_or_else(|| ReadError::Unexpected(format!("no count in the answer: {result}")))
    }

    /// One entity by its key, at the head, with `arkiv_getEntity`;
    /// `None` when the node has no such entity.
    pub async fn entity(&self, key: EntityKey) -> Result<Option<ArkivEntity>, ReadError> {
        let result = self
            .call("arkiv_getEntity", json!([format!("{key:#x}")]))
            .await?;
        if result.is_null() {
            return Ok(None);
        }
        serde_json::from_value(result)
            .map(Some)
            .map_err(|e| ReadError::Unexpected(format!("not an entity: {e}")))
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, ReadError> {
        // The request the SDK's client sends, field for field, so a
        // provider cannot tell the LB's own reads from a client's: the
        // SDK numbers its requests from one counter for the process.
        // From 1, since the probes keep id 0; nothing here reads the id
        // back.
        let body = Request {
            jsonrpc: "2.0",
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            method,
            params,
        };
        let mut request = self
            .client
            .post(self.url.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .json(&body)
            .timeout(self.timeout);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(ReadError::Status(status.as_u16()));
        }
        let body = self.read_body(response).await?;
        let response: RpcResponse =
            serde_json::from_slice(&body).map_err(|e| ReadError::Unexpected(e.to_string()))?;
        if let Some(error) = response.error {
            return Err(ReadError::Rpc {
                code: error.code,
                message: error.message,
            });
        }
        // A null result is an answer (a block the node does not have);
        // an absent one reads the same, and the caller's parse says
        // what it expected instead.
        Ok(response.result.unwrap_or(Value::Null))
    }

    /// The body, within the cap: a declared length over it is refused
    /// before a byte is read, an undeclared one as soon as it passes.
    async fn read_body(&self, mut response: reqwest::Response) -> Result<Vec<u8>, ReadError> {
        let cap = self.response_cap;
        if response
            .content_length()
            .is_some_and(|length| length > cap as u64)
        {
            return Err(ReadError::TooLarge { cap });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > cap {
                return Err(ReadError::TooLarge { cap });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

impl ChainReader for Reader {
    async fn block_number(&self) -> Result<u64, ReadError> {
        Reader::block_number(self).await
    }

    async fn block(&self, at: BlockAt) -> Result<Option<BlockFields>, ReadError> {
        Reader::block(self, at).await
    }

    async fn balance(&self, account: Address) -> Result<U256, ReadError> {
        Reader::balance(self, account).await
    }

    async fn query(&self, query: &Query) -> Result<Page, ReadError> {
        Reader::query(self, query).await
    }

    async fn count(&self, query: &Query) -> Result<u64, ReadError> {
        Reader::count(self, query).await
    }

    async fn entity(&self, key: EntityKey) -> Result<Option<ArkivEntity>, ReadError> {
        Reader::entity(self, key).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::records::KIND_OFFER;

    #[test]
    fn a_query_is_typed_literals_joined_by_and() {
        let lb: Address = "0x411e31d7ebbfd636af234954db5f598cd80a878c"
            .parse()
            .unwrap();
        let listing: EntityKey =
            "0x8863000000000000000000000000000000000000000000000000000000009057"
                .parse()
                .unwrap();
        let query = Query::kind(KIND_OFFER)
            .attr_addr("lb", lb)
            .attr_key("lb_listing", listing)
            .expires_after(1000)
            .expires_by(87_400);
        assert_eq!(
            query.text(),
            "kind = str('rpc.offer') AND v = i32(1) \
             AND lb = addr(0x411e31d7ebbfd636af234954db5f598cd80a878c) \
             AND lb_listing = key(0x8863000000000000000000000000000000000000000000000000000000009057) \
             AND $expiresAt > u64(1000) AND $expiresAt <= u64(87400)"
        );
    }

    #[test]
    fn a_page_from_a_start_key_is_sorted_by_key() {
        let start: EntityKey = "0x8863000000000000000000000000000000000000000000000000000000009057"
            .parse()
            .unwrap();
        assert_eq!(
            Query::live_by_key(1000).key_after(start).text(),
            "$expiresAt > u64(1000) \
             AND $key > key(0x8863000000000000000000000000000000000000000000000000000000009057) \
             ORDER BY $key"
        );
        assert_eq!(
            Query::live_by_key(1000).text(),
            "$expiresAt > u64(1000) ORDER BY $key"
        );
    }

    #[test]
    fn a_quote_in_a_string_literal_is_doubled() {
        assert_eq!(
            Query::kind("it's").attr_str("state", "o'k").text(),
            "kind = str('it''s') AND v = i32(1) AND state = str('o''k')"
        );
    }

    #[test]
    fn the_page_limit_is_the_node_maximum() {
        assert_eq!(PAGE_LIMIT, 100);
    }
}
