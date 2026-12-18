# Marketplace records — the entity contract

**Scope:** every Arkiv entity that the community load balancer, the
provider tooling, and the settle CLI write or read, field by field.
Three codebases encode records exactly as described here: the LB in
Rust, the provider tooling and the settle CLI in TypeScript. They share
no library. A test rig writes records from one side and parses them on
the other, and checks both against this page. The reasoning behind the
records is in [MARKETPLACE.md](MARKETPLACE.md).

## Rules for every record

- **Indexed attributes hold only the fields that queries filter by.**
  All other data is in the payload: JSON, carried in a `bytes`
  attribute named `payload`. The node never indexes a `bytes`
  attribute, and the payload has no fixed structure; the whole entity
  is at most 128 KiB, an indexed string value at most 128 bytes, and
  each attribute costs gas. On the wire the payload is `0x`-prefixed
  hex, like any `bytes` value. (The node's own entity payload and
  content type of the earlier line are gone: an entity is attributes
  and nothing else.)
- **A field lives in exactly one place**, as an indexed attribute or in
  the payload, never both. A record's fields are the union of the two.
  A reader selects the attributes and gets the payload with them, so a
  copy would add nothing except the question of which copy wins.
- **Every record has `kind`, `v` and `payload`.** `kind` is a string
  that starts with `rpc.`. One query, `kind STARTSWITH "rpc."`, returns every record
  of this system, and the names cannot collide with another
  application's records on a shared network. `v` is the schema version,
  an `i32`, currently `1`. A reader skips records with a `v` it does not
  know.
- **The writer's identity is the entity's creator**, never an attribute.
  The chain sets the creator and nobody can change it, so every trusted
  read filters on it. A record stores another party's address only when
  a query needs it.
