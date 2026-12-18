# AGENTS.md

Guidance for coding agents working in this repository.

## What this repository is

The community load balancer for Arkiv RPC nodes: a single Rust service (plus
a chain-writer sidecar and a settle CLI) that bundles community-run provider
nodes into one public read endpoint, discovers providers on the Arkiv
marketplace, meters their served requests, and pays them GLM. Providers are
permissionless and economically adversarial — integrity checking is a
first-class concern, not an add-on.

## Vocabulary (use these terms, not their rejected alternatives)

- The whole service is **the LB**. The hot-path component that forwards client
  requests is **the Proxy** — never call the whole service "the proxy", and
  never use "gateway".
- The chain record showing the LB still honours a deal is an **agreement
  record** — not a "lease", and not an "active agreement". A record
  **expires** when it is no longer refreshed; it does not "lapse". The LB's
  own advertisement is the **LB listing**; a provider's request to join is
  an **offer** — never call either one a "listing" alone.
- A provider is **eligible** when its probes pass and neither an
  integrity verdict nor a relay verdict stands against it: in rotation,
  receiving traffic, and refreshed.
  **Active** and **dormant** (tunnel up / down) are descriptive words only;
  no rule depends on them.
- The in-memory set of provider entries is the **provider pool**. The chain
  records are **the marketplace records**, never "the registry": that word
  names a proposed network-level key that would create LB listings.
- A **counter** is the LB's in-memory count for one agreement; a **counter
  record** is the chain entity that carries one agreement's count for one
  **settlement period**, which is per agreement and set by the LB, not a
  term of the deal. Records **point at** each other by entity key.

## Architecture rules

- **Single instance by design.** No distributed coordination; availability
  comes from safe, fast restarts. All durable state lives on-chain — local
  state is a cache. One named exception: the hourly stats (`stats.rs`)
  are saved to a file so a restart keeps them. They are a cache of
  history that nothing decides on and the LB never queries; losing the
  file loses old buckets, never correctness.
- **Logic and domain encoding live in Rust; the sidecar speaks SDK, not
  marketplace.** The TS chain-writer sidecar exposes only the SDK's generic
  entity operations (typed attributes, nothing else) and holds no
  decisions and no schemas; its wire format and error contract are in
  `docs/CHAIN_WRITER.md`. Chain reads are plain JSON-RPC from Rust — no SDK
  on any read path. One deliberate exception: the **settle CLI is fully
  TypeScript** (`settle/`) — a short auditable script in a package of its
  own, writing its receipts with the SDK and sending the payout chain's
  transfers with viem. It does not import the writer module: an import
  across packages pulls in a second copy of the SDK, whose branded types
  then do not match, and settle must not need the LB's stack to be up.
- **No shared TS package** with the provider scripts in `arkiv-community-node`:
  the entity schemas are a documented contract (`docs/ENTITIES.md`), and
  drift is caught by the test rig's round-trip scenarios — not by a shared
  library.
- **The Rust process holds no keys.** The writer sidecar holds the
  deployment's Arkiv key (a mounted file); settle signs with its own key,
  one on both chains, provided per invocation; it never exists on the LB
  host's long-running processes.
