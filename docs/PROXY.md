# The load balancer — architecture

**Scope:** how the LB serves requests and judges provider health, and the
reasoning behind the shape. The client-visible contract is
[ENDPOINT.md](ENDPOINT.md); the tunnel transport is
[TUNNELING.md](TUNNELING.md). Vocabulary: the whole service is the LB;
the hot-path component that forwards requests is the Proxy.

## Two listeners

The LB serves two HTTP listeners with strictly separate surfaces: the
**public** endpoint (JSON-RPC, permissive CORS) and the **admin** API
(`/health`, `/nodes`, `/node/{id}`, and `/admission`, the tunnel
server's callback, `TUNNELING.md`) — loopback by default,
unauthenticated, so widening its bind is a firewall decision.
Nothing from one listener exists on the other.

## The provider pool

Providers live in a pool of long-lived entries built at startup from the
configuration; a tunneled provider is simply a loopback URL. All mutable
state on an entry — eligibility, the health counter, request counters — is
atomic, so the hot path reads it without locks. Selection is plain round
robin over eligible entries; when a full lap finds none, the client gets
the no-healthy-provider error.

## Admin node view

`GET /nodes` on the admin listener returns a JSON array in configured
provider order. It reads the provider entries on every request; there is
no separate snapshot or cache.

```json
[
  {
    "id": "node-1",
    "source": "static",
    "url": "http://127.0.0.1:18545/",
    "agreement_id": null,
    "eligible": true,
    "ineligibility_reason": null,
    "chain_verified": true,
    "health_streak": 4,
    "last_height": 12345,
    "served_period": 98,
    "served_total": 1540,
    "transport_failures": 2,
    "times": {
      "probes": { "floor_ms": 11, "count": 118, "last_ms": 12 },
      "timed_reads": { "floor_ms": 14, "count": 6, "last_secs_ago": 412 },
      "answers": { "floor_ms": 9, "count": 1203 }
    },
    "integrity_verdict": "match",
    "integrity_height": 12300
  },
  {
    "id": "0x2121212121212121212121212121212121212121",
    "source": "marketplace",
    "url": "http://127.0.0.1:20007/",
    "agreement_id": "0x9c0f…",
    "eligible": false,
    "ineligibility_reason": "probe",
    "chain_verified": false,
    "health_streak": -2,
    "last_height": null,
    "served_period": 0,
    "served_total": 0,
    "transport_failures": 0,
    "times": {
      "probes": { "floor_ms": null, "count": 0, "last_ms": null },
      "timed_reads": { "floor_ms": null, "count": 0, "last_secs_ago": null },
      "answers": { "floor_ms": null, "count": 0 }
    },
    "integrity_verdict": null,
    "integrity_height": null
  }
]
```

- `source` is `static` for a provider from the configuration file and
  `marketplace` for one under an agreement (`MARKETPLACE.md`). A
  marketplace provider's `id` is its address, the one on its offer and
  its records; a static provider's is the configured handle.
- `url` is what the Proxy dials: a static provider's configured
  address, or a marketplace provider's tunnel, a loopback port on this
  host. `agreement_id` is the key of a marketplace provider's agreement
  record, null for a static one.
- `ineligibility_reason` says why a provider is out of rotation:
  `probe`, `traffic`, `lag`, or `chain` — the source of its latest
  health signal — or `integrity`, a confirmed divergence
  ([INTEGRITY.md](INTEGRITY.md)), or `relay`, a relay verdict
  ([RELAY_CHECK.md](RELAY_CHECK.md)). When more than one holds, the
  health signal is named first, then `integrity`, then `relay`. It is
  `null` while the provider is
  eligible. A fresh provider reads `probe`: born ineligible, no
  passing probe yet.
- `chain_verified` says the provider passed its last chain-identity
  check. It stays `false` when no `chain_id` is configured.
- `health_streak` is positive for consecutive successes and negative
  for consecutive failures.
- `last_height` is the last successfully decoded block height, or
  `null` before one is observed. Height zero is reported as zero.
- `served_period` counts completed public forwards in the current
  settlement period, the billing basis. A marketplace provider's count
  starts from what its open counter record on the chain already holds,
  so a restart of the LB does not lose the period's count.
  `served_total` counts them since the process started and is never
  reset or seeded: the stats basis.
- `transport_failures` counts public forwarding attempts that produced
  no provider answer, such as connection errors, timeouts, 2xx answers
  without a JSON body, 400 answers without a JSON-RPC body, any other
  status, and incomplete response bodies.
- `times` says how fast the provider answers, in whole milliseconds,
  by what was asked of it. Each `floor_ms` is the fastest answer of
  its group and each `count` is how many times the group holds. A
  group with nothing in it has a `count` of 0 and `null` elsewhere.
  A failure is never a time: a refused connection fails in under a
  millisecond. For probes and client requests a timeout is no time
  either. The times are kept in memory, so every group starts empty
  when the LB starts.
  - `probes` are the `eth_blockNumber` health probes the provider
    answered in about the last hour. `last_ms` is the time of the
    latest answered one, however long ago.
  - `timed_reads` are the relay check's reads, the last `window` of
    them and not the last hour. A read that ran into its timeout
    counts as a time, the timeout itself, since a provider must not
    avoid a verdict by not answering. `floor_ms` is the number the
    relay check judges by. A relay verdict needs a whole window, so
    a `floor_ms` at or above the delay is no verdict while `count`
    is under `window`. `last_secs_ago` is how long ago a timed
    read's time was last recorded. All of it stays empty when the
    relay check is off.
  - `answers` are the client requests the provider answered in about
    the last hour, each timed from sending it to that provider until
    its whole body was read.
- `integrity_verdict` is the last integrity verdict (`match`, `stale`,
  `divergence`, `unknown`) and `integrity_height` the height it was
  given at; both `null` before any round has judged the provider.

## Pinned forward

`POST /node/{id}` on the admin listener forwards one JSON-RPC request
to that provider, ignoring eligibility — the way an operator reaches a
quarantined node and asks it directly. One attempt, no failover: a
provider that does not answer is a 502, not a request moved to another
provider.
The forward changes no state — no health tick, no served count — so
diagnosing a node cannot bill it or readmit it. Refusals — the method
denylist, both size caps, an empty body — get exactly the public
endpoint's answers, so the operator sees what a client would see (and
the admin port is not a way around the denylist). An unknown id is a
404.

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