- **Records point at each other by entity key.** An offer points at the
  LB listing it answers, an agreement record at its offer, a counter
  record at its agreement record, a receipt at the counter record it
  pays. Each pointer is a `key` attribute (written as the SDK's `key`,
  read back under the node's name for a 32-byte value, `bytes32`), so
  the chain can be walked in both directions. A pointer finds a record; only the creator makes it
  trusted. A pointer can be followed only while its target lives. So
  each record copies the fields it still needs after its target has
  expired.
- **Names are lowercase `snake_case`.** Attribute names are
  case-sensitive on Arkiv. A query with the wrong case matches nothing
  and reports no error.
- **Keys are random.** Records are found by their attributes. The
  agreement id is the key that the write returned.
- **The rate is one number, `wei_per_call`**: GLM wei owed per completed
  request, written as a decimal string. Owed = count × wei_per_call,
  computed with bigint arithmetic on both sides.
- **Every time in a record is a block number** of the chain the records
  live on. Entity expiry is already a block number. The counter record
  adds two: the blocks its count starts and ends at. No record carries
  unix seconds.
- **Addresses** are `0x`-prefixed lowercase hex. **Entity keys** are
  `0x`-prefixed 32-byte hex.
- **Writers declare the record's attributes as a schema with no name.**
  The node sees attributes with a type and an indexed flag; a named
  schema would tag the entity with an `arkiv.schema` attribute, which
  no record carries. Every attribute named under a record below is
  indexed; `payload` is not.

## Who writes what

| Record | `kind` | Writer | Reader |
|---|---|---|---|
| LB listing | `rpc.lb_listing` | the LB | provider tooling |
| Offer | `rpc.offer` | provider tooling | the LB |
| Agreement record | `rpc.agreement` | the LB | provider tooling, the LB after a restart |
| Counter record | `rpc.counter` | the LB | settle, provider tooling, the LB after a restart |
| Receipt | `rpc.receipt` | settle | provider tooling, settle |

## LB listing

The LB's advertisement. The LB writes it once at deployment and updates
it at a restart when the configuration changed. Each LB has exactly one
live listing.

Attributes: `kind = "rpc.lb_listing"`, `v`.

Payload:

```json
{
  "wei_per_call": "1000000000000000",
  "tunnel_server": "203.0.113.10:7000",
  "max_providers": 100,
  "max_calls_per_period": 10000000
}
```

- `tunnel_server` is the address that every provider's tunnel client
  connects to. It is the same for all providers.
- `max_providers` is the number of agreement slots. Tooling can show
  "N of M slots taken" by counting the LB's live agreement records.
- `max_calls_per_period` is the most requests one agreement is paid
  for in one settlement period; a counter record never carries more.
  A listing written before the field existed has none; the LB adds it
  at its next start. A reader treats a missing value as unknown, not
  as no cap.

Lifetime: 30 days, extended by the LB's hourly refresh. A listing that
exists belongs to an LB that has run within the last month.

Query: `$creator == LB_ADDRESS AND kind == "rpc.lb_listing"`. The LB
address is shipped with the provider tooling. A provider never learns
the LB address from a listing.

## Offer

A provider's request to join, answering one LB listing.

Attributes: `kind = "rpc.offer"`, `lb_listing` (`key`, the listing it
answers), `v`.

Payload:

```json
{
  "specs": {
    "chain_id": 7738577,
    "head": 123456,
    "el": "arkiv-reth/v0.2.0",
    "cl": "lighthouse/v8.2.1",
    "hw": { "cpus": 8, "mem_gb": 32 }
  }
}
```

The tooling fills `specs` from the node itself. The operator types
nothing. The LB stores and logs the specs and acts on one field: it
skips an offer whose `chain_id` differs from its own. The rest,
`head` included, is information for the operator. The hardware fields
are self-reported and not checked; the probes decide whether a node
serves the chain it should. `mem_gb` is the machine's memory in whole
GiB as the kernel maps it, the installed size less the firmware's
share. An offer has no rate. The LB sets the
price in its listing, and a provider that does not accept it does not
post an offer.

The provider is the offer's creator. Lifetime: one day. An unanswered
offer expires on its own; to try again, the provider posts a new offer.
An offer is bound to one listing key: if the LB's listing is ever
replaced, offers against the old one are not found.

Query, by the LB: `kind == "rpc.offer" AND lb_listing == MY_LISTING_KEY
AND $expiresAt > head`. By the tooling: `$creator == me AND kind ==
"rpc.offer"`.

## Agreement record

The LB's acceptance of an offer. The record's key is the agreement id.
The LB keeps extending the record's lifetime while the agreement is in
force, so an existing record means "the LB still keeps this
agreement". It does not mean that the provider is online.

Attributes: `kind = "rpc.agreement"`, `provider` (`addr`), `offer`
(`key`, the accepted offer), `v`.

Payload:

```json
{
  "wei_per_call": "1000000000000000",
  "remote_port": 20007
}
```

- `wei_per_call` is the rate at which this agreement was accepted. The
  listing's rate may change later; this one does not.
- `remote_port` is the port assigned to this provider on the tunnel
  server. The tunnel client must request exactly this port.

The tunnel server's address is not in the record. The provider reads it
from the listing.

The LB writes the agreement record, then the agreement's first counter
record (below), which points at it. The two are separate writes: a
record's key is known only once it has landed, so the counter record
cannot be in the same transaction. An agreement whose counter record
did not follow gets one at the LB's next daily write.

Lifetime: one day at creation, the longest an offer can have left
when it is accepted, so the record ends at or after its offer. Every
hour, the LB
refreshes the records of the providers that are healthy at that moment,
each time setting the expiry to three days from now. A provider that is
not healthy is skipped, so its record expires three days after its last
refresh. An accepted provider that never connects is never healthy, so
its record expires at the end of that first lifetime.

Query, by a provider: `$creator == LB_ADDRESS AND kind ==
"rpc.agreement" AND provider == <my address>`. Query, by the LB at
startup and at every discovery poll: `$creator == LB_ADDRESS AND kind ==
"rpc.agreement"`; the same set answers "does an agreement point at this
offer" and "does this provider have a live agreement".

The record's key is also what the provider signs to get its tunnel
admitted: the message and the check are in
[TUNNELING.md](TUNNELING.md#admission).

## Counter record

One agreement's request count for one settlement period. An agreement
has exactly one open counter record while it lives; a long agreement is
covered by several in sequence. A record is paid once it is closed,
always in full, by exactly one receipt.

Attributes: `kind = "rpc.counter"`, `agreement` (`key`), `provider`
(`addr`, so a provider can read what the LB counted for it), `state`
(`str`, `"open"` or `"closed"`), `v`.

Payload:

```json
{
  "count": 48213,
  "wei_per_call": "1000000000000000",
  "opened_block": 1204000,
  "closed_block": 1506400
}
```

- `count` is the number of completed requests: answers relayed to
  clients, not attempts. A provider's JSON-RPC error is an answer and
  is counted. It is at most the listing's `max_calls_per_period`:
  requests over that are served and not counted here.
- `wei_per_call` is copied from the agreement record, so the record can
  be settled after that record has expired.
- `opened_block` is the chain head when counting for this record
  started: at acceptance for an agreement's first record, at the
  previous record's close for the rest.
- `closed_block` is the head at the closing write. It is absent while
  the record is open.

The block stamps say which span of the chain the count covers, for a
provider to check against its own logs. They are read a few blocks
before the transaction that carries them lands, so they are
approximate.

Lifecycle. The LB creates the first record at zero right after the
agreement record, and writes the count into the open record once a
day. When the record's settlement period is over (a week
by default, counted from `opened_block`) and the record has a count,
that daily write closes it: it sets the final count, `state = "closed"`
and `closed_block`, and creates the next record at zero. When the next
record did not follow the close, the next daily write creates it. A
closed record is never changed again.

Should an agreement have two open records, which a create whose answer
was lost can leave behind, the older by creation block is the one the
LB counts into, and the next daily write deletes the younger. Nothing
is lost with it: a count is only ever written into the record the LB
counts into.

A closing write can land without the LB learning it, when its answer
is lost. The LB finds out before its next write: the record it counted
into is no longer among the open ones, so it reads that record by its
key. When the record is closed, the period's count leaves the LB's
counter, as it does after an answered close, and the next daily write
creates the next record. The period is written once.

An open record whose agreement the LB no longer has is closed at the
next daily write with the count it holds, or deleted when it never
counted. That is a record whose closing write did not land, or one
found at a start.

A record with no count is not closed; it stays open until it has one.
When an agreement ends, its open record is closed with everything its
provider served, the requests since the last daily write included, or
deleted if it never counted. So there is no closed record
with a zero count, and no zero receipt.

Lifetime: 180 days from creation, never extended. A record is never
open longer than its agreement, so a closed one stays for months for
settle to pay it.

Query, by settle: `$creator == LB_ADDRESS AND kind == "rpc.counter"
AND state == "closed"`. By the LB at startup: the same with `state ==
"open"`; at most one per live agreement. By a provider: `$creator ==
LB_ADDRESS AND kind == "rpc.counter" AND provider == <my address>`.

## Receipt

Settle's record of one payout: one counter record, paid in full.

Attributes: `kind = "rpc.receipt"`, `counter` (`key`, the counter
record paid), `provider` (`addr`), `v`. Written with the `readonly`
flag, so not even its writer can change it.

Payload:

```json
{
  "agreement": "0x8863…9057",
  "count": 48213,
  "wei_per_call": "1000000000000000",
  "amount_wei": "48213000000000000000",
  "payout": {
    "chain_id": 560048,
    "tx": "0x925d…33c7"
  }
}
```

- `agreement`, `count` and `wei_per_call` are copied from the counter
  record: the receipt outlives the counter record.
- `amount_wei` is `count × wei_per_call`.
- `payout` names the chain the transfer was made on and the transaction
  hash. A settle run pays each provider once for all of its closed
  records, so a provider's receipts from one run share a transaction
  hash, and `amount_wei` is this receipt's share of it. Settle uses one
  key on both chains: the transfer's sender is the receipt's creator,
  so anyone can check a receipt against the payout chain.

Lifetime: the chain's maximum, 7,884,000 blocks (about 182 days at
2 s). A receipt is written after the record it pays, so it outlives
that record, and a record that has expired cannot be paid again.

