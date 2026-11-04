//! The marketplace records, exactly as `docs/ENTITIES.md` specifies them.
//! Every record is one struct: attributes are the fields a query filters
//! by, the payload is JSON with the rest, and a field lives in one place
//! only. Records point at each other by entity key. Encoding and
//! decoding are symmetric, and unknown payload fields are ignored so a
//! newer writer does not break an older reader.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Schema version carried by every record as the `v` attribute.
pub const SCHEMA_VERSION: i32 = 1;

pub const KIND_LB_LISTING: &str = "rpc.lb_listing";
pub const KIND_OFFER: &str = "rpc.offer";
pub const KIND_AGREEMENT: &str = "rpc.agreement";
pub const KIND_COUNTER: &str = "rpc.counter";
pub const KIND_RECEIPT: &str = "rpc.receipt";

pub use alloy_primitives::Address;
/// A 32-byte entity key.
pub type EntityKey = alloy_primitives::B256;
use alloy_primitives::{Bytes, U256};

/// GLM wei, serialized as a decimal string: JSON numbers cannot carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Wei(pub U256);

impl Wei {
    pub const fn new(wei: u128) -> Self {
        Self(U256::from_limbs([wei as u64, (wei >> 64) as u64, 0, 0]))
    }
}

impl Serialize for Wei {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for Wei {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        U256::from_str_radix(&text, 10)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RecordError {
    #[error("attribute {0:?} is missing")]
    MissingAttribute(&'static str),
    #[error("attribute {name:?} has type {found:?}, expected {expected:?}")]
    AttributeType {
        name: &'static str,
        found: String,
        expected: &'static str,
    },
    #[error("payload is not valid JSON for this record: {0}")]
    Payload(String),
    #[error("not a {0} record")]
    NotThisRecord(&'static str),
    #[error("schema version {0}, this code reads {SCHEMA_VERSION}")]
    Version(i32),
}

/// A typed attribute value. The tag names are the SDK's; the JSON shapes
/// differ between the write side (`{ "type", "value" }` with 64-bit
/// numbers as decimal strings) and the read side (a list with numbers as
/// the node encodes them), so both are handled here and nowhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributeValue {
    Str(String),
    I32(i32),
    U64(u64),
    Addr(Address),
    Key(EntityKey),
    /// Never indexed; `0x`-prefixed hex both ways, like the node's.
    Bytes(Vec<u8>),
}

impl AttributeValue {
    fn type_tag(&self) -> &'static str {
        match self {
            Self::Str(_) => "str",
            Self::I32(_) => "i32",
            Self::U64(_) => "u64",
            Self::Addr(_) => "addr",
            Self::Key(_) => "key",
            Self::Bytes(_) => "bytes",
        }
    }

    fn mismatch(&self, name: &'static str, expected: &'static str) -> RecordError {
        RecordError::AttributeType {
            name,
            found: self.type_tag().to_owned(),
            expected,
        }
    }

    /// The write-side shape, for the chain writer's `attributes` map.
    fn to_wire(&self) -> serde_json::Value {
        let value = match self {
            Self::Str(s) => serde_json::Value::String(s.clone()),
            Self::I32(n) => serde_json::Value::from(*n),
            Self::U64(n) => serde_json::Value::String(n.to_string()),
            // `{:#x}` gives lowercase hex; an address's `Display` is the
            // checksummed form, and the record spec (docs/ENTITIES.md)
            // says lowercase.
            Self::Addr(a) => serde_json::Value::String(format!("{a:#x}")),
            Self::Key(k) => serde_json::Value::String(format!("{k:#x}")),
            Self::Bytes(b) => {
                let value = Bytes::copy_from_slice(b).to_string();
                return serde_json::json!({ "type": "bytes", "value": value, "indexed": false });
            }
        };
        serde_json::json!({ "type": self.type_tag(), "value": value })
    }

    /// The read-side shape: one entry of a queried entity's attribute
    /// list. A 64-bit number may arrive as a JSON number, a decimal
    /// string, or a hex quantity; all three are accepted.
    fn from_read(read: &ArkivAttribute) -> Option<Self> {
        let value = &read.value;
        match read.type_tag.as_str() {
            "str" => value.as_str().map(|s| Self::Str(s.to_owned())),
            "i32" => value
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .map(Self::I32),
            "u64" => parse_u64(value).map(Self::U64),
            "addr" => value.as_str().and_then(|s| s.parse().ok()).map(Self::Addr),
            // Written as the SDK's `key`, read back under the node's own
            // name for a 32-byte value.
            "key" | "bytes32" => value.as_str().and_then(|s| s.parse().ok()).map(Self::Key),
            "bytes" => value
                .as_str()
                .and_then(|s| s.parse::<Bytes>().ok())
                .map(|b| Self::Bytes(b.to_vec())),
            _ => None,
        }
    }

