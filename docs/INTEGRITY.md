# Integrity — how a provider serving wrong data is found

**Scope:** how the LB decides that a provider is serving wrong data, what
it does about it, and what it cannot see. Health, which is about whether
a provider answers at all and keeps up with the chain, is in
[PROXY.md](PROXY.md); how providers join is in
[MARKETPLACE.md](MARKETPLACE.md). Vocabulary: the *reference* is the
official Arkiv RPC endpoint the LB is configured with; a *round* is one
pass of the checks over every provider.

## Why it exists

Providers are permissionless and paid per request. Nothing stops one
from answering quickly and confidently with data that is not the
chain's. Health checks cannot see that: a node that answers `eth_chainId`
and `eth_blockNumber` correctly looks healthy however wrong the rest of
its answers are. So the LB compares what providers serve against the
reference, on a cadence of its own, and takes a provider out of rotation
when the two disagree in a way that lag cannot explain.

The reference is the single oracle. If the official endpoint itself
serves wrong data, the network has a bigger problem than this LB, and
comparing providers against each other is a later improvement.

## The check in one picture

```
reference                        LB                          provider
    │◄── finalized block H ───────│                               │  1. once a round
    │─── the whole block ────────►│─── the block at H ───────────►│  2. every provider,
    │                             │◄── its block at H ────────────│     compared whole
    │                             │                               │
    │◄── a page of live keys ─────│                               │  3. once a day
    │─── keys ───────────────────►│   one settled at H picked     │
    │◄── arkiv_getEntity, head ───│                               │  4. once a round
    │─── the entity, the head ───►│─── the same read ────────────►│  5. every provider,
    │                             │◄── its entity, at its head ───│     compared whole
    │                             │                               │
    │                             │   mismatch: wait, repeat 2, 4,│  6. one wrong read
    │                             │   5; still different: out of  │     is not a verdict
    │                             │   rotation, evidence logged   │
```

## What is compared

Two things, every round, and both are reads any client makes.

**The block at the finalized height.** The LB reads the reference's
finalized block once, with its transaction hashes, and asks every
provider for the block at that height. A fixed set of fields is compared: the block
hash, the parent hash, the state, transactions and receipts roots, and
the list of transaction hashes. Not the hash alone, which is one field
any node can fetch from anywhere; and not every field, because clients
of different versions render the same block with small differences in
fields that are not part of consensus, and comparing those would take
the whole fleet out of rotation whenever the reference runs a newer
client than the providers. Every honest node has the same block at a
finalized height, so a provider that does not is on a fork or on another
chain.

**One settled entity.** The LB picks one entity key, asks the
reference for it with `arkiv_getEntity`, the read clients make for one
entity, then asks every provider the same read, each side answering
at its own head, and compares the two entities field by field:
creator, creation, last-write and expiry heights, payload, attributes.
A provider that answers it has no such entity differs like any other.

Two nodes asked at the same moment are often a block apart, so an
entity that changed in between would differ between honest nodes.
What makes the comparison exact is the pick: a key whose entity was
last written at or before the finalized height, which every eligible
provider has, since the block check demands it. Every node that has
that block has this version of the entity, so the two answers must
agree whatever block each side is at, and a difference is the
provider's own. Every entity row carries the block of its last write
(`updatedAt`), so the page of keys says which entities are settled
and the reference's read of the round says whether the one picked
still is: if it changed since the finalized height, or expires before
the round is over, no entity is judged that round and the next round
picks again. No provider can bring that about, since the reference's
answer decides it.

Reading at the head is also the only read the nodes answer today:
Arkiv nodes do not yet serve state at past blocks, and a query pinned
to one, however recent, is refused. An earlier design pinned both
reads at the finalized height. Once nodes keep history, the head read
still stays: a node may keep less history than the reference, so a
pinned read it refuses could not count against it.

One key serves the whole fleet each round, and the reference is asked
once, not once per provider, so a round costs the reference one block
read, one entity read and one head read whatever the size of the
fleet, and every reference call is metered. The head read is there
because the entity read carries no block number, and the expiry check
counts from the reference's head.

## Where the key comes from

Once a day the LB reads one page of live entities from the reference,
every writer's records and not only its own, and each round picks a key
from that page at random among those whose entity is settled at the
finalized height: created and last written at or before it, and
living past it by the confirm wait and a margin. The reference's read
of the round then demands the same margin past the reference's own
head, so no read of the round lands on the entity's expiry. The page
carries each entity's
creation, last-write and expiry heights, so a round skips a key that
does not qualify and picks another. When every entity on the page has
expired, or expires within the margin, the page is read again at the
next round instead of at the end of the day: a page of short-lived
entities would otherwise leave the rounds with nothing to sample for
hours.