Query, by settle before paying, per provider with closed records:
`$creator == SETTLE_ADDRESS AND kind == "rpc.receipt" AND provider ==
P`, once for the current settle address and once for each previous
one, since a receipt written before a key rotation still marks its
record paid. The counter records whose key appears in a receipt are
already paid and are skipped, so a settle run can be repeated safely.
Query, by a provider: the same with its own address. The settle
address and the previous ones are shipped with the provider tooling,
next to the LB address.

## Reading rules

- Request at most 100 rows per query. The node's page maximum is 100,
  and a larger limit is an error, not a smaller page. The LB reads its
  agreements and open counters in one page and refuses to start with
  more, so `max_providers` is at most 100.
- Select the record's fields by name: `key`, `creator`, `createdAt`,
  `updatedAt` (the block of the last write: creation, patch or
  extend), `expiresAt` and `attributes` (all of them, or the names
  wanted, `payload` among them). The node rejects a `select` naming
  anything else, `payload` and `contentType` as entity fields
  included.
- Add `$expiresAt > <head>` to every query even though the node hides
  expired records. It is cheap, and it guards against records that
  expire in the same block.
- Parse tolerantly: read the fields named here, ignore unknown fields,
  and skip records with an unknown `v`.
- When one of several records of a kind is wanted, the oldest, pick it
  by its creation block (`createdAt`, selected with the query). Not by
  expiry, which moves with every refresh.
- To read more than a page, walk by key: each page is `(<query>) AND
  $key > key(<last key read>) ORDER BY $key`, until a page comes back
  empty. A record that expires during the walk then skips no
  other, as it would with an offset. Settle reads this way. A page with
  no sort comes in creation order, but to find a record's age, read
  `createdAt` rather than its place on a page.
- The queries above are written in a simplified form. The node's query
  language wraps every value in its type: `kind = str('rpc.offer') AND
  lb_listing = key(0x8863…9057) AND $expiresAt > u64(1204000)`.
