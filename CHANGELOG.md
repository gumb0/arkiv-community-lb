# Changelog

Notable changes per release, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) from 0.6.0
on, and the version numbers follow [Semantic Versioning](https://semver.org/):
a release's entries are grouped as Added, Changed, Fixed or Removed,
a summary and upgrade notes may precede them, and earlier releases
keep the shape they were written in. The LB box deploys a tag, with
the steps in [docs/RUNBOOK.md](docs/RUNBOOK.md#releases-and-updates).

## [Unreleased]

## [0.8.1] - 2026-12-22

Newer base images and a newer tunnel server release, for the
findings of the weekly image scan. The LB's own code is as in 0.8.0.

### Fixed

- The LB image's runtime base and the writer's Node image move to
  builds of the same tags that have shadow 4.17.5, which fixes
  CVE-2026-150246, a local privilege escalation in `passwd`. Neither
  image runs it.
- The tunnel server moves to frp 0.72.1, which is built with a
  `golang.org/x/net` that has the fix for CVE-2026-97044, and fixes a
  race in which two proxies could be given the same port. A 0.72.0
  client works with it.

## [0.8.0] - 2026-12-21

A cap on what one agreement is paid for per settlement period, and
`/nodes` shows how fast each provider answers. A reader of `/nodes`
must change three field names.

### Added

- A cap on what one agreement is paid for per settlement period:
  `max_calls_per_period`, ten million by default. The public endpoint
  takes requests from anyone, a provider's own included, and nothing
  bounded the count. A counter record now carries at most the cap;
  the LB keeps counting past it for the admin view and the stats
  ([#56](https://github.com/gumb0/arkiv-community-lb/issues/56)).
  The daily flush logs `an agreement is over the cap` for each
  agreement past it, with its count. The listing carries the cap as
  `max_calls_per_period`, so provider tooling can show it; an existing
  listing gains it at the LB's next start
  ([docs/ENTITIES.md](docs/ENTITIES.md)).
- `/nodes` shows how fast each provider answers, in a group `times`
  ([docs/ADMIN_API.md](docs/ADMIN_API.md#how-fast-it-answers)): the fastest
  health probe and the fastest client request of about the last
  hour, each with a count, beside the timed reads.

### Changed

- **`/nodes`: three fields moved into `times`.** A reader of the old
  names must change:
  - `last_probe_ms` is `times.probes.last_ms`;
  - `timed_read_floor_ms` is `times.timed_reads.floor_ms`;
  - `last_timed_read_secs_ago` is `times.timed_reads.last_secs_ago`.
- The timed reads' fastest time shows for a window that is not full
  yet, where it was `null` until the window filled.
  `times.timed_reads.count` says how many reads the window holds.
- The last probe's time is that of the last probe the provider
  answered. Before, a probe with no answer set it too, so it read 0
  for a provider whose tunnel was down.

## [0.7.0] - 2026-12-16

The LB finds a provider that runs no node and passes its requests on
to a public endpoint; the entity check is on again and samples
different entities each day; providers are checked when they connect
after a start; the images are scanned for known vulnerabilities each
week.

### Added

- **The relay check** ([docs/RELAY_CHECK.md](docs/RELAY_CHECK.md)):
  the LB finds a provider that runs no node and passes its requests
  on to a public endpoint, by time. A `[relay_check]` section in the
  config turns it on, and it needs `[integrity]`; a config without
  the section runs as before.
  - Each healthy provider gets timed reads of one entity on a
    schedule it cannot predict. A provider with no answer faster
    than `delay` in a whole window gets a relay verdict and leaves
    rotation; one faster answer brings it back.
  - `delay` is the delay the official endpoint adds to a read. A
    relay to that endpoint is found only once the endpoint adds it.
  - The public listener holds a request that names a timed read in
    flight for `delay`, so a provider that passes requests on to
    this LB gets the same verdict.
  - A provider from the marketplace gets a window of timed reads when
    its tunnel is first admitted, and its agreement record is
    extended only if no relay verdict comes of it.
  - `/nodes` has `relay` as an `ineligibility_reason`, and two fields
    per provider: `timed_read_floor_ms` and
    `last_timed_read_secs_ago`.
  - What the check does not catch is in
    [docs/LIMITATIONS.md](docs/LIMITATIONS.md#relay-check).
- The rig: `rig relay` can answer late (`--delay-ms`,
  `--entity-delays-ms`) and answer entity reads with an error
  (`--lie error-entity`), and four scenarios use it: `relay-to-delayed`,
  `relay-to-lb`, `jittery-honest` and `error-entity`.
- A weekly scan of the stack's images for known vulnerabilities,
  `tests/image-scan.sh`, also run on demand. It fails on a high or
  critical finding that has a fixed version.
- `npm run receipts` in `settle/` writes the receipts for a transfer
  that landed without them, after a run that printed `PAID BUT NOT
  RECEIPTED` or `MAY HAVE PAID`. It checks the transfer on the payout
  chain against the records before writing, and only rehearses without
  the key (#37).

### Changed

- The page of entities the checks sample from starts at a random key
  at every read, so it holds different entities each day. Before, the
  node returned its oldest live entities every time, and a provider
  could learn which keys were sampled (#81).
- **The entity check is on again.** Each side reads the sampled
  entity at its own head, and the LB samples only an entity last
  written at or before the finalized height, which every provider in
  rotation has, so the answers must agree. When the reference's read
  shows the entity changed since, gone, or about to expire, nobody is
  judged on it that round; a deleted key is no longer a free match
  (#50). The rig's `wrong-entity` scenario is back in `rig all`.
- The entity check reads with `arkiv_getEntity`, the read clients
  make for one entity, in place of `arkiv_query` by key. A round
  costs the reference one head read more.
- An integrity read that a provider answers with something that is
  not the data is a divergence: a JSON-RPC error, a status that is
  not a success, or a body that is not a block or an entity. Before,
  it was unknown, so a provider answering these reads that way was
  never judged. A timeout or a failed connection stays unknown.
- Each look of an integrity round asks only the providers that are
  healthy at that moment. A provider that turns unhealthy between
  the two looks is no longer asked again, so its failing node cannot
  get it a divergence. What the first look found is then forgotten
  until a later round sees it twice, the open issue #46.

### Fixed

- After a restart of the whole stack, tunneled providers are checked
  when their tunnels come back. The tunnel server restarts with the
  LB, so no provider was reachable at the first integrity round, and
  the next one was a whole `interval` later; the relay check waited
  for it too. Now the first admitted tunnel of each agreement after
  a start gets the integrity check and the burst of timed reads
  (#83).
- The LB image's runtime base moves to a `debian:trixie-slim` with
  apt 3.0.4, which fixes CVE-2026-109518: someone able to change the
  traffic between apt and the package mirror could get an unverified
  package installed while the image builds.
- The tunnel server image's Alpine base is pinned by digest to 3.22.8,
  which has the fixed musl and zlib and an OpenSSL with one known
  issue left, in QUIC, which the tunnel server does not use. Before,
  `alpine:3.22` was whatever the build host had pulled last.
- The writer's Node image moves to 22.24.0 on `trixie-slim`, the
  Debian release the LB image is on. On Debian 12 the image carried
  known issues in apt, PAM, zlib and zstd; on 13 one in zstd and one
  in glibc are left, shared with the LB image, and neither image
  reaches them while it runs.
- The writer and settle move to viem 2.58.10, which pins ws 8.23.1;
  ws 8.21.0 has CVE-2026-140009.
- `rustls` moves to 0.23.46, for four advisories in the TLS the LB
  uses toward its reference endpoint. The most serious
  ones, of moderate severity, are handshake messages accepted at the
  wrong encryption level and session secrets shown by the type's
  `Debug` output, which the LB never prints.
- The tunnel server moves to frp 0.72.0. It fixes a crash any client
  could cause through the public control port with a negative pool
  count, and reconnects that could hang or keep the old session's
  connections open. Providers' 0.61.1 clients keep working with it.

## [0.6.0] - 2026-11-05

A request every node refuses is answered by the LB or by the node,
not failed over, so a client's mistake no longer counts against the
providers; the stack stops in order at a reboot; settle reads its
pages by key.

Upgrade notes: the writer image changes with the SDK pin, which
`docker compose up -d --build` builds again; settle takes it at its
next `npm ci`. The systemd unit
in `deploy/` is installed by hand once
([docs/RUNBOOK.md](docs/RUNBOOK.md#first-deployment)); without it a
reboot loses the counts since the last flush, as before.

### Added

- A systemd unit, `deploy/arkiv-lb-stack.service`, that runs `docker
  compose stop` before Docker stops at shutdown, so the LB stops first
  and writes its counts while the sidecar is still up, and runs
  `docker compose up -d` at boot. Docker's own shutdown stops every
  container at once, and the LB's last write failed.

### Changed

- The writer sidecar and settle are on `@arkiv-network/sdk` 1.0.1,
  which sends every entity write with 25% over the gas estimate. With
  1.0.0 the bare estimate was the limit, and a write sent right after
  another could run out of gas when the endpoint answered the estimate
  from a node one block behind (#77).
- Settle reads a query by key, `$key > key(<last>) ORDER BY $key`,
  instead of by offset: a record that expires during the walk skips no
  other, and the restart on a changed count is gone. One more read per
  query, and a page out of order or below the bound refuses the run,
  since a node that ignored the bound would return one page for ever.
- The LB counts agreements and counter records through `arkiv_query`'s
  count projection, the way the node's API documents it, so a node
  that drops `arkiv_getEntityCount` does not stop the LB from starting.
- Documentation: what a client sees across providers a block apart, a
  read right after a write, a gas estimate right after a write, and
  pages from different blocks, with what to do about each
  ([docs/ENDPOINT.md](docs/ENDPOINT.md)); overlapping settle runs can
  pay every record twice, so the cron and a hand run must not overlap;
  how to discard the hourly stats after a network reset; a reference
  behind the providers hides lag rather than showing it; what settle's
  key needs in GLM for its receipts.

### Fixed

- A 400 from a node with a JSON-RPC body is the node's answer: it
  reaches the client with its status, is not retried elsewhere, and
  ticks nobody's health. Every node refuses a request the same way,
  so a request every node refused failed over through the budget and
  counted against each provider (#74). A 400 without a JSON-RPC body
  is something in front of the node answering in its place, and every
  other 4xx can be one provider's own setup; both still fail over.
- A request body that does not start as a JSON object or array is
  refused by the LB with a plain-text 400, as an empty body was, and
  logged as `outcome=refused`. A node answers such a body with 400
  before parsing it, and every node the same, so forwarding it failed
  over through the budget and counted a failure against each provider
  for the client's mistake.

## [0.5.0] - 2026-10-30

The move to the rabdi testnet and its node line, arkiv-reth v1.0.0.
This release does not run on an earlier network: a node's entity is
now its typed attributes, with no payload field and no content type.

- A record's JSON payload travels in a `bytes` attribute named
  `payload`, never indexed. The records keep their fields and `v`
  stays 1 (docs/ENTITIES.md). `updatedAt` is selected with every read.
- The writer sidecar and settle are on `@arkiv-network/sdk` 1.0.0. The
  sidecar's wire format changes: attributes alone, with an `indexed`
  flag and a `bytes` type in `0x` hex; no `payload`, no `contentType`,
  no `bytes32`; `expires` is `expiration`, and it has no `"permanent"`
  form (docs/CHAIN_WRITER.md).
- A query page is 100 rows (was 200), and `max_providers` defaults to
  90, which leaves room in the page for the duplicate records the LB
  tolerates for a while. Reading through the cursor instead is #69.
- The chain caps a lifetime at 7,884,000 blocks, about 182 days, and
  refuses a permanent expiry. A lifetime in the config above the cap
  is refused at startup (#72 is about the cap being a constant).
- Settle's receipts live the chain's maximum lifetime, which outlasts
  the record each one pays, so they are no longer permanent. Settle
  pages by offset and starts a walk over if the match count changes.
- **The integrity check is the block check alone.** Nodes serve state
  at the chain head only, and the entity check read at the finalized
  height, so it is switched off in the code until it is reworked. A
  provider serving wrong entities behind right blocks is not caught
  (docs/INTEGRITY.md). The rig's `wrong-entity` scenario is left out
  of `rig all` until then.
- `gas_warn_below` defaults to 0.1 GLM (was 0.02): a batch needs more
  in the key than it costs. RUNBOOK's costs are measured again, since
  a write is now charged for compute and for storage by lifetime.

Upgrade notes: a new chain, so a new start. In `.env`, point
`ARKIV_RPC_URL` and `ARKIV_API_KEY` at the network. In `config.toml`,
set `health.chain_id` and check `tunnel_server`, which the listing
publishes. Fund the LB and settle keys on the new chain, delete the
hourly stats (`docker compose down`, then `docker volume rm
arkiv-community-lb_lb-state`), and build: `docker compose up -d
--build`. Settle what the previous chain owes with the previous
release first, if it matters: this settle cannot read it.

## [0.4.0] - 2026-10-29

The load test and what it changed: the open-files limit, the attempt
timeout, a slow provider no longer quarantined for timeouts, a 2xx
without JSON failing over; hourly stats for a dashboard; the integrity
check pinned at the finalized height and hardened against oversized
answers; settle signing its transfers; admission by the agreement's
proxy name; the CA bundles after eMudhra.

- The integrity check compares an entity's attributes by name, not in
  the order the node rendered them, so a client version that renders
  them in another order on one side is not a divergence that would
  quarantine every honest provider at once (#49).
- A provider that is slow but answering is no longer quarantined by
  attempts that time out on it: a timeout ticks its health only when
  the provider answered nothing, request or probe, while the attempt
  was waiting. Under a load the nodes could not keep up with, every
  provider was quarantined within one attempt timeout, readmitted by
  its probes and quarantined again, and clients got `no healthy
  provider` in between (#62).
- Tunnel admission requires the proxy's name to be the one for the
  agreement's port, `node-rpc-<port>`, as the tooling renders it. A
  client under another provider's name was admitted on its own port
  and held that name, so the other provider's reconnects were refused
  as duplicates (#67). The rejection names the fix.
- Settle signs each transfer itself before broadcasting it, so the
  transaction's hash is known before it leaves. A send whose reply is
  lost is now `MAY HAVE PAID` with that hash, for a person to check;
  it used to read as a failure that wrote nothing, and the next run
  paid the same records again.
- The CA bundles no longer trust the compromised eMudhra intermediates
  (October 2026): the writer's Node image moves to 22.23.4, and the
  LB's TLS path validation (`rustls-webpki` 0.103.16) rejects chains
  through those keys whatever the system bundle holds. The LB image
  takes its bundle from Debian at build time, which Docker caches:
  build it once with `docker compose build --no-cache lb`.
- A 2xx from a provider with an empty body or one that is not JSON, a
  204 or an HTML page from something in front of the node, is no
  longer passed to the client and counted as served: it fails over
  like a non-2xx status, with the same health tick. The check is the
  first byte, not a parse; what a well-formed body says is the
  integrity check's business.
- The integrity checker reads a provider's answers up to 4 MiB and
  refuses the rest; an answer over that is a divergence, since the
  reference's answer to the same read is a small fraction of it. A
  provider could answer a check with a valid envelope of any size and
  take the LB down with it, round after round.
- The integrity check reads the entity at the finalized height on both
  sides: the provider's read is pinned there like the reference's. The
  provider used to be asked with no block parameter, and an answer at
  a block the reference did not have yet could not be judged, so a
  provider answering ahead of the reference every time was never
  judged at all. There is no stale verdict for an entity answered far
  back any more: a provider with the finalized block is compared at
  it, and lag is the health check's business
  ([docs/INTEGRITY.md](docs/INTEGRITY.md)). The round no longer reads
  the reference's head: the key is picked among those whose entity
  exists at the finalized height, one metered call less a round.
- Hourly stats for a dashboard: `GET /stats` on the admin listener
  serves, per provider and per hour, the requests answered and the
  attempts that produced no answer, and per hour the requests the LB
  answered itself, for the last 31 days ([docs/STATS.md](docs/STATS.md)).
  The rings are saved to a file (`stats.file`, in a named volume in
  the stack) at every hour and at a stop, so a restart keeps them;
  only a crash loses the hour in progress. `/nodes` shows
  `served_period` and `served_total` where it showed `served`.
- The startup line names the version.
- The stack raises the open-files limit of the LB and the tunnel
  server to 65536. Docker's default of 1024 ran out at about 500
  client requests in flight: the LB could reach no provider, counted
  the failures against every provider's health, and stopped accepting
  connections.
- `attempt_timeout` defaults to 15 s (was 10 s), half the request
  timeout. Under load a heavy page from a provider on a slow uplink
  takes over ten seconds; at 10 s the attempt failed over and counted
  against the provider's health while it was answering.
- `rig load` takes several concurrency steps in one run, with a line
  every 10 s and a table of the steps at the end, counts failures by
  kind, and takes the query's filter as `--query`. The load test it
  ran, its results and how to run it again are in
  [docs/LOAD_TEST.md](docs/LOAD_TEST.md).

## [0.3.0] - 2026-10-08

Integrity: a provider serving wrong data is found and taken out of
rotation, with both answers logged side by side; the handover
package; the two design notes.

- Integrity checks (`crates/lb/src/integrity.rs`, the `[integrity]`
  section in config): once a round, every provider's block at the
  finalized height and one entity read by key are compared with the
  reference, the entity pinned to the block the provider answered at.
  A difference that survives a second look is a divergence; the
  provider leaves rotation, and only a later passing round brings it
  back, never its probes. Stale is left to the lag check. The verdict
  and its height show in `/nodes`; the evidence event carries both
  answers whole ([docs/INTEGRITY.md](docs/INTEGRITY.md)). Without the
  section, providers are judged by their probes alone.
- A newcomer is checked at admission: once its admitted tunnel passes
  its probes, the integrity check runs at that moment and the
  agreement record is extended on the spot, not at the next hourly
  refresh; a provider found serving wrong data keeps its first
  lifetime and nothing more.
- An accepted agreement's first lifetime is `offer_max_lifetime`, so
  a record ends at or after its offer and an offer is accepted once;
  `accept_window` is gone, and `offer_max_lifetime` defaults to one
  day, the provider tooling's offer life. A lifetime lowered in config
  no longer fails every refresh: a record that already expires later
  is left out until it is within the new value.
- A close whose answer was lost is found closed at the next flush, not
  written again; a flush that landed through a crash is read back and
  nothing is counted twice.
- The LB's own reads carry a random request id, so a provider cannot
  tell them from client traffic by it. The eligibility flip event is
  named `eligibility flip`; the reference-unanswered warning carries
  the reason.
- The rig: a relay that can lie (`rig relay --lie entity|block|
  frozen-head`, and `scripts/relay.sh` for a live node), and five
  scenarios on it: `wrong-entity`, `wrong-block`, `frozen-head`,
  `reference-down`, and `offer-accepted`, which runs the provider
  tooling's own offer and tunnel token through the LB
  ([docs/TESTING.md](docs/TESTING.md)).
- The handover package: the runbook gains what the stack leaves to
  the deployment (TLS, DNS, rate limiting), what normal operation
  costs, releases and updates, the changes that reach every provider,
  settle from a cron, and the keys in one table
  ([docs/RUNBOOK.md](docs/RUNBOOK.md)); every known limitation in one
  document ([docs/LIMITATIONS.md](docs/LIMITATIONS.md)); an index of
  the documents ([docs/README.md](docs/README.md)).
- Two design notes: [docs/MISBEHAVING_NODES.md](docs/MISBEHAVING_NODES.md),
  the full problem of providers that serve wrong data and the steps
  from here, and [docs/MARKETPLACE_FUTURE.md](docs/MARKETPLACE_FUTURE.md),
  what an open marketplace needs beyond this version.

Upgrade notes: `config.toml` changes in two places. `accept_window`
must be removed, or the LB refuses to start on the unknown key; and
the `[integrity]` section turns the checks on (`interval`,
`confirm_after`, both with defaults), and needs the reference endpoint
in `.env`. `offer_max_lifetime` now defaults to one day; set it back
to two if the old value is wanted. Records on the chain are unchanged.

## [0.2.0] - 2026-09-24

The marketplace: a provider joins by posting an offer on Arkiv, serves
through a tunnel its own signature admits, is counted on chain, and is
paid in GLM for the requests it answered.

- Marketplace agent (`crates/lb/src/marketplace/`, the `[marketplace]`
  section in config): writes the LB listing on Arkiv, discovers offers
  against it, accepts them into agreements with a tunnel port each,
  refreshes the agreements of the eligible providers hourly, and
  reloads all of it from the chain at start. The flow is
  [docs/MARKETPLACE.md](docs/MARKETPLACE.md); the records every codebase
  encodes against are [docs/ENTITIES.md](docs/ENTITIES.md).
- Tunnel admission by signature: the tunnel server posts every login
  and proxy registration to `/admission` on the admin listener, and a
  client is let in only if its token is the agreement provider's
  signature over the agreement id and it asks for the assigned port.
  The shared token is gone ([docs/TUNNELING.md](docs/TUNNELING.md)).
- Counters on chain: one counter record per agreement per settlement
  period, written at every flush, closed when its period ends with a
  successor opened at zero, and the count of a provider whose agreement
  ended written one last time. A deliberate stop writes the counts
  before the process exits. New fields `settlement_period` and
  `flush_interval`.
- Settle CLI (`settle/`): pays every closed counter record that has no
  receipt, from chain state alone: one GLM transfer per provider on the
  payout chain, then one permanent receipt per record. A run rehearses
  unless given `--pay`, needs no key to rehearse, reads its balances
  before it signs anything, stops at the first provider it could not
  pay, and says plainly which state needs a person. The runbook's
  "Paying the providers" section covers running it.
- The chain path: reads are plain JSON-RPC from Rust through the
  reference endpoint; writes go through the chain-writer sidecar,
  which joins the host stack. The LB's writer client sends a batch as
  one transaction, and splits it in halves when the node refuses it as
  too large.
- `/nodes` shows each marketplace provider's source and agreement id.
- Graceful shutdown: SIGTERM as well as Ctrl-C, requests in flight
  finish, and the stop grace covers the final flush.
- The dev node for tests moves to arkiv-reth-dev v0.2.0, and the chain
  smoke runs in CI against it.

Upgrade notes: three files on the box change. `config.toml` gains the
`[marketplace]` section (`wei_per_call` and `tunnel_server` are
required, everything else has a default; see `config.example.toml`).
`.env` names the writer's key by file, `WRITER_PRIVATE_KEY_FILE`,
instead of holding it. `frps.toml` loses `auth.token` and gains the
`[[httpPlugins]]` admission block pointing at the admin listener (see
`tunnel/frps.example.toml`); a provider tunnel configured by hand with
the old shared token no longer connects, and joins through the
marketplace instead. `docker compose up -d --build` starts the sidecar
with the rest. A restart now waits up to `stop_grace_period`, 200 s,
for the counts to be written.

## [0.1.0] - 2026-09-07

First release: the proxy core over a configured provider list.

- Round-robin forwarding with failover under one request deadline; a
  provider's JSON-RPC error is an answer, never retried elsewhere.
- Health probing: a shared streak per provider fed by probes and
  traffic, quarantine and automatic readmission, chain identity check,
  chain head lag against the reference RPC, backoff from dead
  providers. Providers are born ineligible.
- Method denylist in code; request and response size caps; LB-generated
  errors in the −32050…−32054 range ([docs/ENDPOINT.md](docs/ENDPOINT.md)).
- Admin API on loopback: `/health` with readiness, `/nodes` pool view,
  `POST /node/{id}` forward to one provider regardless of eligibility.
- Chain-writer sidecar (`writer/`): entity writes over the Arkiv TS SDK
  behind a small HTTP service.
- Host stack: multi-stage Dockerfile, `compose.yaml` with the LB and
  the tunnel server, runbook.
- Test rig (`crates/rig/`): scenarios over the shipped binary and real
  dev-node containers, plus a standalone load generator.

[Unreleased]: https://github.com/gumb0/arkiv-community-lb/compare/v0.8.1...HEAD
[0.8.1]: https://github.com/gumb0/arkiv-community-lb/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/gumb0/arkiv-community-lb/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/gumb0/arkiv-community-lb/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/gumb0/arkiv-community-lb/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/gumb0/arkiv-community-lb/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/gumb0/arkiv-community-lb/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/gumb0/arkiv-community-lb/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/gumb0/arkiv-community-lb/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/gumb0/arkiv-community-lb/releases/tag/v0.1.0