The page starts at a random key: the LB asks for the live entities
whose keys follow a random point, in key order. Keys are hashes, so
every live entity is as likely to be on the page as any other, and
the page differs from one day to the next. A provider that logs the
keys it is asked for learns one day's page at most. When fewer
entities than a page follow the point, the LB takes the page from the
lowest key, which on a chain with few entities holds them all.

## Verdicts

Each provider gets one of four verdicts per round.

- **match** — both reads answered, and the block and the entity are the
  reference's. Nothing happens. Only this verdict counts as a pass: a
  block that matches while the entity read could not be judged is not
  one, or a provider serving right blocks and wrong entities would be
  let back in on the strength of its blocks.
- **stale** — the provider does not have the finalized block yet. This
  is not lying and is not treated as such: the ordinary health check
  already notices a lagging provider within seconds and takes it out of
  rotation until it catches up. The round only logs the verdict. A
  provider that has the finalized block and is behind the head by any
  distance is compared at that block like any other; how far behind it
  is remains the health check's business. Stale is measured against
  the provider's own head, as its probes last reported it, not only
  against the reference: a provider whose head was past the finalized
  height and has no block there is not behind the chain. That is a
  divergence, or stale would be a verdict a provider can choose and
  never be judged.
- **divergence** — any of these, from either read:
  - the block at the finalized height differs from the reference's;
  - the provider answers that it has no block there while its probes
    report a head at or past that height (see stale, above);
  - the entity differs from the reference's, its attributes compared
    by name, whatever order each node rendered them in;
  - an answer is larger than the LB will read, 4 MiB. The reference's
    answer to the same read is a small fraction of that (a payload is
    at most 128 KiB), so an honest node's is too; as unknown, padding
    would be a way past every round;
  - an answer is not the data: a JSON-RPC error, a status that is not
    a success, or a body that is not a block or an entity. The
    reference answered the same read, and a node that fails every
    request fails its probes too; as unknown, such an answer to these
    reads alone would be a way past every round.

  The round does not act on the first mismatch. It waits
  `confirm_after`, asks again, and only a second mismatch counts: one
  wrong read is not a verdict. The block is the round's, since a
  finalized height does not change; the entity is read again from the
  reference as well as from the provider, since a write landing
  between the first look's two reads is the one honest way for them
  to differ, and the reference's second read is what shows it: the
  entity is then no longer settled, and nobody is judged on it.
- **unknown** — the reference could not be reached or has no finalized
  block, so nobody is judged; or the reference could not answer the
  entity read, or answered no entity, or one that is not settled, so
  no entity is judged this round and the blocks alone are; or a
  provider did not answer a round's read, by a timeout or a failed
  connection, which is unknown
  for that provider and not unhealthy, since liveness is the
  health check's job and a round must not count the same failure
  twice. An unknown changes nothing, in either direction.

Every round logs one line with the count of each verdict, so a quiet
fleet still leaves a record that it was checked. Per provider, a match
is logged at debug level and a stale or unknown at info; a confirmed
divergence is the warning-level event below. Until the first page of
keys has been read after a start, no round can pass, and the log says
so. Every read of the page of keys logs one line at info with the
number of keys and the block at which the last of them expires, since
the read is a metered call and the line is how its cost is counted.

## Out of rotation, and back

A confirmed divergence takes the provider out of rotation at once, with
one log line naming the source, exactly as a health failure does. What
brings it back is different, and deliberately so.

A health failure clears when the provider passes a few probes in a row.
An integrity failure clears only when the provider passes an integrity
round. The rounds keep running over providers that are out for
integrity and healthy otherwise, which is how one that fixes itself gets
back. A provider that is out for health is not checked at all until it
is healthy again: its answers would mean nothing. That holds within a
round too: one whose health went between the two looks is not asked
again, and the round leaves it unknown.

The first round runs as soon as the LB has admitted its providers after
a start, then every `interval`. What a round decided is not kept across
a restart, so this is what keeps a provider found lying before the
restart from serving for long after it. A provider that joins later is
checked the moment it is first admitted, not at the next round, so a
new provider serving wrong data is out within the time one check and
its confirming second look take.

A restart of the whole stack restarts the tunnel server too, and no
tunneled provider is reachable when that first round runs. So each
agreement's provider is also checked at its first admitted tunnel
after a start, as a new provider is.

Being out of rotation changes nothing about the tunnel. The provider
keeps answering the LB's checks and the operator's direct requests. Its
agreement is no longer refreshed while it is out, as for any provider
out of rotation, so it expires after its life unless the provider is
back before then. What it does not get is client traffic, and requests
it does not serve are not paid.

## Evidence

