# The load balancer — architecture

**Scope:** how the LB serves requests and judges provider health, and the
reasoning behind the shape. The client-visible contract is
[ENDPOINT.md](ENDPOINT.md); the tunnel transport is
[TUNNELING.md](TUNNELING.md). Vocabulary: the whole service is the LB;
the hot-path component that forwards requests is the Proxy.

## Two listeners

The LB serves two HTTP listeners with strictly separate surfaces: the
**public** endpoint (JSON-RPC, permissive CORS) and the **admin** API
— loopback by default, unauthenticated, so widening its bind is a
firewall decision. Nothing from one listener exists on the other.

The admin API's routes are in [ADMIN_API.md](ADMIN_API.md): the
provider view on `/nodes`, a forward to one provider whatever its
eligibility on `/node/{id}`, the hourly stats on `/stats`, `/health`,
and `/admission`, the tunnel server's callback.

## The provider pool

Providers live in a pool of long-lived entries built at startup from the
configuration; a tunneled provider is simply a loopback URL. All mutable
state on an entry — eligibility, the health counter, request counters — is
atomic, so the hot path reads it without locks. Selection is plain round
robin over eligible entries; when a full lap finds none, the client gets
the no-healthy-provider error.

## Forwarding and the credential boundary

The Proxy forwards the request body untouched and builds fresh headers —
nothing of the client's (auth, cookies, IPs) ever reaches a provider,
and nothing of a provider's operational headers leaks back. The response
is relayed within a size cap; a provider's JSON-RPC error is an answer,
returned to the client, never retried elsewhere. So is a 400 whose
body is a JSON-RPC response: the node refusing the request, as every
node would, passed to the client with its status. Every other 4xx
fails over, since it can be one provider's own setup: a 413 from a
request cap set lower than the LB's, a 404 from a misrouted proxy.

Transport failures are retried on the next provider within a small
budget, all under one request deadline (each attempt gets the smaller
of the attempt timeout and the time remaining). This is failover: in
the short window when a provider is already dead but not yet
quarantined, the client's request moves to another provider and the
client almost never notices — the rare miss under heavily concurrent
traffic is a known limitation ([LIMITATIONS.md](LIMITATIONS.md#serving)).

The budget limits the damage when the request itself is the problem:
such a request can reach only a few providers before it fails, instead
of every provider in the pool. Retrying blindly is safe only because
every method the endpoint admits is replay-safe — the denylist excludes
stateful methods, and a repeated raw transaction deduplicates by hash.

## Health

One background loop probes every provider on a fixed interval with a
cheap JSON-RPC call; probe outcomes and live traffic outcomes feed the
same per-provider health counter, with one asymmetry: traffic records
only failures. A served answer proves the provider handled that one
request — not that it is on the right chain or at the chain head — so
answers earn no health credit and cannot outvote the probes. One
failure is also not a tick: an attempt that times out on a provider
that answered something, a request or a probe, while the attempt was
waiting. That provider is slow, not down; the request fails over, and
the provider stays. A timeout on a provider silent for the whole
attempt ticks like a refused connection. A run of
consecutive failures quarantines; a run of consecutive probe successes
readmits. There are no weights and no scores — eligibility is binary.
Quarantined providers keep being probed, with backoff after several
unanswered probes in a row. Recovery is automatic.

The rule for the flag is simple: it changes only after `flip_after`
results in a row agree. This one rule does two jobs.

It prevents flapping. One failed probe does not demote a provider — a
short network problem on the load balancer's own side would otherwise
empty the whole pool at once. One success does not readmit a provider
either. And a provider that alternates between good and bad answers
never changes state at all.

It also makes races harmless. Health results come from probes and from
live traffic at the same time, so a result can be stale by the time it
is recorded — for example a probe that was answered just before its
provider died. A stale result moves the counter by one step, and one
step is never enough to change the state; the next real result corrects
it. This protection needs `flip_after` to be at least 2, so the load
balancer refuses to start with a smaller value.

Providers are **born ineligible**: a new entry serves nothing until its
first probes pass, and the very first contact verifies the chain
identity — a node on the wrong chain never serves a single request, and
is flagged as misconfigured rather than failing. The expected chain id
is configuration (`chain_id`; unset means identity goes unchecked). The
check repeats periodically, so a provider switched to another chain
after admission is caught the same way — and this is the one verdict
that skips the `flip_after` rule: a wrong chain id is a certainty, so
it quarantines on the spot.

Readiness is visible from the outside: the admin `/health` reports
`ready` once the boot window has closed — every healthy provider has
had its `flip_after` rounds to be admitted — so tooling waits on it
instead of sleeping.

Chain height **lag** is judged against the official reference RPC, per provider: a
provider ahead of the reference or within a tolerance behind it is
healthy; one behind beyond the tolerance accumulates failures like any
other fault. The reference's height is sampled alongside the probes.
When the reference is unreachable there are simply no lag verdicts — a
reference outage must never fault providers. This shape is deliberately
stall-tolerant: when the chain itself halts (devnets do), the reference
and every provider stop together, differences stay near zero, and no
provider is quarantined for the network's pause.

## Restart safety

The LB is a single instance by design. Durable state lives on-chain;
everything in memory is a cache rebuilt at startup, and the health
machinery re-learns provider state within a probe cycle. Stopping and
starting the LB is therefore always safe — availability is provided by
a fast restart.

A stop is graceful. On SIGTERM (what `docker stop` sends) or Ctrl-C,
the listeners stop accepting, every request already in flight is
answered, the Monitor stops, and only then does the process exit; the
log shows `shutting down` and then `stopped`. A request in flight may
take up to the request timeout to finish, so the deployment's stop
grace period is sized above it. New connections are refused while the
LB is down — a short outage, not a lost request.

## Future improvements

- **A global in-flight cap.** Nothing today limits how many requests
  the LB processes at once, so memory use scales with concurrency times
  the response cap. A single semaphore over the forwarding path would
  bound it, answering the excess with the LB's own error rather than
  queuing without limit.
- **Verifying the reference endpoint itself.** The reference is trusted
  as configured: one `eth_chainId` at first contact against `chain_id`
  would refuse to judge lag while the reference is on another network,
  instead of letting a wrong reference URL quarantine every correct
  provider.
- **Latency-aware selection.** Weighting selection by observed latency
  (a moving average per provider, with power-of-two-choices or smooth
  weighted round robin) would shift traffic away from slow providers;
  health would still decide who is eligible at all.
- **A parsed method allowlist and per-method counters.** The denylist
  is a text search over the body, chosen so the forwarded request stays
  byte-identical. A shallow parse of the method field would turn it
  into a true allowlist, remove the false positive on bodies that
  merely mention a denied name, and make per-method accounting
  possible.
- **Admin listener authentication.** The admin API is loopback-only and
  unauthenticated; a bearer token would let it be exposed beyond the
  host.
- **Manual ban and unban.** Explicit admin endpoints would give the
  operator a hand on rotation that today only the health machinery has.
- **Metrics.** A Prometheus `/metrics` endpoint over the counters the
  admin view already exposes, so the pool's history is graphable rather
  than sampled by hand.
- **Per-provider oversized-response counts** in `/nodes`. A cap breach
  costs no health tick, because it may be the query's fault, so today
  the pattern is visible only in the request log.
- **Request ids in the logs.** A span per request, so the per-attempt
  debug lines carry the request they belong to.
