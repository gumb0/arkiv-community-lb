# Known limitations

**Scope:** everything this version does not do, or does less well than
it could, in one place: deliberate choices and open issues alike. Each
entry says when it matters and what an operator does about it, and
links the issue where one exists. The design notes say what would
come next: [MISBEHAVING_NODES.md](MISBEHAVING_NODES.md) for providers
that serve wrong data, [MARKETPLACE_FUTURE.md](MARKETPLACE_FUTURE.md)
for the market. How to operate with them is [RUNBOOK.md](RUNBOOK.md).

## Serving

- **One instance, no redundancy.** A restart is a short outage for
  every client; with the marketplace on, up to `stop_grace_period`
  (200 s) while the counts are written. A choice for this version.
- **Nothing limits a client.** No cap on how many requests one client
  may send or how many run at once; the only bounds are per request,
  2 MiB in and 64 MiB out (`max_request_size`, `max_response_size`),
  so memory scales with concurrency times 64 MiB. One client sending
  an expensive query on a few dozen connections slows that query to
  seconds for every client and makes the slowest providers flap, and
  when every node is slow at once it empties the rotation
  ([LOAD_TEST.md](LOAD_TEST.md#an-expensive-query-storm)). The rate
  limiter in front of the LB
  ([RUNBOOK.md](RUNBOOK.md#what-the-stack-leaves-to-you)) bounds a
  client's requests, not their cost; a cap on requests in flight per
  provider is
  [#54](https://github.com/gumb0/arkiv-community-lb/issues/54).
- **Consecutive requests can see different blocks.** Each request goes
  to the next provider in rotation, and providers can be a block or
  more apart. A read right after a write may miss it, a gas estimate
  for a write sent right after another can come out too low, so the
  write fails out of gas, and the pages of one query can come from
  different blocks. Clients retry reads, page by key, and set a margin
  on the gas limit ([ENDPOINT.md](ENDPOINT.md#consecutive-requests)).
- **Method filtering is a text search** over the request body, not a
  JSON parse: a request that merely mentions a refused method name is
  refused, and requests cannot be counted per method
  ([ENDPOINT.md](ENDPOINT.md)).
- **An LB error for a batch request is one error object** with
  `id: null`, not a response array ([ENDPOINT.md](ENDPOINT.md)); a
  batch a node answers arrives as the node's array, and it counts as
  one request.
- **Failover does not remember what it tried.** Retries draw from the
  shared round-robin cursor, so at the moment a provider dies a small
  share of in-flight requests can spend their whole retry budget on
  it. It takes heavily concurrent traffic, and quarantine closes the
  window after a few failures.
- **An answer over the response cap is final.** The request gets a
  `response too large` error with no retry elsewhere, since the same
  query would be as large anywhere, and no health tick, since the
  query may be at fault. A provider that declares an oversized length
  on its client answers alone therefore turns its share of traffic
  into errors while staying eligible; declared on the integrity
  checker's reads too, it is a divergence and the provider is out.
  Telling the checks apart is what makes this possible, and only
  replaying client requests would catch it
  ([INTEGRITY.md](INTEGRITY.md#what-this-does-not-catch)). A
  per-provider count of such answers in `/nodes` is the first step
  ([#66](https://github.com/gumb0/arkiv-community-lb/issues/66)).

## Health

- **Health is binary and the probes decide it.** A provider that
  answers its probes within the probe timeout keeps its full share of
  traffic however slow it is; one slower than the probe timeout leaves
  rotation entirely. A slow provider is visible in `/nodes` and
  nothing acts on it.
- **A slow provider holds the clients sent to it.** Round-robin gives
  every provider an equal share and nothing limits what one has in
  flight, so under load the clients pile up on the slowest provider
  while the fast ones run out of work: the endpoint's tail is the
  slowest provider's latency, and for heavy responses its uplink
  bounds the whole fleet's rate. A cap on requests in flight per
  provider is
  [#54](https://github.com/gumb0/arkiv-community-lb/issues/54).
- **Lag is measured against the reference.** While the reference is
  unreachable, a provider falling behind goes unnoticed, and one
  already out for lag is let back in by its probes until the reference
  answers again. A reference that is itself behind hides lag the same
  way, since a provider ahead of it counts as current
  ([RUNBOOK.md](RUNBOOK.md#troubleshooting)).
- **A provider whose first chain-id check goes unanswered waits a
  whole chain interval** (five minutes) before it is asked again
  ([#18](https://github.com/gumb0/arkiv-community-lb/issues/18)).

## Integrity

What the checks do not catch is its own section in
[INTEGRITY.md](INTEGRITY.md#what-this-does-not-catch), and the full
analysis is [MISBEHAVING_NODES.md](MISBEHAVING_NODES.md).
In short: a wrong answer to anything but a block at the finalized
height and an entity read with `arkiv_getEntity`, so no `arkiv_query`
answer is checked; a provider that lies to clients and
not to the checks; a provider that proxies an honest node; one
operator behind several identities. Open issues on the mechanism
itself:

- A divergence whose second look comes back unknown is forgotten
  until a later round sees it twice again. So is one whose provider
  turned unhealthy before the second look
  ([#46](https://github.com/gumb0/arkiv-community-lb/issues/46)).
- The entity check compares attributes in the node's order, so two
  honest nodes that order them differently would diverge
  ([#49](https://github.com/gumb0/arkiv-community-lb/issues/49)).
- A shutdown during a round waits for the round
  ([#47](https://github.com/gumb0/arkiv-community-lb/issues/47)).

## Relay check

The check is described in [RELAY_CHECK.md](RELAY_CHECK.md). It finds a
relay that passes each request on. What it does not cover:

- **A node far from the LB shows as a relay.** A node whose round trip
  to the LB is as long as the delay never answers under it, gets the
  relay verdict, and cannot serve this LB.
- **A relay to an endpoint without the delay is not found.** The
  check rests on every other public endpoint of the network adding
  the delay. A provider that passes its requests on to one that does
  not, another deployment of this LB included, answers as fast as a
  node.
- **A relay that answers some reads by itself is not found.** The
  check measures time and does not read the answer. One fast answer
  in a window is enough, and it can be anything: an error, or an
  entity kept from an earlier read. A wrong entity or an error is
  the integrity check's to catch, which reads entities with the same
  request ([INTEGRITY.md](INTEGRITY.md)).
- **A relay to the LB that changes the read is not held.** The public
  listener finds a timed read by its method name and its key as hex.
  A relay that writes the key with JSON escapes, or asks for the
  entity with `arkiv_query`, gets its answer without the delay.
- **A flood can get every provider the verdict.** Requests that keep
  every node's answers slower than the delay for a whole window take
  all providers out. The LB has no rate limit of its own, so this
  holds when nothing in front of it limits requests.

## Marketplace

- **A provider is paid for traffic it sends itself, up to a cap.** The
  public endpoint is open and the pay is per answer. A cap bounds what
  one agreement is paid for per settlement period
  ([MARKETPLACE.md](MARKETPLACE.md#counting)). Under it a provider's
  own requests are paid like a client's, and an operator with several
  agreements has one cap for each.
- **Slots can be held without a node.** An accepted offer holds a slot
  and a port for a day whether the provider connects or not, and one
  operator with many keys can hold them all
  ([#57](https://github.com/gumb0/arkiv-community-lb/issues/57)).
- **Discovery reads one page of offers.** More than a hundred offers
  against the listing hide the rest for as long as the flood lasts
  ([MARKETPLACE.md](MARKETPLACE.md#offers)); a page of large offers
  makes the read time out
  ([#58](https://github.com/gumb0/arkiv-community-lb/issues/58)), and
  on the reference endpoint the query's expiry bound alone can do the
  same ([#44](https://github.com/gumb0/arkiv-community-lb/issues/44)). A
  skipped poll delays an offer by one interval and says so in the
  log.
- **A tunnel outlives its agreement** and keeps its port bound; the LB
  skips the port and takes it back once the client leaves
  ([#23](https://github.com/gumb0/arkiv-community-lb/issues/23),
  [#59](https://github.com/gumb0/arkiv-community-lb/issues/59) for the
  change that removes it).
- **A listing that disappears while the LB runs fails every refresh**
  until a restart recreates it
  ([#22](https://github.com/gumb0/arkiv-community-lb/issues/22)).
- **While the chain is stalled, the same offer is accepted at every
  poll**, since the acceptance's answer never arrives; the extra
  records expire unrefreshed ([MARKETPLACE.md](MARKETPLACE.md#acceptance),
  [#19](https://github.com/gumb0/arkiv-community-lb/issues/19)).
- **The offer lifetime is the same fact in two repositories**
  (`offer_max_lifetime` here, the tooling's offer life there), and
  nothing says when they disagree
  ([#45](https://github.com/gumb0/arkiv-community-lb/issues/45)).
- **A misconfigured chain id writes the listing once** before the LB
  refuses to start
  ([#24](https://github.com/gumb0/arkiv-community-lb/issues/24)).
- **One read of the chain that misses a record is believed.** An
  agreement missing from one poll is dropped
  ([#28](https://github.com/gumb0/arkiv-community-lb/issues/28)); a
  counter record missing from one read is counted twice when it comes
  back ([#35](https://github.com/gumb0/arkiv-community-lb/issues/35)).
  Both need the reference to answer without a record it has.
- **Counts lost in a window.** A counter record the flush opens is
  unknown to the LB until the next poll
  ([#34](https://github.com/gumb0/arkiv-community-lb/issues/34)); a
  stop loses a provider's counts when its record is missing
  ([#32](https://github.com/gumb0/arkiv-community-lb/issues/32)); a
  crash loses the counts since the last flush, a day by default
  ([RUNBOOK.md](RUNBOOK.md#troubleshooting)).
- **A settlement period longer than a counter record's life is
  accepted** and loses counts silently
  ([#36](https://github.com/gumb0/arkiv-community-lb/issues/36)).
- **A record written under a longer lifetime keeps that lifetime**
  after the value is lowered in config
  ([RUNBOOK.md](RUNBOOK.md#day-to-day)).

## Settlement

- **A run that paid and could not write its receipts** leaves records
  that look unpaid, and the next run would pay them again. The run
  says so, and a person writes the receipts with `npm run receipts`
  before settle runs again
  ([RUNBOOK.md](RUNBOOK.md#paying-the-providers),
  [#68](https://github.com/gumb0/arkiv-community-lb/issues/68)).
- **One counter record settle cannot decode stops every provider
  being paid** ([#40](https://github.com/gumb0/arkiv-community-lb/issues/40)).
- **A receipt is written after one confirmation**, so a reorg of the
  transfer underpays the provider permanently
  ([#41](https://github.com/gumb0/arkiv-community-lb/issues/41)).
- **The gas checks only ask whether a balance is zero**, so a run can
  start and stop part-way
  ([#39](https://github.com/gumb0/arkiv-community-lb/issues/39)).
- **Only one settle run at a time.** Two runs that overlap both read
  the same records as unpaid and both pay them, so every record can be
  paid twice. Nothing stops this yet
  ([#68](https://github.com/gumb0/arkiv-community-lb/issues/68)).
- **Settle needs Node on the machine that runs it**
  ([#38](https://github.com/gumb0/arkiv-community-lb/issues/38)).

## Operations

- **The reference endpoint's quota.** At the default intervals the LB
  spends about three times the hub's default quota a month; the
  intervals are the knobs, and running your own node as the reference
  removes the meter ([RUNBOOK.md](RUNBOOK.md#what-normal-operation-costs)).
- **No deployment during a reference outage.** With the marketplace
  on, the LB refuses to start when it cannot reach the chain; a running
  LB is unaffected ([RUNBOOK.md](RUNBOOK.md#troubleshooting)).
- **A host move needs every operator to act**, unless `tunnel_server`
  is a DNS name
  ([RUNBOOK.md](RUNBOOK.md#changes-that-reach-every-provider)).
- **Rotating the LB key is a new LB**: every provider re-onboards
  ([RUNBOOK.md](RUNBOOK.md#keys)).
- **The admin API has no authentication**; it is loopback-only, and
  that is its whole protection
  ([ADMIN_API.md](ADMIN_API.md#access)).
- **No command-line tool for the LB's records**: ending an agreement
  early is a `curl` to the sidecar
  ([RUNBOOK.md](RUNBOOK.md#day-to-day),
  [#55](https://github.com/gumb0/arkiv-community-lb/issues/55)).