    /// The inverse of `from_read`: the entry a query would return for
    /// this value, which carries the write-side value as it is. For the
    /// fakes and tests that play the node.
    pub fn to_read(&self, name: &str) -> ArkivAttribute {
        let type_tag = match self {
            Self::Key(_) => "bytes32",
            other => other.type_tag(),
        };
        ArkivAttribute {
            name: name.to_owned(),
            type_tag: type_tag.to_owned(),
            value: self.to_wire()["value"].clone(),
        }
    }
}

/// A 64-bit number as a JSON number, a decimal string, or a hex quantity.
pub(crate) fn parse_u64(value: &serde_json::Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    let text = value.as_str()?;
    match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The attributes of one record, by name. Serializes to the writer's
/// `{ "name": { "type", "value" } }` shape. A `BTreeMap` so the wire form
/// has one stable key order: the tests compare it to literals, and equal
/// records produce byte-equal request bodies.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attributes(BTreeMap<String, AttributeValue>);

impl Attributes {
    fn new(kind: &str) -> Self {
        let mut map = BTreeMap::new();
        map.insert("kind".to_owned(), AttributeValue::Str(kind.to_owned()));
        map.insert("v".to_owned(), AttributeValue::I32(SCHEMA_VERSION));
        Self(map)
    }

    pub fn with(mut self, name: &str, value: AttributeValue) -> Self {
        self.0.insert(name.to_owned(), value);
        self
    }

    pub fn get(&self, name: &str) -> Option<&AttributeValue> {
        self.0.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &AttributeValue)> {
        self.0.iter().map(|(name, value)| (name.as_str(), value))
    }

    pub fn to_wire(&self) -> serde_json::Value {
        self.0
            .iter()
            .map(|(name, value)| (name.clone(), value.to_wire()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// The attribute list a query returns for these; see
    /// `AttributeValue::to_read`.
    pub fn to_read(&self) -> Vec<ArkivAttribute> {
        self.iter()
            .map(|(name, value)| value.to_read(name))
            .collect()
    }

    /// The named ones of these, for a patch that sets some.
    pub fn keep(&self, names: &[&str]) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(name, _)| names.contains(&name.as_str()))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        )
    }

    /// The record's payload: the `bytes` attribute named `payload`.
    pub fn payload(&self) -> Option<&[u8]> {
        match self.get(PAYLOAD_ATTRIBUTE)? {
            AttributeValue::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    fn present(&self, name: &'static str) -> Result<&AttributeValue, RecordError> {
        self.get(name).ok_or(RecordError::MissingAttribute(name))
    }

    fn str(&self, name: &'static str) -> Result<&str, RecordError> {
        match self.present(name)? {
            AttributeValue::Str(s) => Ok(s),
            other => Err(other.mismatch(name, "str")),
        }
    }

    fn i32(&self, name: &'static str) -> Result<i32, RecordError> {
        match self.present(name)? {
            AttributeValue::I32(n) => Ok(*n),
            other => Err(other.mismatch(name, "i32")),
        }
    }

    fn addr(&self, name: &'static str) -> Result<Address, RecordError> {
        match self.present(name)? {
            AttributeValue::Addr(a) => Ok(*a),
            other => Err(other.mismatch(name, "addr")),
        }
    }

    fn key(&self, name: &'static str) -> Result<EntityKey, RecordError> {
        match self.present(name)? {
            AttributeValue::Key(k) => Ok(*k),
            other => Err(other.mismatch(name, "key")),
        }
    }
}

/// One attribute as `arkiv_query` returns it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ArkivAttribute {
    pub name: String,
    #[serde(rename = "type")]
    pub type_tag: String,
    pub value: serde_json::Value,
}

/// The attribute that carries a record's payload: `bytes`, never
/// indexed, `0x`-prefixed hex on the wire (docs/ENTITIES.md).
pub const PAYLOAD_ATTRIBUTE: &str = "payload";

/// An entity as `arkiv_query` returns it, with the fields every read
/// selects, and as `arkiv_getEntity` returns it, whose other fields
/// are not read. An entity is its attributes; the payload is one of
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ArkivEntity {
    pub key: EntityKey,
    pub creator: Address,
    #[serde(rename = "createdAt", deserialize_with = "deserialize_quantity")]
    pub created_at: u64,
    /// The block of the last write to the entity: its creation, or the
    /// latest patch or extend.
    #[serde(rename = "updatedAt", deserialize_with = "deserialize_quantity")]
    pub updated_at: u64,
    #[serde(rename = "expiresAt", deserialize_with = "deserialize_quantity")]
    pub expires_at: u64,
    /// Absent for an entity without attributes, possibly; such a row must
    /// still parse, and then it is simply not one of our records.
    #[serde(default)]
    pub attributes: Vec<ArkivAttribute>,
}

pub(crate) fn deserialize_quantity<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    parse_u64(&value).ok_or_else(|| serde::de::Error::custom(format!("not a quantity: {value}")))
}

impl ArkivEntity {
    /// The attribute list as a typed map, with entries of unknown type
    /// left out. Named apart from the `attributes` field it is built from.
    pub fn typed_attributes(&self) -> Attributes {
        Attributes(
            self.attributes
                .iter()
                .filter_map(|read| AttributeValue::from_read(read).map(|v| (read.name.clone(), v)))
                .collect(),
        )
    }

    /// Whether this entity is a record of the given kind, at any schema
    /// version.
    pub fn is(&self, kind: &str) -> bool {
        match self.typed_attributes().get("kind") {
            Some(AttributeValue::Str(found)) => found == kind,
            _ => false,
        }
    }

    /// The payload, decoded from its hex. None without one, or with a
    /// value that is not hex; such an entity is not one of our records.
    pub fn payload(&self) -> Option<Bytes> {
        self.typed_attributes()
            .payload()
            .map(Bytes::copy_from_slice)
    }

    fn payload_json<T: DeserializeOwned>(&self) -> Result<T, RecordError> {
        let payload = self
            .payload()
            .ok_or_else(|| RecordError::Payload("no payload attribute".to_owned()))?;
        serde_json::from_slice(&payload).map_err(|e| RecordError::Payload(e.to_string()))
    }
}

/// One of the five records: what it is called on chain, and how it turns
/// into a write and back out of a read.
pub trait Record: Sized {
    const KIND: &'static str;
    /// What the record contributes to a write: its attributes, the
    /// payload among them. The chain writer adds the lifetime.
    fn encode(&self) -> Attributes;
    /// The record's own fields, from an entity already known to be of
    /// this kind and version.
    fn decode_fields(entity: &ArkivEntity) -> Result<Self, RecordError>;

    /// Decodes an entity of this kind at the schema version this code
    /// reads, and refuses any other, each for its own reason: a reader
    /// must not misread a newer record, and the message should say
    /// that it is newer.
    fn decode(entity: &ArkivEntity) -> Result<Self, RecordError> {
        if !entity.is(Self::KIND) {
            return Err(RecordError::NotThisRecord(Self::KIND));
        }
        let version = entity.typed_attributes().i32("v")?;
        if version != SCHEMA_VERSION {
            return Err(RecordError::Version(version));
        }
        Self::decode_fields(entity)
    }
}

/// A record together with what the chain added to it: its key, its
/// creator, the block it was created at and its expiry. What a reader
/// hands out — the record alone says who wrote it or when only through
/// these. The creation block is what "oldest" means: an expiry moves
/// with every refresh, a creation block never does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored<T> {
    pub key: EntityKey,
    pub creator: Address,
    pub created_at: u64,
    pub expires_at: u64,
    pub record: T,
}

impl<T: Record> Stored<T> {
    pub fn decode(entity: &ArkivEntity) -> Result<Self, RecordError> {
        Ok(Self {
            key: entity.key,
            creator: entity.creator,
            created_at: entity.created_at,
            expires_at: entity.expires_at,
            record: T::decode(entity)?,
        })
    }
}

fn encode<T: Serialize>(attributes: Attributes, payload: &T) -> Attributes {
    let payload = serde_json::to_vec(payload).expect("record payloads always serialize");
    attributes.with(PAYLOAD_ATTRIBUTE, AttributeValue::Bytes(payload))
}

// ---------------------------------------------------------------------------
// LB listing

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LbListing {
    pub wei_per_call: Wei,
    pub tunnel_server: String,
    pub max_providers: u32,
    /// Absent in a listing written before the field existed; the LB
    /// patches such a listing at its next start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_calls_per_period: Option<u64>,
}

/// The listing as a log line reads it.
impl std::fmt::Display for LbListing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "rate {} wei/call, tunnel {}, cap {}",
            self.wei_per_call.0, self.tunnel_server, self.max_providers
        )?;
        if let Some(calls) = self.max_calls_per_period {
            write!(f, ", paid up to {calls} calls a period")?;
        }
        Ok(())
    }
}

