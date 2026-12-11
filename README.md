# Arkiv Community Load Balancer

The load balancer behind `community.rpc.arkiv.network`: one public read
endpoint over community-run [Arkiv](https://arkiv.network) RPC nodes.
Providers are discovered through an on-chain marketplace, paid in GLM for the
requests they serve, and checked for integrity — the nodes are permissionless,
not operator-chosen.

**Status: under construction.** The documents are indexed in
[docs/README.md](docs/README.md).

## What is here

- **The LB service** (`crates/lb/`): round-robin load balancing with
  failover over a configured provider list. Health probing quarantines
  and readmits providers automatically, checks chain identity and
  chain head lag, and backs off from dead providers. An admin API
  serves health and pool views on `/health` and `/nodes`, hourly
  per-provider stats on `/stats` ([docs/STATS.md](docs/STATS.md)), plus
  pinned forwarding to one provider on `/node/{id}`, including
  providers outside rotation. To run it locally: copy `config.example.toml` to
  `config.toml`, list your providers, `cargo run --bin arkiv-lb`.
  The client contract is [docs/ENDPOINT.md](docs/ENDPOINT.md); the
  architecture note is [docs/PROXY.md](docs/PROXY.md).
- **Chain-writer sidecar** (`writer/`): entity writes over the official
  Arkiv TS SDK, behind a small HTTP service — wire format and error
  contract in [docs/CHAIN_WRITER.md](docs/CHAIN_WRITER.md). Unit-tested
  without a chain; live smoke tests run against a throwaway local node
  (`scripts/dev-node.sh`) in CI.
- **The marketplace agent** (`crates/lb/src/marketplace/`): with the
  `[marketplace]` section configured, the LB writes its listing on
  Arkiv, discovers provider offers against it, accepts them into
  agreements with a tunnel port each, keeps the agreements of the
  providers that are healthy alive with an hourly refresh, admits each
  provider's tunnel by a signature over its agreement id, and writes
  the requests each provider served into its counter record on Arkiv,
  once a day by default, closing one record per settlement period,
  which is what settle pays. The flow is
  [docs/MARKETPLACE.md](docs/MARKETPLACE.md); the records every
  codebase encodes against are [docs/ENTITIES.md](docs/ENTITIES.md);
  what an open marketplace would need beyond this is
  [docs/MARKETPLACE_FUTURE.md](docs/MARKETPLACE_FUTURE.md). Tested
  in-process over a fake chain.
- **The settle CLI** (`settle/`): pays the providers. It reads the
  closed counter records and the receipts of earlier runs from Arkiv,
  sends one GLM transfer per provider on the payout chain, and writes
  one receipt per record it paid, which is what keeps a record from
  being paid twice. A run rehearses unless told to pay,
  and rehearsing needs no key at all. It talks to no part of the load
  balancer, so it runs anywhere with access to both chains. How to run
  it is in [docs/RUNBOOK.md](docs/RUNBOOK.md).
- **The integrity checker** (`crates/lb/src/integrity.rs`): with the
  `[integrity]` section configured, the LB compares what each provider
  serves against the reference endpoint, once a round: the block at
  the finalized height, and one entity that has not changed since.
  A provider whose answers differ, twice, is taken out of rotation
  with both answers logged side by side, and only a passing round
  brings it back. The design and what it cannot catch are
  [docs/INTEGRITY.md](docs/INTEGRITY.md); the whole problem, what v1
  does not catch and what would come next, is
  [docs/MISBEHAVING_NODES.md](docs/MISBEHAVING_NODES.md). Tested
  in-process over fake providers and a fake reference.
- **The host stack** (`compose.yaml`, `Dockerfile`, `tunnel/`): the LB
  and the tunnel server for NAT'd providers, deployed together —
  operations in [docs/RUNBOOK.md](docs/RUNBOOK.md), the tunnel decision
  and measurements in [docs/TUNNELING.md](docs/TUNNELING.md).
- **The test rig** (`crates/rig/`): scenarios that drive the shipped
  LB binary over real dev-node containers — boot, load distribution,
  method denial, admin forward to a quarantined node, kill and
  recovery under load, a provider lying about entities or blocks taken
  out by the integrity checks, one stuck behind the chain handled as
  lag, the reference taken away judging nobody, and the provider
  tooling's offer accepted and its agreement read back and its tunnel
  token admitted. `rig all` runs every scenario; `rig load` is a
  standalone load generator pointable at any endpoint; `rig relay`
  stands in front of any node and relays it honestly, or with
  `--lie entity` or `--lie block` alters the entities or the blocks it
  serves, to watch the integrity checks catch a provider, or with
  `--lie frozen-head` looks stuck behind the chain; `--delay-ms` and
  `--entity-delays-ms` make it answer late, for the relay check. Runs
  locally and as a CI workflow, on demand and weekly. The testing
  approach across the repository is
  [docs/TESTING.md](docs/TESTING.md).

The node-operator side lives in the companion repo,
[arkiv-community-node](https://github.com/gumb0/arkiv-community-node).

## Known limitations

Deliberate for the first version, not oversights, listed by area in
[docs/LIMITATIONS.md](docs/LIMITATIONS.md) with what an operator does
about each. The first three an integrator meets: one instance, so a
restart is a short outage; no limit on clients, so a rate limiter in
front is part of the deployment; method filtering by text search, so
a request that mentions a refused method name is refused.

## License

[Apache-2.0](LICENSE)
