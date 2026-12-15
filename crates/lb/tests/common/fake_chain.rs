//! An in-memory chain behind the two chain traits: what the LB reads
//! and writes, without a node or a sidecar. The head is a number the
//! test moves; nothing advances on its own. Lifetimes turn into blocks
//! the way the sidecar does it, at two seconds per block. Writes land
//! at once, keys and transaction hashes are counters, and a query is
//! evaluated from its typed conditions.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy_primitives::{B256, U256};
use lb::chain::{
    ChainReader, ChainWriter,
    reader::{BlockAt, BlockFields, Condition, PAGE_LIMIT, Page, Query, ReadError},
    records::{Address, ArkivEntity, Attributes, EntityKey},
    writer::{
        Batch, BatchResult, Create, Created, Delete, ErrorLink, Expiry, Extend, Extended, Identity,
        Operation, Patch, WriteError, Written,
    },
};

#[derive(Clone)]
pub struct FakeChain(Arc<Mutex<State>>);

/// How far the fake's finalized block trails its head, as the dev
/// node's does.
pub const FINALITY_LAG: u64 = 64;

struct State {
    head: u64,
    address: Address,
    chain_id: u64,
    balance: U256,
    next_key: u64,
    next_tx: u64,
    /// In creation order, which is the order a query returns.
    entities: Vec<Entity>,
    transactions: Vec<Transaction>,
    /// `Some(0)`: every call on the sidecar side fails. `Some(n)`: it
    /// fails after `n` more writes. `None`: the sidecar is up.
    sidecar_down_after: Option<usize>,
    /// The message the sidecar fails with.
    sidecar_down_message: Option<String>,
    /// When set, every read fails with this message.
    reference_down: Option<String>,
    /// When set, only queries and entity reads fail with this message;
    /// the head and the blocks still answer.
    queries_down: Option<String>,
    /// When set, the next write lands but is answered as unresolved,
    /// the sidecar's 504: the caller never learns it landed.
    unresolved_next: bool,
    /// A batch with more operations than this is refused as too large,
    /// the way the node refuses a transaction over its size cap.
    operation_limit: usize,
    /// The head every entity read was answered at, in order: the
    /// entity reads a round pays for.
    entity_reads_at: Vec<u64>,
    /// The queries from a start key: one for every read of the page
    /// of keys, which reads again from the lowest key when few follow
    /// its start.
    page_reads: u64,
    /// Whether new entities get keys spread over the key space, as a
    /// node's hashes are, and not the small numbers that read well in
    /// a test.
    spread_keys: bool,
    /// How long a query takes to answer.
    query_wait: Duration,
}

/// A stored entity, as a test sees it.
#[derive(Debug, Clone)]
pub struct Entity {
    pub key: EntityKey,
    pub creator: Address,
    /// The head when it was written, like the node's creation block.
    pub created_at: u64,
    /// The head at its last write: its creation, patch or extend.
    pub updated_at: u64,
    pub expires_at: u64,
    pub attributes: Attributes,
}

/// One write, as the fake landed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transaction {
    Create(EntityKey),
    Patch(EntityKey),
    Delete(EntityKey),
    Extend(EntityKey),
    Batch(BatchLog),
}

/// What one batch did, by kind, in operation order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchLog {
    pub created: Vec<EntityKey>,
    pub patched: Vec<EntityKey>,
    pub deleted: Vec<EntityKey>,
    pub extended: Vec<EntityKey>,
}

const SECONDS_PER_BLOCK: u64 = 2;

/// A lifetime in blocks, as the chain stores it.
pub fn blocks(seconds: u64) -> u64 {
    seconds / SECONDS_PER_BLOCK
}