impl Record for LbListing {
    const KIND: &'static str = KIND_LB_LISTING;

    fn encode(&self) -> Attributes {
        encode(Attributes::new(Self::KIND), self)
    }

    fn decode_fields(entity: &ArkivEntity) -> Result<Self, RecordError> {
        entity.payload_json()
    }
}

// ---------------------------------------------------------------------------
// Offer

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Specs {
    pub chain_id: u64,
    pub head: u64,
    pub el: String,
    pub cl: String,
    pub hw: Hardware,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hardware {
    pub cpus: u32,
    pub mem_gb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OfferPayload {
    specs: Specs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The LB listing the offer answers.
    pub lb_listing: EntityKey,
    pub specs: Specs,
}

impl Record for Offer {
    const KIND: &'static str = KIND_OFFER;

    fn encode(&self) -> Attributes {
        encode(
            Attributes::new(Self::KIND).with("lb_listing", AttributeValue::Key(self.lb_listing)),
            &OfferPayload {
                specs: self.specs.clone(),
            },
        )
    }

    fn decode_fields(entity: &ArkivEntity) -> Result<Self, RecordError> {
        let lb_listing = entity.typed_attributes().key("lb_listing")?;
        let payload: OfferPayload = entity.payload_json()?;
        Ok(Self {
            lb_listing,
            specs: payload.specs,
        })
    }
}

// ---------------------------------------------------------------------------
// Agreement record

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AgreementPayload {
    wei_per_call: Wei,
    remote_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agreement {
    pub provider: Address,
    /// The accepted offer.
    pub offer: EntityKey,
    pub wei_per_call: Wei,
    pub remote_port: u16,
}

impl Record for Agreement {
    const KIND: &'static str = KIND_AGREEMENT;

    fn encode(&self) -> Attributes {
        encode(
            Attributes::new(Self::KIND)
                .with("provider", AttributeValue::Addr(self.provider))
                .with("offer", AttributeValue::Key(self.offer)),
            &AgreementPayload {
                wei_per_call: self.wei_per_call,
                remote_port: self.remote_port,
            },
        )
    }

    fn decode_fields(entity: &ArkivEntity) -> Result<Self, RecordError> {
        let attributes = entity.typed_attributes();
        let payload: AgreementPayload = entity.payload_json()?;
        Ok(Self {
            provider: attributes.addr("provider")?,
            offer: attributes.key("offer")?,
            wei_per_call: payload.wei_per_call,
            remote_port: payload.remote_port,
        })
    }
}

// ---------------------------------------------------------------------------
// Counter record

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterState {
    Open,
    Closed,
}

impl CounterState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CounterPayload {
    count: u64,
    wei_per_call: Wei,
    opened_block: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_block: Option<u64>,
}

/// One agreement's count for one settlement period. An agreement has
/// exactly one open counter record while it lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterRecord {
    pub agreement: EntityKey,
    pub provider: Address,
    pub state: CounterState,
    pub count: u64,
    pub wei_per_call: Wei,
    /// The head when counting for this record started.
    pub opened_block: u64,
    /// The head at the closing flush; absent while open.
    pub closed_block: Option<u64>,
}

impl Record for CounterRecord {
    const KIND: &'static str = KIND_COUNTER;

    fn encode(&self) -> Attributes {
        encode(
            Attributes::new(Self::KIND)
                .with("agreement", AttributeValue::Key(self.agreement))
                .with("provider", AttributeValue::Addr(self.provider))
                .with("state", AttributeValue::Str(self.state.as_str().to_owned())),
            &CounterPayload {
                count: self.count,
                wei_per_call: self.wei_per_call,
                opened_block: self.opened_block,
                closed_block: self.closed_block,
            },
        )
    }

    fn decode_fields(entity: &ArkivEntity) -> Result<Self, RecordError> {
        let attributes = entity.typed_attributes();
        let state = match attributes.str("state")? {
            "open" => CounterState::Open,
            "closed" => CounterState::Closed,
            other => {
                return Err(RecordError::AttributeType {
                    name: "state",
                    found: other.to_owned(),
                    expected: "open or closed",
                });
            }
        };
        let payload: CounterPayload = entity.payload_json()?;
        Ok(Self {
            agreement: attributes.key("agreement")?,
            provider: attributes.addr("provider")?,
            state,
            count: payload.count,
            wei_per_call: payload.wei_per_call,
            opened_block: payload.opened_block,
            closed_block: payload.closed_block,
        })
    }
}

// ---------------------------------------------------------------------------
// Receipt

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payout {
    pub chain_id: u64,
    /// The transfer's transaction hash.
    pub tx: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReceiptPayload {
    agreement: EntityKey,
    count: u64,
    wei_per_call: Wei,
    amount_wei: Wei,
    payout: Payout,
}

/// Settle's record that one counter record was paid, in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The counter record paid.
    pub counter: EntityKey,
    pub provider: Address,
    pub agreement: EntityKey,
    pub count: u64,
    pub wei_per_call: Wei,
    pub amount_wei: Wei,
    pub payout: Payout,
}

impl Record for Receipt {
    const KIND: &'static str = KIND_RECEIPT;

    fn encode(&self) -> Attributes {
        encode(
            Attributes::new(Self::KIND)
                .with("counter", AttributeValue::Key(self.counter))
                .with("provider", AttributeValue::Addr(self.provider)),
            &ReceiptPayload {
                agreement: self.agreement,
                count: self.count,
                wei_per_call: self.wei_per_call,
                amount_wei: self.amount_wei,
                payout: self.payout.clone(),
            },
        )
    }

    fn decode_fields(entity: &ArkivEntity) -> Result<Self, RecordError> {
        let attributes = entity.typed_attributes();
        let payload: ReceiptPayload = entity.payload_json()?;
        Ok(Self {
            counter: attributes.key("counter")?,
            provider: attributes.addr("provider")?,
            agreement: payload.agreement,
            count: payload.count,
            wei_per_call: payload.wei_per_call,
            amount_wei: payload.amount_wei,
            payout: payload.payout,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LB: &str = "0x411e31d7ebbfd636af234954db5f598cd80a878c";
    const PROVIDER: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";
    const KEY: &str = "0x8863000000000000000000000000000000000000000000000000000000009057";
    const OFFER: &str = "0x0ffe000000000000000000000000000000000000000000000000000000000001";

    fn addr(text: &str) -> Address {
        text.parse().expect("test address parses")
    }

    fn key(text: &str) -> EntityKey {
        text.parse().expect("test key parses")
    }

    fn payload_json(encoded: &Attributes) -> serde_json::Value {
        serde_json::from_slice(encoded.payload().expect("a payload")).expect("payloads are JSON")
    }

    /// Builds the entity a read would return for what a write sent.
    fn read_back(encoded: &Attributes) -> ArkivEntity {
        ArkivEntity {
            key: key(KEY),
            creator: addr(LB),
            created_at: 0x191,
            updated_at: 0x191,
            expires_at: 0x92e21,
            attributes: encoded.to_read(),
        }
    }

    #[test]
    fn a_row_as_the_node_sends_it_carries_the_payload_as_an_attribute() {
        // A row from a dev node of the GolemDB line, its payload shortened.
        let entity: ArkivEntity = serde_json::from_value(json!({
            "key": "0xe1d4ab361c0bc9418474a0d4e0700ed5cdb7adcc17fff88737cc15566418f58c",
            "creator": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "createdAt": "0x7a",
            "updatedAt": "0x7c",
            "expiresAt": "0xa93a",
            "attributeSchema": [
                { "name": "kind", "type": "str", "indexed": true },
                { "name": "offer", "type": "bytes32", "indexed": true },
                { "name": "payload", "type": "bytes", "indexed": false },
                { "name": "v", "type": "i32", "indexed": true }
            ],
            "attributes": [
                { "name": "kind", "type": "str", "value": "probe" },
                { "name": "offer", "type": "bytes32", "value": OFFER },
                { "name": "payload", "type": "bytes", "value": "0x7b2276223a317d" },
                { "name": "v", "type": "i32", "value": 1 }
            ]
        }))
        .expect("the node's row parses");
        assert_eq!(entity.created_at, 0x7a);
        assert_eq!(entity.updated_at, 0x7c);
        assert_eq!(&entity.payload().expect("a payload")[..], br#"{"v":1}"#);
        assert!(entity.is("probe"));
        assert_eq!(
            entity.typed_attributes().get("offer"),
            Some(&AttributeValue::Key(key(OFFER))),
            "a key written through the SDK reads back as the node's bytes32"
        );
        assert_eq!(
            entity.typed_attributes().get("payload"),
            Some(&AttributeValue::Bytes(br#"{"v":1}"#.to_vec()))
        );

        let bare: ArkivEntity = serde_json::from_value(json!({
            "key": "0xe1d4ab361c0bc9418474a0d4e0700ed5cdb7adcc17fff88737cc15566418f58c",
            "creator": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "createdAt": "0x7a",
            "updatedAt": "0x7a",
            "expiresAt": "0xa93a"
        }))
        .expect("a row without attributes parses");
        assert!(bare.payload().is_none());
    }

    #[test]
    fn listing_round_trips() {
        let listing = LbListing {
            wei_per_call: Wei::new(1_000_000_000_000_000),
            tunnel_server: "203.0.113.10:7000".to_owned(),
            max_providers: 100,
            max_calls_per_period: Some(10_000_000),
        };
        let encoded = listing.encode();
        let wire = encoded.to_wire();
        assert_eq!(
            wire["kind"],
            json!({ "type": "str", "value": "rpc.lb_listing" })
        );
        assert_eq!(wire["v"], json!({ "type": "i32", "value": 1 }));
        assert_eq!(wire["payload"]["type"], "bytes");
        assert_eq!(
            wire["payload"]["indexed"], false,
            "a payload is never indexed"
        );
        assert_eq!(wire.as_object().unwrap().len(), 3);
        assert_eq!(
            payload_json(&encoded),
            json!({
                "wei_per_call": "1000000000000000",
                "tunnel_server": "203.0.113.10:7000",
                "max_providers": 100,
                "max_calls_per_period": 10_000_000,
            })
        );
        let entity = read_back(&encoded);
        assert!(entity.is(KIND_LB_LISTING));
        assert_eq!(LbListing::decode(&entity).unwrap(), listing);

        // A listing written before the field existed still reads.
        let older = LbListing {
            max_calls_per_period: None,
            ..listing
        };
        assert_eq!(
            payload_json(&older.encode()).get("max_calls_per_period"),
            None,
            "an absent cap is left out, not written as null"
        );
        assert_eq!(
            LbListing::decode(&read_back(&older.encode())).unwrap(),
            older
        );
    }

    #[test]
    fn offer_round_trips() {
        let offer = Offer {
            lb_listing: key(KEY),
            specs: Specs {
                chain_id: 7_738_577,
                head: 123_456,
                el: "arkiv-reth/v0.2.0".to_owned(),
                cl: "lighthouse/v8.2.1".to_owned(),
                hw: Hardware {
                    cpus: 8,
                    mem_gb: 32,
                },
            },
        };
        let encoded = offer.encode();
        assert_eq!(
            encoded.to_wire()["lb_listing"],
            json!({ "type": "key", "value": KEY })
        );
        assert_eq!(
            payload_json(&encoded),
            json!({
                "specs": {
                    "chain_id": 7738577,
                    "head": 123456,
                    "el": "arkiv-reth/v0.2.0",
                    "cl": "lighthouse/v8.2.1",
                    "hw": { "cpus": 8, "mem_gb": 32 },
                }
            })
        );
        let entity = read_back(&encoded);
        assert!(entity.is(KIND_OFFER));
        assert_eq!(Offer::decode(&entity).unwrap(), offer);
    }

    #[test]
    fn agreement_round_trips() {
        let agreement = Agreement {
            provider: addr(PROVIDER),
            offer: key(OFFER),
            wei_per_call: Wei::new(1_000_000_000_000_000),
            remote_port: 20007,
        };
        let encoded = agreement.encode();
        let wire = encoded.to_wire();
        assert_eq!(
            wire["provider"],
            json!({ "type": "addr", "value": PROVIDER })
        );
        assert_eq!(wire["offer"], json!({ "type": "key", "value": OFFER }));
        assert_eq!(
            payload_json(&encoded),
            json!({ "wei_per_call": "1000000000000000", "remote_port": 20007 })
        );
        let entity = read_back(&encoded);
        assert!(entity.is(KIND_AGREEMENT));
        assert_eq!(Agreement::decode(&entity).unwrap(), agreement);
    }

    #[test]
    fn a_stored_record_carries_what_the_chain_added() {
        let agreement = Agreement {
            provider: addr(PROVIDER),
            offer: key(OFFER),
            wei_per_call: Wei::new(5),
            remote_port: 20000,
        };
        let stored = Stored::<Agreement>::decode(&read_back(&agreement.encode())).unwrap();
        assert_eq!(
            stored,
            Stored {
                key: key(KEY),
                creator: addr(LB),
                created_at: 0x191,
                expires_at: 0x92e21,
                record: agreement,
            }
        );
    }

    #[test]
    fn a_counter_record_round_trips_open_and_closed() {
        let open = CounterRecord {
            agreement: key(KEY),
            provider: addr(PROVIDER),
            state: CounterState::Open,
            count: 48_213,
            wei_per_call: Wei::new(1_000_000_000_000_000),
            opened_block: 1_204_000,
            closed_block: None,
        };
        let encoded = open.encode();
        let wire = encoded.to_wire();
        assert_eq!(wire["agreement"], json!({ "type": "key", "value": KEY }));
        assert_eq!(
            wire["provider"],
            json!({ "type": "addr", "value": PROVIDER })
        );
        assert_eq!(wire["state"], json!({ "type": "str", "value": "open" }));
        assert_eq!(
            payload_json(&encoded),
            json!({
                "count": 48213,
                "wei_per_call": "1000000000000000",
                "opened_block": 1204000,
            }),
            "closed_block is absent while open"
        );
        let entity = read_back(&encoded);
        assert!(entity.is(KIND_COUNTER));
        assert_eq!(CounterRecord::decode(&entity).unwrap(), open);

        let closed = CounterRecord {
            state: CounterState::Closed,
            count: 96_426,
            closed_block: Some(1_506_400),
            ..open
        };
        let encoded = closed.encode();
        assert_eq!(
            encoded.to_wire()["state"],
            json!({ "type": "str", "value": "closed" })
        );
        assert_eq!(
            payload_json(&encoded),
            json!({
                "count": 96426,
                "wei_per_call": "1000000000000000",
                "opened_block": 1204000,
                "closed_block": 1506400,
            })
        );
        assert_eq!(CounterRecord::decode(&read_back(&encoded)).unwrap(), closed);
    }

    #[test]
    fn an_unknown_counter_state_is_an_error() {
        let encoded = CounterRecord {
            agreement: key(KEY),
            provider: addr(PROVIDER),
            state: CounterState::Open,
            count: 1,
            wei_per_call: Wei::new(1),
            opened_block: 1,
            closed_block: None,
        }
        .encode();
        let encoded = encoded.with("state", AttributeValue::Str("paid".to_owned()));
        assert_eq!(
            CounterRecord::decode(&read_back(&encoded)),
            Err(RecordError::AttributeType {
                name: "state",
                found: "paid".to_owned(),
                expected: "open or closed",
            })
        );
    }

    #[test]
    fn receipt_round_trips() {
        let tx = "0x925d000000000000000000000000000000000000000000000000000000000033c7";
        let receipt = Receipt {
            counter: key(KEY),
            provider: addr(PROVIDER),
            agreement: key(OFFER),
            count: 48_213,
            wei_per_call: Wei::new(1_000_000_000_000_000),
            amount_wei: Wei::new(48_213_000_000_000_000_000),
            payout: Payout {
                chain_id: 560_048,
                tx: tx.to_owned(),
            },
        };
        let encoded = receipt.encode();
        let wire = encoded.to_wire();
        assert_eq!(wire["counter"], json!({ "type": "key", "value": KEY }));
        assert_eq!(
            wire["provider"],
            json!({ "type": "addr", "value": PROVIDER })
        );
        assert!(wire.get("agreement").is_none(), "the agreement is payload");
        assert_eq!(
            payload_json(&encoded),
            json!({
                "agreement": OFFER,
                "count": 48213,
                "wei_per_call": "1000000000000000",
                "amount_wei": "48213000000000000000",
                "payout": { "chain_id": 560048, "tx": tx },
            })
        );
        let entity = read_back(&encoded);
        assert!(entity.is(KIND_RECEIPT));
        assert_eq!(Receipt::decode(&entity).unwrap(), receipt);
    }

    #[test]
    fn unknown_payload_fields_are_ignored() {
        let encoded = Agreement {
            provider: addr(PROVIDER),
            offer: key(OFFER),
            wei_per_call: Wei::new(5),
            remote_port: 20000,
        }
        .encode();
        let encoded = encoded.with(
            PAYLOAD_ATTRIBUTE,
            AttributeValue::Bytes(
                br#"{"wei_per_call":"5","remote_port":20000,"added_later":true}"#.to_vec(),
            ),
        );
        assert!(Agreement::decode(&read_back(&encoded)).is_ok());
    }

    #[test]
    fn another_kind_is_not_this_record() {
        let entity = read_back(
            &LbListing {
                wei_per_call: Wei::new(1),
                tunnel_server: "h:1".to_owned(),
                max_providers: 1,
                max_calls_per_period: None,
            }
            .encode(),
        );
        assert!(!entity.is(KIND_OFFER));
        assert_eq!(
            Offer::decode(&entity),
            Err(RecordError::NotThisRecord(KIND_OFFER))
        );
    }

    #[test]
    fn another_schema_version_is_refused_by_name() {
        let encoded = LbListing {
            wei_per_call: Wei::new(1),
            tunnel_server: "h:1".to_owned(),
            max_providers: 1,
            max_calls_per_period: None,
        }
        .encode();
        let newer = read_back(&encoded.clone().with("v", AttributeValue::I32(2)));
        assert!(newer.is(KIND_LB_LISTING), "the kind is right");
        let error = Stored::<LbListing>::decode(&newer).unwrap_err();
        assert_eq!(error, RecordError::Version(2));
        assert_eq!(error.to_string(), "schema version 2, this code reads 1");

        let mut unversioned = encoded;
        unversioned.0.remove("v");
        assert_eq!(
            LbListing::decode(&read_back(&unversioned)),
            Err(RecordError::MissingAttribute("v"))
        );
    }

    #[test]
    fn a_missing_attribute_is_an_error() {
        let mut encoded = Agreement {
            provider: addr(PROVIDER),
            offer: key(OFFER),
            wei_per_call: Wei::new(5),
            remote_port: 20000,
        }
        .encode();
        encoded.0.remove("provider");
        assert_eq!(
            Agreement::decode(&read_back(&encoded)),
            Err(RecordError::MissingAttribute("provider"))
        );
    }

    #[test]
    fn an_attribute_of_the_wrong_type_is_an_error() {
        let encoded = Agreement {
            provider: addr(PROVIDER),
            offer: key(OFFER),
            wei_per_call: Wei::new(5),
            remote_port: 20000,
        }
        .encode();
        // The provider written as a string, where the record needs an address.
        let encoded = encoded.with("provider", AttributeValue::Str(PROVIDER.to_owned()));
        assert_eq!(
            Agreement::decode(&read_back(&encoded)),
            Err(RecordError::AttributeType {
                name: "provider",
                found: "str".to_owned(),
                expected: "addr",
            })
        );
    }

    #[test]
    fn sixty_four_bit_attributes_read_in_every_encoding() {
        for value in [
            json!(1789000000u64),
            json!("1789000000"),
            json!("0x6aa1f940"),
        ] {
            let read = ArkivAttribute {
                name: "period".to_owned(),
                type_tag: "u64".to_owned(),
                value,
            };
            assert_eq!(
                AttributeValue::from_read(&read),
                Some(AttributeValue::U64(1_789_000_000))
            );
        }
    }

    #[test]
    fn addresses_and_keys_encode_as_lowercase_hex() {
        let mixed: Address = "0x411E31d7eBbfd636Af234954db5f598Cd80a878C"
            .parse()
            .unwrap();
        assert_eq!(
            AttributeValue::Addr(mixed).to_wire()["value"],
            json!("0x411e31d7ebbfd636af234954db5f598cd80a878c")
        );
        let mixed_key = key("0xABCDEF0000000000000000000000000000000000000000000000000000abcdef");
        assert_eq!(
            AttributeValue::Key(mixed_key).to_wire()["value"],
            json!("0xabcdef0000000000000000000000000000000000000000000000000000abcdef")
        );
        assert!("0x1234".parse::<Address>().is_err());
        assert!(LB.parse::<EntityKey>().is_err());
    }

    #[test]
    fn wei_is_a_decimal_string() {
        assert_eq!(
            serde_json::to_string(&Wei::new(u128::MAX)).unwrap(),
            format!("\"{}\"", u128::MAX)
        );
        assert!(serde_json::from_str::<Wei>("1000").is_err());
        assert!(serde_json::from_str::<Wei>("\"0x3e8\"").is_err());
        assert_eq!(
            serde_json::from_str::<Wei>("\"1000\"").unwrap(),
            Wei::new(1000)
        );
    }
}