- Client headers are never forwarded to providers, and a provider's JSON-RPC
  error is an answer, not a failure — passed through, never retried elsewhere.
  An answer is a 2xx with a JSON body, or a 400 whose body is a JSON-RPC
  response: the node refusing the request, which every node refuses
  alike, so it reaches the client with its status. Anything else, a 2xx
  whose body is not JSON, a 400 whose body is not a JSON-RPC response, or
  any other status (a 413 or a 404 can be one provider's own setup),
  means the node did not answer (the tunnel may have answered instead of
  it) and fails over like a transport error, never reaching the client.
- **The method denylist is code, not configuration** (`denylist.rs`): retries
  are replay-safe only because every non-replay-safe method is on it, so an
  operator must not be able to void that from the toml.
- **Health is one shared streak per provider**: failures come from probes
  and traffic alike, successes only from probes — either source can
  quarantine, only probes admit or readmit (an ineligible provider
  receives no traffic). An oversized response costs no health tick: the
  breach may be the query's own fault. Provider state is atomics on the
  pool entry, mutated only through its methods (`record_health`,
  `record_served`, `seed_served`, `subtract_served`, `quarantine`,
  `record_integrity`, `record_timed_read`) —
  never raw from other modules — and every eligibility flip logs
  exactly one event naming its source. Scheduling
  state (cadences, backoff clocks, the unanswered-probe streak behind
  the backoff) is written only by the Monitor, with one exception: an
  admitted tunnel makes the provider's next probe due at once
  (`schedule_probe_now`), so a node is not kept waiting on a backed-off probe
  after it connects.
- **Integrity is a second gate on eligibility, not a tick on the streak**
  (`docs/INTEGRITY.md`). The checker compares what providers serve against
  the reference on its own cadence and records its verdict on the entry
  through `record_integrity`, the way the Monitor records health: two
  tasks, one rule, provider state moves only through the entry's methods.
  A confirmed divergence takes a provider out of rotation, and only a
  passing integrity round brings it back — never probe successes, or a
  liar would be back within seconds. A provider is eligible when no
  gate holds, and a round covers the providers whose health gate is clear,
  integrity-quarantined ones included. Stale is not lying: a provider
  behind the chain is left to the lag path, and an integrity read that
  fails is unknown for that round, never a health tick, and never a pass.
  An answer over the checker's size cap is a divergence, not a failed
  read: the reference's answer to the same read fits with room to spare.
  So is any other answer that is not the data, to a read the
  reference answered: a JSON-RPC error, a bad status, a body that
  does not decode. Only a timeout or a failed connection is a failed
  read.
- **The relay check is a third task beside the Monitor and the integrity
  checker** (`docs/RELAY_CHECK.md`). It sends each healthy provider
  timed reads on a schedule of its own and records their answer times
  on the entry through `record_timed_read`. It measures time and never
  reads an answer: content is the integrity check's. A timed read is
  the request a client's SDK sends, in the same shape, so a provider
  cannot tell one from client traffic; it is not counted as served and
  is no health tick. Its verdict is a third gate on eligibility, a bit
  of its own beside health and integrity, moved only by
  `record_timed_read`: a whole window with no time under the delay
  closes it, one time under the delay opens it, and the probes never
  do. `ineligibility_reason` names
  the health signal first, then `integrity`, then `relay`. The Proxy
  holds a request that names a timed read in flight for the delay and
  then serves it: that makes a relay to the LB itself as slow as one
  to the official endpoint. It is no verdict, since anyone can send
  the key. The two
  checks share one page of sample keys,
  made by the service: the integrity checker alone reads it from the
  reference, and the relay check only takes keys from it.
- **LB-generated JSON-RPC errors** use codes −32050…−32054 and every message
  starts with `lb: ` — the prefix is applied in `jsonrpc.rs` and nowhere
  else. Standard codes (−32700, −32601, …) are always a provider's answer;
  never fabricate them. The client-facing table is `docs/ENDPOINT.md`; the
  architecture note is `docs/PROXY.md`.
- **The marketplace agent is one task**, with a timer per loop, and every
  chain write of the LB on a timer goes through it, so the sidecar never
  has two of the LB's timed writes queued behind each other. Its memory
  is a cache of the chain, rebuilt at start and reconciled at every
  discovery poll; the chain decides which agreements exist. One rule
  keeps them alive: the refresh extends the listing and the records of
  the providers that are eligible at that moment, and nothing else
  decides who stays. One extend outside the refresh, on a task of its
  own per admitted tunnel: a provider whose admitted tunnel has just
  passed its probes, and the integrity check and the relay check's
  burst that follow when those are configured, gets its record
  extended at once, since the
  refresh is not aligned to the record's first lifetime
  (`offer_max_lifetime` from the acceptance, so the record ends at or
  after its offer and one offer is accepted once); only a record
  never extended, told by its life, so a tunnel that reconnects after
  the extend is no write, and not a provider found serving wrong
  data or given a relay verdict. The two checks without the extend
  also run at the first admitted tunnel of each agreement after a
  start of the LB: when the tunnel server restarted too, no provider
  is reachable at the boot window. A later reconnect gets neither.
  The tunnel server's admission callback is a route on the admin
  listener that reads the agent's agreements (`docs/TUNNELING.md`).
  The counts reach the chain at the flush, on its own interval. A
  counter record is a copy of its provider entry's count for the
  current settlement period, at most `max_calls_per_period` (the
  entry counts on past it), never a running total: the entry is
  seeded from the record when the agent learns it, records are opened
  at zero, and counts move only by patch — a create whose answer is
  lost is a record the LB does not know it has, and the next read
  would count what it carries into the entry a second time. The flush
  reads the open records back before it writes, since a batch is one
  transaction and one key that has gone fails every count in it. A
  record whose period is over is closed, and a second batch opens its
  successor, which is only right once the close has landed. An error
  from a write does not say it did not land: a record memory held
  that is no longer open is read by its key, and one found closed
  takes its count off the entry. A deliberate stop writes the counts
  alone, before the agent's task returns.
- Providers behind NAT reach the LB through **frp tunnels**; a tunneled
  provider is a plain `http://127.0.0.1:<port>` URL to the Proxy. The choice,
  the admission design, and the measurements are in `docs/TUNNELING.md` — not
  to be reopened there.

## Deployment

- `compose.yaml` at the repository root is the **LB host stack**: every service
  that runs on the LB box belongs in it (the LB and the tunnel server;
  the chain-writer sidecar joins later).
- Service images are built locally, never pulled from a third-party
  registry: a third-party service (the tunnel) from its pinned release,
  checksum verified in the Dockerfile; our own service (the LB) from
  source under the pinned toolchain, with digest-pinned base images.
- The image scan (`tests/image-scan.sh`) fails on a high or critical
  vulnerability that has a fix. The answer is to move the pin (a base
  image digest, a release version) to one with the fix, on a base image
  the stack already uses. Only a finding the image cannot reach at
  runtime is accepted instead: an entry in `.trivyignore.yaml`, scoped
  to its packages, saying why it is safe and when it comes out. The
  entry is removed when the pin moves past the fix.
- Secrets and machine-local configuration stay untracked; the committed
  reference is an `.example` file beside them (`.env.example`,
  `config.example.toml`). A config with nothing machine-local in it is
  tracked as it is (`tunnel/frps.toml`).
- **`config.example.toml` is the single place config fields are
  documented** — every value there is the code's default, a test keeps it
  parsing, and the Rust structs carry no field doc comments. The LB reads
  the Arkiv endpoint from `ARKIV_RPC_URL`/`ARKIV_API_KEY`, the same
  environment variables the writer sidecar uses — never from the toml.

## Testing

- **`tests/ci.sh` is the entire Rust gate** (fmt, clippy with warnings as
  errors, tests), runnable locally; it must pass before committing. The
  workflow's rust job only calls it — do not add checks to the workflow
  directly.
- The LB is built as a library so integration tests run the real service
  in-process against fake providers — fast, on every change. Never combine
  tokio's paused time with real sockets; scale durations and poll conditions
  instead. Assertions about cadence or load compare counters gathered over
  the same window (ratios, or bars derived from the configured intervals) —
  never absolute wall-clock counts, which flake on a slow CI machine.
- **Test-only switches are `#[serde(skip)]` config fields** (for example
  `health.disable_probing`), unreachable from the toml so an operator cannot
  flip them — and each carries a parse test proving the toml refuses its
  name.
- The heavier rig tier (`crates/rig/`) drives the shipped `arkiv-lb`
  binary over real dev-node containers, started through
  `scripts/dev-node.sh` — never the Docker API directly. Shipped
  components (the binary, the config format) are used as they are,
  never reimplemented for tests. It runs by hand (`cargo run -p rig --
  all`) or through the `rig` CI workflow, on demand and weekly; it is
  not part of the push gate. Scenarios that need the real provider tooling will
  take it from `arkiv-community-node` checked out at `../node`.
- In the TS writer package, `src/` is what ships (the writer module and the
  HTTP service) and `probes/` holds the scripts that are run by hand against a
  live network with a funded key — the smokes and the one-off experiments.
  Both directories are typechecked. **`tests/` is reserved for suites CI can
  run unattended**: a probe spends gas, needs a key, and fails when the chain
  stalls, so it never belongs in a CI job or in `npm test`. The settle
  package is the second TS package and keeps the same rule: its tests run
  over fakes, need no key and no chain, and CI runs them in a job of their
  own. Its `probes/` run through `scripts/run-probes.sh settle:<name>` on
  a dev node; the pay probe, which follows settle's own code, also runs
  in CI's `probes` job beside the writer smokes.