impl FakeChain {
    /// A chain at head 1 whose writer signs as `address`, holding one GLM.
    pub fn new(address: Address, chain_id: u64) -> Self {
        Self(Arc::new(Mutex::new(State {
            head: 1,
            address,
            chain_id,
            balance: U256::from(1_000_000_000_000_000_000u64),
            next_key: 1,
            next_tx: 1,
            entities: Vec::new(),
            transactions: Vec::new(),
            sidecar_down_after: None,
            sidecar_down_message: None,
            reference_down: None,
            queries_down: None,
            unresolved_next: false,
            operation_limit: usize::MAX,
            entity_reads_at: Vec::new(),
            page_reads: 0,
            spread_keys: false,
            query_wait: Duration::ZERO,
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn head(&self) -> u64 {
        self.state().head
    }

    pub fn chain_id(&self) -> u64 {
        self.state().chain_id
    }

    /// Moves the head forward. Records whose expiry it passes vanish
    /// from reads, the way they do on the node.
    pub fn advance(&self, blocks: u64) {
        self.state().head += blocks;
    }

    /// Moves the head past the finality margin, so everything written
    /// so far exists at the finalized height, where the integrity
    /// checks read.
    pub fn finalize(&self) {
        self.advance(FINALITY_LAG);
    }

    /// Moves the head until the entity has expired at the finalized
    /// height too, so no read of the integrity checks finds it.
    pub fn outlive(&self, key: EntityKey) {
        let expires_at = self.entity(key).expect("stored").expires_at;
        let mut state = self.state();
        state.head = state.head.max(expires_at + 1 + FINALITY_LAG);
    }

    pub fn set_balance(&self, balance: U256) {
        self.state().balance = balance;
    }

    /// The number of operations over which a batch is refused as too
    /// large. Unlimited by default; a test sets it to exercise the split.
    pub fn set_operation_limit(&self, operations: usize) {
        self.state().operation_limit = operations;
    }

    /// A record written by someone else, for example a provider's offer.
    pub fn write_as(&self, creator: Address, record: Attributes, expires: Expiry) -> EntityKey {
        let mut state = self.state();
        let expires_at = state.expires_at(expires);
        state.insert(creator, record, expires_at)
    }

    /// The entity as stored, expired or not; `None` once deleted.
    pub fn entity(&self, key: EntityKey) -> Option<Entity> {
        self.state()
            .entities
            .iter()
            .find(|entity| entity.key == key)
            .cloned()
    }

    /// Every entity stored, expired ones included.
    pub fn entities(&self) -> Vec<Entity> {
        self.state().entities.clone()
    }

    pub fn transactions(&self) -> Vec<Transaction> {
        self.state().transactions.clone()
    }

    /// The head every entity read was answered at so far.
    pub fn entity_reads_at(&self) -> Vec<u64> {
        self.state().entity_reads_at.clone()
    }

    /// How many times the page of keys was read so far.
    pub fn page_reads(&self) -> u64 {
        self.state().page_reads
    }

    /// Every write and the identity fail with this message, until `heal`.
    pub fn fail_sidecar(&self, message: &str) {
        self.fail_sidecar_after(0, message);
    }

    /// Every read fails with this message, until `heal`.
    pub fn fail_reference(&self, message: &str) {
        self.state().reference_down = Some(message.to_owned());
    }

    /// Queries and entity reads fail with this message while the head
    /// and the blocks still answer, until `heal`.
    pub fn fail_queries(&self, message: &str) {
        self.state().queries_down = Some(message.to_owned());
    }

    /// Entities written from now on get keys spread over the key
    /// space.
    pub fn spread_keys(&self) {
        self.state().spread_keys = true;
    }

    /// Every query takes this long to answer, so queries sent together
    /// are in flight together.
    pub fn slow_queries(&self, wait: Duration) {
        self.state().query_wait = wait;
    }

    /// The next write lands, but its answer is a 504: the write is
    /// unresolved from the caller's side.
    pub fn unresolved_next(&self) {
        self.state().unresolved_next = true;
    }

    /// The sidecar goes down after this many more writes land.
    pub fn fail_sidecar_after(&self, writes: usize, message: &str) {
        let mut state = self.state();
        state.sidecar_down_after = Some(writes);
        state.sidecar_down_message = Some(message.to_owned());
    }

    pub fn heal(&self) {
        let mut state = self.state();
        state.sidecar_down_after = None;
        state.sidecar_down_message = None;
        state.reference_down = None;
        state.queries_down = None;
        state.unresolved_next = false;
    }
}

impl State {
    fn expires_at(&self, expires: Expiry) -> u64 {
        match expires {
            Expiry::Seconds(seconds) => self.head + blocks(seconds),
        }
    }

    fn insert(&mut self, creator: Address, attributes: Attributes, expires_at: u64) -> EntityKey {
        let number = B256::from(U256::from(self.next_key));
        let key = if self.spread_keys {
            alloy_primitives::keccak256(number)
        } else {
            number
        };
        self.next_key += 1;
        self.entities.push(Entity {
            key,
            creator,
            created_at: self.head,
            updated_at: self.head,
            expires_at,
            attributes,
        });
        key
    }

    fn transaction(&mut self, transaction: Transaction) -> String {
        let hash = format!("{:#x}", B256::from(U256::from(self.next_tx)));
        self.next_tx += 1;
        self.transactions.push(transaction);
        if let Some(left) = &mut self.sidecar_down_after {
            *left = left.saturating_sub(1);
        }
        hash
    }

    /// A landed write's answer, or a 504 when the test asked for one.
    fn answer<T>(&mut self, tx_hash: String, value: T) -> Result<T, WriteError> {
        if std::mem::take(&mut self.unresolved_next) {
            return Err(WriteError::Unresolved {
                tx_hash,
                errors: vec![ErrorLink {
                    name: "WaitForTransactionReceiptTimeoutError".to_owned(),
                    message: "timed out".to_owned(),
                    details: None,
                }],
            });
        }
        Ok(value)
    }

    fn sidecar(&self) -> Result<(), WriteError> {
        match self.sidecar_down_after {
            Some(0) => Err(WriteError::Failed(vec![ErrorLink {
                name: "FakeChain".to_owned(),
                message: self.sidecar_down_message.clone().unwrap_or_default(),
                details: None,
            }])),
            _ => Ok(()),
        }
    }

    fn reference(&self) -> Result<(), ReadError> {
        match &self.reference_down {
            Some(message) => Err(ReadError::Rpc {
                code: -32000,
                message: message.clone(),
            }),
            None => Ok(()),
        }
    }

    /// The entity a write names, for the write: an expired one is gone
    /// from the chain, so a write to it fails like one to a key that
    /// never existed.
    fn position(&self, key: EntityKey) -> Result<usize, WriteError> {
        self.entities
            .iter()
            .position(|entity| entity.key == key && entity.expires_at > self.head)
            .ok_or_else(|| {
                WriteError::Failed(vec![ErrorLink {
                    name: "FakeChain".to_owned(),
                    message: format!("no entity {key:#x}"),
                    details: None,
                }])
            })
    }

    /// The entity an extend names, unless the extend would move its
    /// expiry earlier, which the chain refuses. The chain refuses the
    /// same expiry too; here it passes, because a write on this fake
    /// does not move the head, where a real one lands in a later block
    /// and so asks for a later expiry than the write before it.
    fn extendable(&self, extend: &Extend) -> Result<usize, WriteError> {
        let index = self.position(extend.entity_key)?;
        let current = self.entities[index].expires_at;
        let asked = self.expires_at(extend.expiration);
        if asked < current {
            return Err(WriteError::Failed(vec![ErrorLink {
                name: "FakeChain".to_owned(),
                message: format!(
                    "the extend of {:#x} to block {asked} would move its expiry, {current}, earlier",
                    extend.entity_key
                ),
                details: None,
            }]));
        }
        Ok(index)
    }

    /// The rows a query returns: alive at the block it is answered at,
    /// the head unless pinned, and matching every condition. Nothing
    /// else is versioned by block: a pinned read sees the store as it
    /// is, which holds as long as a test does not patch mid-read.
    fn matching(&self, query: &Query) -> Vec<ArkivEntity> {
        let at = query.at_block.unwrap_or(self.head);
        let mut matching: Vec<ArkivEntity> = self
            .entities
            .iter()
            .filter(|entity| entity.expires_at > at)
            .filter(|entity| {
                query
                    .conditions
                    .iter()
                    .all(|condition| entity.matches(condition))
            })
            .map(Entity::as_arkiv_entity)
            .collect();
        if query.by_key {
            matching.sort_by_key(|entity| entity.key);
        }
        matching
    }
}

impl Entity {
    fn apply(&mut self, patch: &Patch, head: u64) {
        let mut attributes = self.attributes.clone();
        for (name, value) in patch.set.iter() {
            attributes = attributes.with(name, value.clone());
        }
        self.attributes = attributes;
        self.updated_at = head;
    }

    fn matches(&self, condition: &Condition) -> bool {
        match condition {
            Condition::Key(key) => self.key == *key,
            Condition::KeyAfter(key) => self.key > *key,
            Condition::Creator(creator) => self.creator == *creator,
            Condition::Attribute(name, value) => self.attributes.get(name) == Some(value),
            Condition::ExpiresAfter(head) => self.expires_at > *head,
            Condition::ExpiresBy(block) => self.expires_at <= *block,
        }
    }

    /// The entity the way a query returns it: attributes as the node's
    /// list.
    pub fn as_arkiv_entity(&self) -> ArkivEntity {
        ArkivEntity {
            key: self.key,
            creator: self.creator,
            created_at: self.created_at,
            updated_at: self.updated_at,
            expires_at: self.expires_at,
            attributes: self.attributes.to_read(),
        }
    }
}

impl ChainReader for FakeChain {
    async fn block_number(&self) -> Result<u64, ReadError> {
        let state = self.state();
        state.reference()?;
        Ok(state.head)
    }

    async fn balance(&self, account: Address) -> Result<U256, ReadError> {
        let state = self.state();
        state.reference()?;
        Ok(if account == state.address {
            state.balance
        } else {
            U256::ZERO
        })
    }

    async fn query(&self, query: &Query) -> Result<Page, ReadError> {
        let wait = self.state().query_wait;
        tokio::time::sleep(wait).await;
        let mut state = self.state();
        state.reference()?;
        if let Some(message) = &state.queries_down {
            return Err(ReadError::Rpc {
                code: -32000,
                message: message.clone(),
            });
        }
        let from_a_start_key = query
            .conditions
            .iter()
            .any(|condition| matches!(condition, Condition::KeyAfter(_)));
        if from_a_start_key {
            state.page_reads += 1;
        }
        let mut entities = state.matching(query);
        let more = entities.len() as u64 > PAGE_LIMIT;
        entities.truncate(PAGE_LIMIT as usize);
        Ok(Page {
            entities,
            more,
            block: query.at_block.unwrap_or(state.head),
        })
    }

    async fn entity(&self, key: EntityKey) -> Result<Option<ArkivEntity>, ReadError> {
        let mut state = self.state();
        state.reference()?;
        if let Some(message) = &state.queries_down {
            return Err(ReadError::Rpc {
                code: -32000,
                message: message.clone(),
            });
        }
        let head = state.head;
        state.entity_reads_at.push(head);
        Ok(state
            .entities
            .iter()
            .find(|entity| entity.key == key && entity.expires_at > head)
            .map(Entity::as_arkiv_entity))
    }

    /// A block per height, made up from the height and the chain id so
    /// every fake on one chain holds the same block, with no
    /// transactions. Finalized trails the head by a fixed margin, as the
    /// dev node's does. `None` above the head.
    async fn block(&self, at: BlockAt) -> Result<Option<BlockFields>, ReadError> {
        let state = self.state();
        state.reference()?;
        let number = match at {
            BlockAt::Finalized => state.head.saturating_sub(FINALITY_LAG),
            BlockAt::Number(number) if number > state.head => return Ok(None),
            BlockAt::Number(number) => number,
        };
        let seal = |tag: &str, n: u64| -> B256 {
            let mut bytes = Vec::with_capacity(32);
            bytes.extend_from_slice(tag.as_bytes());
            bytes.extend_from_slice(&n.to_be_bytes());
            bytes.extend_from_slice(&state.chain_id.to_be_bytes());
            alloy_primitives::keccak256(bytes)
        };
        Ok(Some(BlockFields {
            number,
            hash: seal("hash", number),
            parent_hash: seal("hash", number.saturating_sub(1)),
            state_root: seal("state", number),
            transactions_root: seal("txs", number),
            receipts_root: seal("receipts", number),
            transactions: Vec::new(),
        }))
    }

    async fn count(&self, query: &Query) -> Result<u64, ReadError> {
        let state = self.state();
        state.reference()?;
        Ok(state.matching(query).len() as u64)
    }
}

impl ChainWriter for FakeChain {
    async fn identity(&self) -> Result<Identity, WriteError> {
        let state = self.state();
        state.sidecar()?;
        Ok(Identity {
            address: state.address,
            chain_id: state.chain_id,
        })
    }

    async fn create(&self, create: &Create) -> Result<Created, WriteError> {
        let mut state = self.state();
        state.sidecar()?;
        let creator = state.address;
        let expires_at = state.expires_at(create.expiration());
        let entity_key = state.insert(creator, create.attributes().clone(), expires_at);
        let tx_hash = state.transaction(Transaction::Create(entity_key));
        state.answer(
            tx_hash.clone(),
            Created {
                entity_key,
                tx_hash,
                expires_at,
            },
        )
    }

    async fn patch(&self, patch: &Patch) -> Result<Written, WriteError> {
        let mut state = self.state();
        state.sidecar()?;
        let index = state.position(patch.entity_key)?;
        let head = state.head;
        state.entities[index].apply(patch, head);
        let tx_hash = state.transaction(Transaction::Patch(patch.entity_key));
        Ok(Written {
            entity_key: patch.entity_key,
            tx_hash,
        })
    }

    async fn delete(&self, delete: &Delete) -> Result<Written, WriteError> {
        let mut state = self.state();
        state.sidecar()?;
        let index = state.position(delete.entity_key)?;
        state.entities.remove(index);
        let tx_hash = state.transaction(Transaction::Delete(delete.entity_key));
        Ok(Written {
            entity_key: delete.entity_key,
            tx_hash,
        })
    }

    async fn extend(&self, extend: &Extend) -> Result<Extended, WriteError> {
        let mut state = self.state();
        state.sidecar()?;
        let index = state.extendable(extend)?;
        let expires_at = state.expires_at(extend.expiration);
        state.entities[index].expires_at = expires_at;
        state.entities[index].updated_at = state.head;
        let tx_hash = state.transaction(Transaction::Extend(extend.entity_key));
        Ok(Extended {
            entity_key: extend.entity_key,
            tx_hash,
            expires_at,
        })
    }

    /// One transaction: every operation lands or none does. The keys
    /// are checked before anything changes, and a batch over the
    /// operation limit is refused before that, the way the node refuses
    /// a transaction over its size.
    async fn execute_batch(&self, batch: &Batch) -> Result<BatchResult, WriteError> {
        let mut state = self.state();
        state.sidecar()?;
        let operations = batch.operations();
        if operations.len() > state.operation_limit {
            return Err(WriteError::TooLarge(vec![ErrorLink {
                name: "FakeChain".to_owned(),
                message: "Missing or invalid parameters.".to_owned(),
                details: Some(format!(
                    "oversized data: {} operations, limit {}",
                    operations.len(),
                    state.operation_limit
                )),
            }]));
        }
        // Every entity a patch, delete or extend names must exist before
        // anything is applied, and every extend must move its expiry
        // later, so one refused operation fails the batch whole.
        for operation in operations {
            let key = match operation {
                Operation::Create(_) => continue,
                Operation::Patch(patch) => patch.entity_key,
                Operation::Delete(delete) => delete.entity_key,
                Operation::Extend(extend) => {
                    state.extendable(extend)?;
                    continue;
                }
            };
            state.position(key)?;
        }
        let mut log = BatchLog::default();
        for operation in operations {
            match operation {
                Operation::Create(create) => {
                    let creator = state.address;
                    let expires_at = state.expires_at(create.expiration());
                    let key = state.insert(creator, create.attributes().clone(), expires_at);
                    log.created.push(key);
                }
                Operation::Patch(patch) => {
                    let index = state.position(patch.entity_key)?;
                    let head = state.head;
                    state.entities[index].apply(patch, head);
                    log.patched.push(patch.entity_key);
                }
                Operation::Delete(delete) => {
                    let index = state.position(delete.entity_key)?;
                    state.entities.remove(index);
                    log.deleted.push(delete.entity_key);
                }
                Operation::Extend(extend) => {
                    let index = state.position(extend.entity_key)?;
                    let expires_at = state.expires_at(extend.expiration);
                    state.entities[index].expires_at = expires_at;
                    state.entities[index].updated_at = state.head;
                    log.extended.push(extend.entity_key);
                }
            }
        }
        let result = BatchResult {
            tx_hash: String::new(),
            created_entities: log.created.clone(),
            patched_entities: log.patched.clone(),
            deleted_entities: log.deleted.clone(),
            extended_entities: log.extended.clone(),
        };
        let tx_hash = state.transaction(Transaction::Batch(log));
        state.answer(tx_hash.clone(), BatchResult { tx_hash, ..result })
    }
}
