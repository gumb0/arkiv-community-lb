# The admin API

**Scope:** the routes on the LB's admin listener, for the operator and
for the services that read them: who may reach them, what each
answers, and every field of the provider view. How the LB works
behind them is [PROXY.md](PROXY.md); the public endpoint is
[ENDPOINT.md](ENDPOINT.md).

| Route | What it answers | Who uses it |
|---|---|---|
| [`GET /health`](#health) | Is the LB up, and has it finished starting | The operator, monitoring |
| [`GET /nodes`](#nodes) | Each provider's state now | The operator, a dashboard's backend |
| [`POST /node/{id}`](#nodeid) | One request to one provider, to diagnose it | The operator |
| [`GET /stats`](#stats) | Counts per provider and hour | A dashboard's backend |
| [`POST /admission`](#admission) | May this tunnel connect | The tunnel server |

## Access

The admin API has no authentication. The listener binds
`listen.admin` from the config, loopback by default
(`127.0.0.1:9545`), and that is its whole protection. Its port stays
closed in the firewall. Nothing on it exists on the public listener.

There are two ways to reach it from another machine:

- **For a service**, such as a dashboard's backend or your
  monitoring: a route on the reverse proxy that forwards to
  `127.0.0.1:9545`, behind a bearer token or limited to known client
  addresses. Pass only the routes the service reads, `/nodes`,
  `/stats` and `/health`, and never `/admission`.
- **For a person at a terminal:** an ssh forward,
  `ssh -L 9545:127.0.0.1:9545 <box>`, then `http://127.0.0.1:9545`
  locally. It needs no setup and reaches every route.

## `/health`

```
GET /health
```

```json
{ "status": "ok", "ready": true }
```

An answer at all says the LB runs. `ready` is `false` during the
boot window after a start and `true` once it has closed: every
healthy provider has had its probe rounds to be admitted
([PROXY.md](PROXY.md#health)). A script that starts the LB can poll
`ready` to know when it serves, in place of a fixed wait.

## `/nodes`

```
GET /nodes
```

A JSON array with one entry per provider in the pool, the configured
ones first in their configured order. It reads the provider entries
on every request; there is no separate snapshot or cache.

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

### Who the provider is

- `source` is `static` for a provider from the configuration file and
  `marketplace` for one under an agreement
  ([MARKETPLACE.md](MARKETPLACE.md)).
- `id` is a marketplace provider's address, the one on its offer and
  its records; a static provider's is the configured handle.
- `url` is what the Proxy dials: a static provider's configured
  address, or a marketplace provider's tunnel, a loopback port on this
  host.
- `agreement_id` is the key of a marketplace provider's agreement
  record, `null` for a static one.

### Whether it is in rotation

- `eligible` says the provider gets client requests.
- `ineligibility_reason` says why a provider is out of rotation:
  `probe`, `traffic`, `lag`, or `chain`, the source of its latest
  health signal; or `integrity`, a confirmed divergence
  ([INTEGRITY.md](INTEGRITY.md)); or `relay`, a relay verdict
  ([RELAY_CHECK.md](RELAY_CHECK.md)). When more than one holds, the
  health signal is named first, then `integrity`, then `relay`. It is
  `null` while the provider is eligible. A fresh provider reads
  `probe`: born ineligible, no passing probe yet.
- `chain_verified` says the provider passed its last chain-identity
  check. It stays `false` when no `chain_id` is configured.
- `health_streak` is positive for consecutive successes and negative
  for consecutive failures.
- `last_height` is the last successfully decoded block height, or
  `null` before one is observed. Height zero is reported as zero.
- `integrity_verdict` is the last integrity verdict (`match`, `stale`,
  `divergence`, `unknown`) and `integrity_height` the height it was
  given at; both `null` before any round has judged the provider.

### What it served

- `served_period` counts completed public forwards in the current
  settlement period, the billing basis. A marketplace provider's count
  starts from what its open counter record on the chain already holds,
  so a restart of the LB does not lose the period's count. It goes on
  past `max_calls_per_period`, where the record stops; a restart
  brings it back to the cap.
- `served_total` counts them since the process started and is never
  reset or seeded: the stats basis.
- `transport_failures` counts public forwarding attempts that produced
  no provider answer, such as connection errors, timeouts, 2xx answers
  without a JSON body, 400 answers without a JSON-RPC body, any other
  status, and incomplete response bodies.

### How fast it answers

`times` says how fast the provider answers, in whole milliseconds,
by what was asked of it. Each `floor_ms` is the fastest answer of its
group and each `count` is how many times the group holds. A group
with nothing in it has a `count` of 0 and `null` elsewhere.

A failure is never a time: a refused connection fails in under a
millisecond. For probes and client requests a timeout is no time
either. The times are kept in memory, so every group starts empty
when the LB starts.

- `probes` are the `eth_blockNumber` health probes the provider
  answered in about the last hour. `last_ms` is the time of the latest
  answered one, however long ago.
- `timed_reads` are the relay check's reads, the last `window` of
  them and not the last hour. A read that ran into its timeout counts
  as a time, the timeout itself, since a provider must not avoid a
  verdict by not answering. `floor_ms` is the number the relay check
  judges by. A relay verdict needs a whole window, so a `floor_ms` at
  or above the delay is no verdict while `count` is under `window`.
  `last_secs_ago` is how long ago a timed read's time was last
  recorded. All of it stays empty when the relay check is off.
- `answers` are the client requests the provider answered in about
  the last hour, each timed from sending it to that provider until
  its whole body was read.

## `/node/{id}`

```
POST /node/{id}
```

Forwards one JSON-RPC request to the provider with that `id`,
ignoring eligibility: the way an operator reaches a quarantined node
and asks it directly.

```sh
curl -s 127.0.0.1:9545/node/node-1 -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}'
```

- **One attempt, no failover.** A provider that does not answer is a
  502, not a request moved to another provider.
- **It changes no state:** no health tick, no served count. Diagnosing
  a node cannot bill it or readmit it.
- **The public endpoint's refusals apply.** A refused method, a
  request over `max_request_size`, an answer over
  `max_response_size` and an empty body get exactly the public
  endpoint's answers ([ENDPOINT.md](ENDPOINT.md)). So the operator
  sees what a client would see, and the admin port is not a way
  around the method denylist.
- An unknown `id` is a 404.

## `/stats`

```
GET /stats?since=2026-10-08T06:00:00Z
```

Serves, per provider and per hour, how many requests the provider
answered and how many attempts at it produced no answer; and, per
hour, the requests the LB answered itself without any provider. It
keeps the last 31 days. `since` is the start of an hour, UTC; without
it every hour kept is served.

The answer's shape, what an hour's bucket means and what a
dashboard's backend does with it are in [STATS.md](STATS.md).

## `/admission`

```
POST /admission
```

This route is the tunnel server's, on the same box: it posts every
login and every new tunnel here, and the LB answers admit or reject
by the signature over the agreement id
([TUNNELING.md](TUNNELING.md)). It is there only when the marketplace
is configured.

It is the one route that decides something, and nothing outside the
box has a reason to call it. A route on the reverse proxy never
carries it.
