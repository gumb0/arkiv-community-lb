# Arkiv Community Load Balancer

The load balancer behind `community.rpc.arkiv.network`: one public read
endpoint over community-run [Arkiv](https://arkiv.network) RPC nodes.
Anyone can add a node: providers are discovered through an on-chain
marketplace, paid in GLM for the requests they serve, and checked for
what they serve.

Releases are listed in [CHANGELOG.md](CHANGELOG.md).

## Where to start

- **You send requests to the endpoint:** [docs/ENDPOINT.md](docs/ENDPOINT.md)
  says what a client can rely on, which methods are refused, and the
  errors the LB itself returns.
- **You run an LB:** [docs/RUNBOOK.md](docs/RUNBOOK.md) covers the
  box from the first deployment to paying the providers, and
  [docs/ADMIN_API.md](docs/ADMIN_API.md) the routes you watch it
  through.
- **You run a node and want it in the pool:** the companion repo,
  [arkiv-community-node](https://github.com/gumb0/arkiv-community-node).
- **You change the code:** [docs/TESTING.md](docs/TESTING.md) for the
  test tiers and [AGENTS.md](AGENTS.md) for the conventions.

Every document is indexed in [docs/README.md](docs/README.md).

## What is here

- **The LB service** (`crates/lb/`): round-robin load balancing with
  failover over the provider pool. Health probes take a provider out
  of rotation and bring it back, and check its chain identity and how
  far it is behind the chain head.
  [docs/PROXY.md](docs/PROXY.md)
- **The marketplace agent** (`crates/lb/src/marketplace/`): writes
  the LB's listing on Arkiv, accepts provider offers into agreements,
  admits each provider's tunnel by a signature, keeps the agreements
  of healthy providers alive, and writes to the chain how many
  requests each provider served.
  [docs/MARKETPLACE.md](docs/MARKETPLACE.md),
  [docs/ENTITIES.md](docs/ENTITIES.md)
- **The integrity checker** (`crates/lb/src/integrity.rs`): compares
  what each provider serves against a reference endpoint. A provider
  whose answers differ, twice, leaves rotation until a round passes.
  [docs/INTEGRITY.md](docs/INTEGRITY.md)
- **The relay check** (`crates/lb/src/relay_check.rs`): finds a
  provider that runs no node and passes its requests on to a public
  endpoint, by how long its answers take.
  [docs/RELAY_CHECK.md](docs/RELAY_CHECK.md)
- **The chain-writer sidecar** (`writer/`): signs the LB's writes to
  Arkiv over the official TS SDK, behind a small HTTP service. The
  Rust process holds no key.
  [docs/CHAIN_WRITER.md](docs/CHAIN_WRITER.md)
- **The settle CLI** (`settle/`): pays the providers. It reads the
  closed counts from Arkiv, sends one GLM transfer per provider, and
  writes a receipt per count it paid, so that none is paid twice. It
  talks to no part of the LB.
  [docs/RUNBOOK.md](docs/RUNBOOK.md#paying-the-providers)
- **The host stack** (`compose.yaml`, `Dockerfile`, `tunnel/`): the
  LB, the sidecar and the tunnel server for providers behind NAT,
  deployed together.
  [docs/RUNBOOK.md](docs/RUNBOOK.md),
  [docs/TUNNELING.md](docs/TUNNELING.md)
- **The test rig** (`crates/rig/`): scenarios that drive the shipped
  LB binary over real dev-node containers, a load generator, and a
  relay that can lie or answer late.
  [docs/TESTING.md](docs/TESTING.md#the-rig)

## Known limitations

Deliberate for the first version, not oversights, listed by area in
[docs/LIMITATIONS.md](docs/LIMITATIONS.md) with what an operator does
about each. The first three an integrator meets: one instance, so a
restart is a short outage; no limit on clients, so a rate limiter in
front is part of the deployment; method filtering by text search, so
a request that mentions a refused method name is refused.

What would come next is in two design notes:
[docs/MISBEHAVING_NODES.md](docs/MISBEHAVING_NODES.md) and
[docs/MARKETPLACE_FUTURE.md](docs/MARKETPLACE_FUTURE.md).

## License

[Apache-2.0](LICENSE)