When a divergence is confirmed, the LB logs one event at warning level
with everything it held at that moment: the provider, its agreement id,
which check failed, and the two answers side by side. For the block,
that is the height, the two block hashes, and every compared field that
differs, with both values. For the entity, it is the key, the block the
provider answered at, and the two entities with their attributes in
full and their payloads as hashes. For an answer that is not the data,
it is which read, and what came in its place: the error, the status,
or why the body could not be read, cut to its first 200 characters.

That event is the evidence. The nodes view on the admin API also shows
each provider's last verdict and the block height it was judged at, in
memory only; while a provider is out for integrity its reason says so,
in one word like the health reasons, and the verdict beside it says
when.

## Configuration

The checks run when the config has an `[integrity]` section and the LB
has a reference endpoint; without the section there are no rounds, and
the section without a reference is refused at start, since it cannot
work. Two fields, documented in `config.example.toml`:

- `interval`, how often a round runs. A longer interval spends less of
  the reference's quota, and a provider serving wrong data can go
  unnoticed for longer.
- `confirm_after`, how long the LB waits before asking again after a
  mismatch. It also sets how long past the head a sampled entity must
  still live.

## What this does not catch

- **A wrong answer to a query**, as opposed to a wrong entity. The checks
  read one entity with `arkiv_getEntity` and compare its contents.
  Answers to `arkiv_query` are not checked at all, neither which
  entities match a filter nor the entities returned, and neither is
  any other served method.
- **Altered transaction bodies behind true hashes.** The block check
  compares the transaction hashes a node reports, not the transaction
  contents. A node that reports the right hashes and serves changed
  contents behind them passes. Catching it would mean hashing the served
  transactions ourselves, which depends on the client version's encoding.
- **A provider that proxies an honest node.** It passes every check its
  upstream would pass. Nothing in the answers can tell it apart, and
  nothing here tries to.
- **Wrong blocks at any other height.** The block check reads the
  finalized block and no other. A node that serves it right and wrong
  blocks above or below it passes every round.
- **A dropped transaction.** A provider that accepts a transaction and
  never broadcasts it answers nothing a read can see.
- **A provider that serves wrong data to some clients and not others.**
  The checks reach a provider the way clients do, so it cannot tell them
  apart by origin; it can by shape and cadence. The entity read is the
  same read a client makes, but the block read is pinned where
  most client reads are not, the two reads come as a pair, and the
  rounds are regular where client traffic is not. A provider that
  answers what looks like a check honestly and
  lies to the rest passes every round; one that lies at random is
  caught only as often as the sampled read lands on a lie. Only
  replaying client requests catches the first, and for this version
  it is a known limitation.
- **A chain whose every live entity keeps changing.** A round needs a
  key last written at or before the finalized height. If every entity
  on the page was written more recently than that, a few minutes on
  the public networks, no key settles and no round runs, the block
  check included, until one does. The LB's own records change hourly
  and daily, and most entities are written once, so this is not seen
  in practice.
- **A provider that fails the round's reads on purpose.** A read that
  times out or whose connection fails is unknown, never a verdict,
  since liveness is the health check's job. A provider that answers
  its probes and lets every other request time out is never judged
  here; it fails clients too, and the Proxy fails over from it. A
  provider that answers the round's two reads and gives clients a
  JSON-RPC error for other requests is not judged either, which only
  replaying client requests would show. The same goes for a
  provider that answers the checks and fails clients in any way the
  Proxy does not fail over from, an answer over the response cap for
  one ([LIMITATIONS.md](LIMITATIONS.md#serving)).

## Future improvements

- **Replaying client requests.** Take a sample of real read-only client
  requests, send each one to the reference pinned at the block the
  provider answered at, which needs a reference that keeps history,
  and compare per method. This covers queries and
  every other method, at the cost of a sampler in the request path, a
  memory bound for large responses, a metered reference call per sample,
  and a comparison rule for each method.
- **Several clean rounds before readmission**, so a provider that stops
  lying when caught and resumes once back is out for longer each time.
- **A random walk through the pages** when harvesting keys, so the
  sampled population cannot be learned.
- **A finality stall.** If the chain keeps producing blocks but stops
  finalizing them, the block leg repeats at the same height, which is
  harmless but checks nothing new, and no entity written after it
  settles. A fallback would take the height a fixed depth below the
  head after the finalized block has not moved for a configured time.
- **Another key when the sampled entity is not settled**, so a round
  whose pick has changed since the finalized height still judges an
  entity, at the cost of one more metered read in that case.
- **Evidence that survives a restart**, on the nodes view or on chain.
- **Comparing providers against each other**, so the reference is not
  the only oracle.

The whole problem, what lies beyond these, and the order they would
be worth taking in is [MISBEHAVING_NODES.md](MISBEHAVING_NODES.md).
