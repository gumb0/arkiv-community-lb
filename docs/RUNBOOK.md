# Running the LB box

**Scope:** operating the deployed LB host — what runs there, where
things live, and the day-to-day commands. The architecture is
[PROXY.md](PROXY.md); the tunnel design is [TUNNELING.md](TUNNELING.md);
how providers join and are paid is [MARKETPLACE.md](MARKETPLACE.md);
the integrity checks are [INTEGRITY.md](INTEGRITY.md).

## What runs where

One compose stack (`compose.yaml` at the repository root) holds every
service on the box: the LB itself, the chain-writer sidecar that signs
its entity writes, and the tunnel server (frps). All three use host
networking. Ports:

- `8545` — the public JSON-RPC endpoint (open to the reverse proxy or
  CDN in front of it, see
  [What the stack leaves to you](#what-the-stack-leaves-to-you))
- `7000` — the frps control channel provider nodes dial (open)
- `9545` — the admin API, loopback only and never opened in the
  firewall; reached from another machine through the reverse proxy or
  an ssh forward ([Day to day](#day-to-day))
- `8560` — the chain-writer sidecar, loopback only; the LB is its only
  client
- tunnel ports, one per marketplace slot from `remote_port_start`
  (`20000`) up — loopback only, bound there by frps itself; the
  firewall's default-deny is the second layer

Machine-local files, all untracked with a tracked `.example` beside
them:

- `config.toml` — the LB config. It holds no secrets.
- `.env` — `ARKIV_RPC_URL` (and `ARKIV_API_KEY` if the endpoint is
  metered) for the reference endpoint, which the LB and the sidecar
  share; a real environment variable beats the file
- `writer.key` — the sidecar's signing key. Compose mounts it into
  the container as a secret, so it never enters the container's
  environment. There is no example file.

[First deployment](#first-deployment) says how to create each, with
the permissions it needs.

One named volume, `lb-state`, holds the LB's hourly stats file
(`stats.file` in the config): the last 31 days of hourly buckets per
provider, saved at every hour and at a stop, which `/stats` serves.
It outlives updates and restarts; `docker compose down -v` removes it,
and the LB then starts without history and says so.

The tunnel server's config, `tunnel/frps.toml`, is tracked as it is:
it holds no secret, since the LB admits each tunnel by a signature,
and nothing that differs between boxes. Its admission route must
match `listen.admin` in `config.toml`.

## What the stack leaves to you

Three things a public endpoint needs are not in this repository, on
purpose: they are solved the same way for any HTTP service, and the
deployment chooses the tools.

- **TLS.** The LB serves plain HTTP on 8545. Put a reverse proxy in
  front of it that terminates TLS and forwards to `127.0.0.1:8545`,
  and open 443 instead of 8545. The LB reads nothing from client
  headers, so the proxy may add or strip what it likes.
- **A DNS name**, for the public endpoint and for the tunnel server.
  Clients need the first; the second goes into `tunnel_server` in
  `config.toml`, and a name there rather than an address is what
  makes a host move free for the providers ([Changes that reach every
  provider](#changes-that-reach-every-provider)). The two are
  separate names when the public one goes through a CDN or a proxy
  elsewhere: the tunnel port is plain TCP, so its name must point
  straight at this box.
- **Rate limiting**, at the same reverse proxy, per client address. The
  LB has no limit of its own on how many requests a client may send or
  how many run at once ([known
  limitations](LIMITATIONS.md#serving)), and the limit is also
  what bounds a provider sending traffic to its own node through the
  public endpoint ([MARKETPLACE.md](MARKETPLACE.md#counting)). Behind
  a CDN, every request reaches the proxy from the CDN's addresses, so
  a limit per connecting address limits nobody. Limit at the CDN, or
  by the client address the CDN passes on in a header, accepted only
  from the CDN's addresses.

Close the LB's port to everything but the proxy or CDN in front of
it. A client that connects to it directly is not rate limited.

- With the reverse proxy on this box, set `public` under `[listen]`
  in `config.toml` to `127.0.0.1:8545`, and leave 8545 closed in the
  firewall.
- With the proxy or a CDN elsewhere, open the port it connects to
  only to its addresses.

The proxy must let through what the LB allows: a request of up to
`max_request_size` (2 MiB), an answer of up to `max_response_size`
(64 MiB), and an answer that takes up to `request_timeout` (30 s).
Some proxies' defaults are lower. The LB answers CORS itself
([ENDPOINT.md](ENDPOINT.md)), so the proxy must not add CORS headers
of its own: a browser refuses an answer that carries them twice.

## First deployment

The host is a Linux machine with a public address, used for this
stack alone. Two cores and 4 GB of memory are enough to start; under
load the cores fill first, so add cores, not memory
([What normal operation costs](#what-normal-operation-costs)). Give
it 80 GB of disk: the images are built on the box, and each update's
build adds to Docker's build cache, which `docker builder prune`
empties.

1. Firewall first: inbound allow TCP 22 and 7000, and deny
   everything else. The public endpoint needs one more port, as
   [What the stack leaves to you](#what-the-stack-leaves-to-you)
   says: 443 with a reverse proxy on this box, or 8545 open only to
   a proxy or CDN elsewhere.
   ICMP is your choice — nothing here depends on ping either way.
2. Install Docker with the compose plugin:
   <https://docs.docker.com/engine/install/>.
3. Clone this repository and create the machine-local files from their
   examples:
   - `cp .env.example .env` — set `ARKIV_RPC_URL` to the Arkiv
     reference endpoint (and `ARKIV_API_KEY` if it is metered).
   - `writer.key` — the sidecar's signing key, as one `0x`-prefixed
     hex line. This is the LB's on-chain identity: the address it
     derives to is what the provider tooling ships, so a new key is a
     new LB. Fund it before the first start, since the first thing
     the LB does is write its listing, and keep it funded
     ([Day to day](#day-to-day)). The sidecar reads the file as uid
     1000, so give it to that uid:

     ```sh
     chown 1000:1000 writer.key && chmod 600 writer.key
     ```

     Root can still edit it, and nobody else on the box can read it.
   - `cp config.example.toml config.toml`. The LB's container runs as
     uid 65534 and reads the file with the permissions it has on the
     host, so it must be world-readable: `chmod 644 config.toml`,
     the usual default for a new file. With `chmod 600` the LB cannot
     read its config and does not start. Then by section:
     - `[health]`: set `chain_id` to the network's chain id (a wrong
       value quarantines every provider).
     - `[marketplace]`: set `wei_per_call` (the price) and
       `tunnel_server` (this box's public address and the frps port);
       the section's other values are defaults. Delete the whole
       section for an LB on static providers alone.
     - `[integrity]` runs the integrity checks; delete it to judge
       providers by their probes alone.
     - `[relay_check]` runs the relay check
       ([RELAY_CHECK.md](RELAY_CHECK.md)) and needs `[integrity]`.
       Keep its `delay` equal to the delay the official endpoint adds
       to a read, and change it when that delay changes. Until the
       official endpoint adds its delay, the check finds only a
       provider that passes requests on to this LB.
4. `docker compose up -d --build` — the first build downloads the base
   images and compiles for a few minutes.
5. Install the systemd unit that stops the stack in order when the host
   shuts down ([Day to day](#day-to-day), "Reboot safety"). Change
   `WorkingDirectory` in it first if the clone is not in
   `/root/arkiv-community-lb`:

   ```sh
   cp deploy/arkiv-lb-stack.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now arkiv-lb-stack
   ```

6. Verify from the box: `curl -s 127.0.0.1:9545/health` and `/nodes`,
   then `docker compose logs lb`. With the marketplace on, the log has
   `listing created` once, and a `discovery` line at every poll.

## Onboarding a provider

With the marketplace on, nothing is done on this box. The operator
follows "Joining the marketplace" in the
[arkiv-community-node](https://github.com/gumb0/arkiv-community-node)
README: a key, an offer, then the tunnel. The LB does the rest, and
each step leaves a line in `docker compose logs lb`:

1. `offer accepted` — the next discovery poll, at most
   `discovery_interval` after the offer, writes an agreement with a
   tunnel port. The provider appears in `/nodes` with `source`
   `marketplace` and its agreement id, ineligible for `probe`.
   `offer waits: the cap is full` instead means every slot is taken;
   the offer is seen again at each poll while it lives.
2. `tunnel admitted` — the operator ran `start-tunnel` and the tunnel
   server let the client in. A refused client reads the reason in its
   own tunnel log; the reasons are under
  [Troubleshooting](#troubleshooting).
3. `admission: the probes passed, the agreement record is extended` —
   the node passed its probes, the integrity check when
   `[integrity]` is configured, and the burst of timed reads when
   `[relay_check]` is, and is in rotation. From here its
   agreement is extended at every refresh while it stays eligible.

The operator has the record's first lifetime, `offer_max_lifetime`
from the acceptance, to get to step 3. If the probes have not passed
by then, the log says `admission: the probes did not pass before the
agreement record expired`. The agreement and its offer are both gone
by then, and the operator posts a new offer. A node found
serving wrong data at admission, or one that gets a relay verdict
there, is logged as such and its agreement is not extended either.

**A static provider** is a node the LB reaches at its own URL, without
the tunnel: the tunnel server admits only clients that hold an
agreement. Add a `[[providers]]` entry with its URL to `config.toml`
and `docker compose restart lb`; it turns eligible after its first
passing probes. Static providers are not paid: settle pays agreements
only. They are checked like any other provider, by the integrity
check and the relay check. So do not list the official endpoint, or
anything that forwards to it, as a static provider with
`[relay_check]` on: it gets a relay verdict and leaves rotation
([RELAY_CHECK.md](RELAY_CHECK.md#the-verdict-and-the-way-back)).

## Day to day

- Logs: `docker compose logs -f lb` (rotation is capped in the compose
  file). Default level is info. For debug detail — a line per
  attempt, per probe, and per timed read with its time — set
  `RUST_LOG=info,lb=debug` in `.env` and apply
  it with `docker compose up -d`; set it back the same way. A
  container that is recreated loses its log: `docker compose up -d`
  after a change to `.env`, `compose.yaml` or the image, and every
  release. Copy the log out first if you need it.
- The admin API has no authentication, so its port stays on loopback
  and closed in the firewall. Its routes:
  - `/health` says that the LB runs and whether its boot window has
    closed.
  - `/nodes` shows each provider's eligibility and the reason when it
    is out, its counts, its last integrity verdict with the height
    it was given at, and how fast it answers (`times`): the fastest
    probe and the fastest client request of the last hour, and the
    fastest of its last timed reads, which the relay check judges by.
  - A JSON-RPC request POSTed to `/node/{id}` is forwarded to that one
    provider, eligibility ignored.
  - `/stats` serves each provider's counts per hour for the last 31
    days ([STATS.md](STATS.md)).
  - `/admission` is the tunnel server's, on this box.

  There are two ways to reach it from another machine:
  - For a service, such as a dashboard's backend or your monitoring:
    a route on the reverse proxy that forwards to `127.0.0.1:9545`,
    behind a bearer token or limited to known client addresses. Pass
    only the routes the service reads, `/nodes`, `/stats` and
    `/health`, and never `/admission`.
  - For a person at a terminal: an ssh forward,
    `ssh -L 9545:127.0.0.1:9545 <box>`, then
    `http://127.0.0.1:9545` locally. It needs no setup and reaches
    every route.
- `config.toml` changes: `docker compose restart lb` — the file is
  mounted in and read at startup; no rebuild. With the marketplace on,
  a stop or a restart writes the counts to the chain first and waits
  for the receipt, which can take a few minutes. Let it finish rather
  than killing the container, or the counts since the last daily write
  are lost.
- `.env` changes (`RUST_LOG`, the reference endpoint):
  `docker compose up -d` — a restart is not enough, the values enter
  the container when it is created. No rebuild either.
- `writer.key` changes: `docker compose up -d` as well — a secret is
  mounted at creation.
- The sidecar's key needs gas for every write, and a dry key stops
  them all: `docker compose logs writer` shows the address at startup,
  and its balance is checked the same way as any account on the
  network. The LB checks it at every refresh and logs `the LB key is
  low on GLM` while it is under `gas_warn_below`.
- The reference endpoint is metered, and the LB, the sidecar and a
  settle run on this box all spend the same key's quota. The LB's
  reads have two knobs: `discovery_interval` (by far the largest
  consumer: each poll is several queries) and
  `health.ref_height_interval`. When the quota runs short, lengthen
  them in that order. A spent quota answers
  429: discovery, lag and integrity checks stop and the refresh cannot
  write, while serving goes on. Agreements then expire one
  `agreement_life` after their last refresh.
- **A lowered lifetime does not shorten records already written.** An
  expiry can only be moved later. After `agreement_life` or
  `listing_life` is lowered, a record written under the old value
  keeps its old expiry, and the refresh leaves it out until that
  expiry is within the new life; from then on it is refreshed to the
  new one. The refresh's log line counts the records left out this
  way as `expiring_later`.
- **Ending an agreement early.** There is no command for it, and a
  shorter `agreement_life` does not do it (above). Delete the record
  through the sidecar, with the agreement id from `/nodes`:

  ```sh
  curl -s -X POST http://127.0.0.1:8560/delete \
    -H 'content-type: application/json' \
    --data '{"entityKey":"0x…"}'
  ```

  The next discovery poll finds the record gone and frees the slot,
  and the next flush closes its counter record with the count it
  holds, so what the provider served is still paid. Ask the operator
  to stop their tunnel.
- Code updates: a release tag, below.
- Reboot safety: the `arkiv-lb-stack` unit (`deploy/`) runs `docker
  compose stop` when the host shuts down, before Docker stops. Compose
  stops the LB first, so it writes its counts while the sidecar is
  still up. Without the unit, a reboot stops every container at once,
  and the counts since the last flush are lost. At boot the unit runs
  `docker compose up -d`, which starts the stack even if it was
  stopped by hand before; `systemctl disable arkiv-lb-stack` keeps it
  down across a reboot.

## What to watch

The stack sends no alerts. Its state is in `/nodes`, its history in
`/stats` and the rest in the log, and none of them tells anybody
unless something reads it. Put these checks into the monitoring you
already run.

| Watch | Check | When it fails |
|---|---|---|
| The public endpoint answers | An `eth_blockNumber` through the public name, from outside | Clients are not served |
| Providers are eligible | The count of eligible providers in `/nodes` | At zero, clients get `no healthy provider` |
| The LB key has gas | `the LB key is low on GLM` in the log | A dry key stops every write; agreements expire one `agreement_life` after the last refresh |
| The reference answers | `could not be read` in the log, and the endpoint's usage page if it is metered | Discovery, the lag check and the integrity checks stop, and the refresh cannot write |
| Writes land | `a refresh did not land`, `a flush batch was not answered` in the log | One line can be a slow chain. Repeated, records are not extended or counts not written |
| Verdicts | `integrity` or `relay` as `ineligibility_reason` in `/nodes` | A provider served wrong data or looks like a relay ([INTEGRITY.md](INTEGRITY.md), [RELAY_CHECK.md](RELAY_CHECK.md)) |
| Settle ran | The output of each run, on the machine that runs it | `PAID BUT NOT RECEIPTED` or `MAY HAVE PAID` needs a person before the next run ([Paying the providers](#paying-the-providers)) |

The checks on the box, as commands:

```sh
# Eligible providers.
curl -s 127.0.0.1:9545/nodes | jq '[.[] | select(.eligible)] | length'

# Providers out by a verdict.
curl -s 127.0.0.1:9545/nodes \
  | jq -r '.[] | select(.ineligibility_reason == "integrity"
      or .ineligibility_reason == "relay") | "\(.id) \(.ineligibility_reason)"'

# The log lines above, over the last hour.
docker compose logs --since 1h lb | grep -E \
  'low on GLM|could not be read|did not land|was not answered'
```

## What normal operation costs

Two meters run while the LB serves: the reference endpoint's quota,
spent by every call that goes through it, the sidecar's writes
included, and the LB key's GLM on Arkiv, spent by the writes. The
reference numbers below were measured on tiramisu in September 2026
(arkiv-reth v0.2.0, a hub key with the default quota of 1,000,000
units a month).

**Reference units.** A head read or a block fetch costs about 10
units, an `arkiv_query` about 100. At the default intervals:

| Read | How often | Units a month |
|---|---|---|
| The Monitor's head read (`ref_height_interval`, 60 s) | every minute | ~440,000 |
| The discovery poll (`discovery_interval`, 5 min): a head read and three queries, for the offers, the agreements and the counter records | 12 an hour | ~2,600,000 |
| The integrity round (`integrity.interval`, 30 min): a block fetch, an entity read and a head read, and once a day a page of keys | 2 an hour | ~170,000 |
| The sidecar's writes (nonce, gas, send, receipt polls per transaction) | hourly and daily | ~7,000 |
| **Total** | | **~3,200,000** |

That is about three times the hub's default quota, and the discovery
poll is four fifths of it. The knobs are `discovery_interval` and then
`ref_height_interval`: discovery at 15 minutes brings the month to
~1.3 million. The size of the fleet changes none of this; a settle run
adds a few hundred units.

**Running a node as the reference** is the other answer, and worth
considering from the first deployment: a node on this box or beside
it, set up like a provider's from the node repository, with its RPC
as `ARKIV_RPC_URL`. Every reference call is then unmetered, the
intervals can stay at their defaults, and the data is the same chain.
What it costs is the node's own disk and keeping it synced: the
reference is the oracle, and a reference that falls behind lets
providers that are just as far behind stay in rotation
([Troubleshooting](#troubleshooting)).

**Gas on Arkiv.** At the 1 gwei floor, with prices measured in
October 2026 against the network's genesis (arkiv-reth v1.0.0). A
write is charged for compute and for storage, and storage is paid for
by lifetime: a record costs about 130,000 gas for a day and about
390,000 for 180 days.

| Write | How often | Gas | GLM a month at the default cap of 90 |
|---|---|---|---|
| The refresh: one extend for the listing and one per eligible provider | hourly | (N + 1) × ~25,000 | ~1.6 |
| The flush: one patch per agreement with a count | daily | N × ~40,000 | ~0.11 |
| A settlement period's end: the record closed and its successor opened | weekly | N × ~450,000 | ~0.18 |
| An acceptance: the agreement record and its first counter record | per provider | ~530,000 | ~0.0005 each |
| **Total** | | | **~1.9** |

A fleet of four spends about a tenth of a GLM a month, a full one about
two; `gas_warn_below` (0.1 GLM) is a month of the first and under two
days of the second, so size it to the fleet. Settle spends its own
key: one receipt per closed counter record (~375,000 gas on Arkiv, at
the chain's maximum lifetime), and the transfers' gas on the payout
chain. Receipts go in batches of 50, which cost about 0.019 GLM each.
The node accepts a transaction only if the key holds its gas limit
times its max fee, which is more than it will spend, so keep about
0.04 GLM in the key per 50 records owed.

**The box.** Measured under load in October 2026 on a two-core
machine: the LB uses little memory whatever is in flight (about 100
MiB), and cheap reads run at thousands a second until the two cores
are full, most of that in the kernel moving each request across the
box twice, once on the client's socket and once on the tunnel's. So
the box wants cores before memory, and a bigger fleet or more clients
means more cores, not a bigger LB. Heavy responses (a page of entities
with payloads) are bounded by the providers' uplinks, the slowest
first ([LIMITATIONS.md](LIMITATIONS.md#health)), not by the box. The
log is the one cost that grows with traffic: one line per request, so
at thousands of requests a second the stack's five 50 MB files hold a
few minutes of history; raise `max-size` in `compose.yaml` if you need
longer.

## Releases and updates

A release is a git tag with its notes on GitHub. Deploy one with

```sh
git fetch --tags && git checkout v0.2.0
docker compose build
docker compose stop lb
docker compose up -d
```

The build takes a few minutes, and the running stack serves meanwhile.
`stop lb` stops the LB alone, which writes its counts while the
sidecar is still up; it can take up to `stop_grace_period` (200 s).
Do not shorten this to `docker compose up -d --build`: when the
sidecar's image changes too, compose replaces the sidecar while the
old LB still runs, and the LB's last write finds no sidecar. The
counts since the last flush are then lost. `up -d` starts the new LB
and replaces the sidecar and the tunnel server only if their images
changed. The tunnel server keeps running through the update, so the
providers' tunnels stay up and the new LB admits them at its first
probes. Nothing on the providers' side changes unless the notes say
so.

What to check, here and after any stop and start of the LB:

1. Before `up -d`, the old LB's log has a `flush patched=N` line
   after `stopping: the counts go to the chain first`, and no `a
   flush batch was not answered` line between them. Note
   `served_period` of a provider or two from `/nodes` before the
   stop, to compare in step 4.
2. The new log has `arkiv-lb started` with the version of the tag,
   and one `agreement adopted` line per agreement.
3. The providers are back: an `eligibility flip` line with
   `eligible=true` for each within the first seconds, and `/nodes`
   shows them eligible. When the tunnel server was restarted too,
   they come back as their tunnels reconnect, a little later, each
   with an `admission: the probes passed` line.
4. `served_period` in `/nodes` is what it was before the stop, or
   higher: the LB reads the counts back from the chain at start.

Before updating, check the config keys the new tag adds or removes:
the LB refuses to start on an unknown key, so a removed one has to
leave `config.toml` first. The release notes say, and
`git diff v0.1.0 v0.2.0 -- config.example.toml` shows every change
between two tags.

Going back is the same commands with the previous tag.

## Changes that reach every provider

Most config changes are a restart and nothing more. Three are not:
each one has a consequence on the providers' side, and the operator
has to know it before making the change.

**Moving the LB to another host.** Copy `config.toml`, `.env` and
`writer.key` to the new box, set `tunnel_server` in `config.toml` to
the new box's address, and start the stack there; the old box is
stopped first, so the two never write with the same key at once. The
LB's identity is its key, so every agreement record and every
provider's admission token stay valid, and the LB patches its listing
with the new address at startup. But each provider's tunnel client
dials the address written into its own `.env` when it joined, so
every operator has to run `./marketplace.sh start-tunnel` again,
which reads the new address from the listing and restarts their
tunnel; the agreement, the token and the port are unchanged. Until
they do, their nodes are unreachable, so announce the move with the
deadline: an agreement expires `agreement_life` (three days) after its
last refresh, and an unreachable provider is not refreshed. A provider
that misses the deadline posts a new offer. If `tunnel_server` is a
DNS name rather than an address, the move needs nothing from the
operators: point the name at the new box and the clients reconnect
on their own.

**Changing the rate.** `wei_per_call` in `config.toml` and a restart;
the LB patches its listing. The new rate applies to offers accepted
from then on. Running agreements keep the rate in their record,
whatever the listing says, and their counter records carry it, so do
not expect the fleet to re-price: a provider moves to the new rate
when its agreement expires and it posts a new offer. With a lowered
rate that is only when the provider leaves and comes back; with a
raised one, operators under agreement may ask to end their agreement
early and re-post ([Day to day](#day-to-day), "Ending an agreement
early").

**A network reset** deletes every record. Before an announced reset,
run settle: what was counted and not paid by then cannot be paid
after. Once the network is back, set `health.chain_id` if the reset
changed it, then `docker compose restart lb`: the LB writes its
listing again and waits for offers, and every provider posts a new
offer with the key it has, once their nodes have followed the reset.
A running LB that was not restarted shows every refresh failing with
a not-found error; that is the symptom, and the restart is the fix.

The hourly stats survive a reset, so `/stats` then mixes both chains.
To start them clean, use these commands instead of the restart:

```sh
docker compose down
docker volume rm arkiv-community-lb_lb-state
docker compose up -d
```

Stop the stack first: the LB saves the file when it stops, so a file
removed while it runs comes back. The stop tries to write the counts
to the chain and can take up to 200 s, which is normal here.

## Paying the providers

Settlement is a separate command, `settle/`, and it is not part of the
stack on this box. Its whole input and output is chain state: the
LB's closed counter records on Arkiv, the transfers on the payout
chain, and the receipts it writes back. It never talks to the LB, and
the LB never waits for it.

**Where it runs.** Anywhere with an endpoint for both chains. Off this
box by preference, an operator's machine included, because the key
that pays exists in the process environment for the length of a run,
and this box faces the internet. Same-box is allowed; then give the
key on the command line of each run, as shown below, and do not store
it in a file on this box.

**What it needs.** The same `.env` at the repository root that the
stack uses, with the settle block filled in: whose records to pay, and
the payout chain's endpoint, chain id and GLM contract. Every field is
documented in `.env.example`. The key is not among them: it is given
on the command line of each run, below. The key's address must hold
three things: the GLM owed, gas on the payout chain for the
transfers, and gas on Arkiv for the receipts. The rehearsal prints
the balances and says which is short. Settle runs on Node 22 with
npm, which the box does not have unless you install it: the stack's
containers bring their own.

**How a run goes.** Rehearse first, always. It reads and prints, signs
nothing and writes nothing:

```
cd settle && npm ci
npm run settle
```

It prints, per provider, what it would pay and for which records,
then the balances it would pay from, and finally any reason it could
not pay: GLM short of what is owed, no gas on the payout chain where
the transfers are made, or no gas on Arkiv where the receipts are
written. Read the ledger, then pay:

```
SETTLE_PRIVATE_KEY=0x... npm run settle -- --pay
```

A run pays every closed record that has no receipt yet, so what it
pays is decided by the chain and not by a flag. A run started after
another has finished pays nobody twice, so a daily cron and a command
run by hand are the same run. Two runs at the same time are not safe:
both read the same records as unpaid and both pay them. Do not start a
run by hand while the cron's run may be going.

**From a cron.** Not on the LB's box: a cron needs the key in a file,
and that box faces the internet. On the machine that runs it: a clone
of this repository with `settle/` installed (`npm ci`) and a `.env`
at its root holding the reference endpoint and the settle block,
nothing else; the key in a file only that user can read; and one
line, here for every day at 06:00:

```
0 6 * * *  cd /home/settle/arkiv-community-lb/settle && SETTLE_PRIVATE_KEY=$(cat /home/settle/.settle.key) npm run settle -- --pay >> /home/settle/settle.log 2>&1
```

Keep the log: it is the only record of a run that paid and could not
write its receipts, below. Rehearse by hand (`npm run settle`, no
key) before the line goes in and after any change to `.env`. How often
the line fires is how often providers are paid; the settlement period
(`settlement_period`, a week) is how much each run finds, so a daily
line pays each provider as soon as its period closes and a weekly one
pays it up to a week later. A run that fails exits 1, which cron does
not report by itself; have the log checked, or mail it.

**When a transfer fails**, nothing is lost: the run says so, moves to
the next provider, and the next run finds those records unpaid.

**When a run says `PAID BUT NOT RECEIPTED` or `MAY HAVE PAID`**, stop
settle, cron included, until this is resolved. Settle reads a record
as unpaid until one of its own receipts names it, so the next run
would pay those records a second time. `PAID BUT NOT RECEIPTED` means
the transfer landed and its receipts were not written. `MAY HAVE PAID`
means the transfer was sent and the run lost sight of it, for example
when the payout endpoint stopped answering; it may have landed.

Keep the output of that run. It names the transaction, and its
rehearsal part lists the provider's records above it. Then write the
missing receipts with the `receipts` command in `settle/`, first
without the key:

```
npm run receipts -- <tx> <record>...
SETTLE_PRIVATE_KEY=0x... npm run receipts -- <tx> <record>...
```

It writes nothing unless the transfer is mined, was sent by the settle
key, and moved exactly what the records are worth to their provider,
and unless none of the records has a receipt yet. If it says the
transfer is not mined, wait and ask again: a `MAY HAVE PAID` transfer
that never lands moved nothing, and the next run pays those records as
usual. Once the receipts are written, `npm run settle` should show
those records as paid.

## Keys

Three secrets exist in this deployment, and the provider tooling ships
the addresses of the first two as network values, like genesis.

| | The LB key | The settle key | The reference API key |
|---|---|---|---|
| What it does | Signs every record the LB writes: the listing, agreements, counter records. Its address is the LB's identity: what the tooling trusts records by | Sends the GLM transfers on the payout chain and writes the receipts on Arkiv, one address on both chains, so a receipt's creator is the transfer's sender | Opens the metered reference endpoint for the LB, the sidecar and settle |
| Where it lives | `writer.key` on this box, mounted into the sidecar as a secret, never in an environment | Given on the command line of each settle run; never on this box | `ARKIV_API_KEY` in `.env` on this box and on the settle machine |
| What it must hold | Gas on Arkiv, for the writes ([Day to day](#day-to-day)) | The GLM owed, and gas on both chains: the payout chain for the transfers, Arkiv for the receipts | Quota ([What normal operation costs](#what-normal-operation-costs)) |
| If it leaks | Anyone can write records as the LB: forge agreements, alter counts. Rotate at once | Anyone can spend the GLM in it, and write receipts that mark records paid. Rotate at once | Anyone can spend the quota. Rotate at the endpoint |
| Rotating it | A new key is a new LB: the tooling ships the new address, every agreement expires unrefreshed, every provider re-onboards with a new offer. Settle the old key's records first. Announce it like a host move | In two steps, below: [Rotating the settle key](#rotating-the-settle-key) | Edit `.env`, then `docker compose up -d` here and nothing on the settle machine beyond its own `.env` |

The provider's key is the operator's own: it posts the offer, signs
the tunnel token and receives the payouts, and the node repository's
README covers it. The admin API has no key; it is loopback-only, and
that is its whole protection, apart from what a route on the reverse
proxy adds ([Day to day](#day-to-day)).

### Rotating the settle key

Settle reads a record as paid when a receipt from its own address
names it, so the new key has to be told about the old one's receipts.

1. Release the provider tooling with the new key's address as the
   settle address and the old one as a previous settle address. A
   provider's `status` then shows the payouts of both keys.
2. On the settle machine, in one change: switch to the new key, and
   add the old key's address to `SETTLE_PREVIOUS_ADDRESSES` in `.env`
   (and set `SETTLE_ADDRESS` to the new address, if it is set). Do
   both before the next run: a run with the new key and without the
   old address pays again every record the old key paid.

## Troubleshooting

Symptom, then where to look.

- **The LB exits at start with `the marketplace agent could not
  start`.** With `[marketplace]` configured, a start reads the LB's
  records from the reference and asks the sidecar for its address, and
  refuses to run without either; compose keeps retrying. Compose does
  not start the LB until the sidecar answers its own health check, so
  a sidecar that is merely slow to come up never shows here; one that
  answered and then died does, as does the hub. A running LB is not
  affected by a hub outage, so do not restart or deploy during one.
  Check `docker compose logs writer`, then `ARKIV_RPC_URL` as below. To bring the endpoint back before the hub does, delete the
  `[marketplace]` section: the LB then serves the static providers
  alone.

- **A provider never turns eligible.** `/nodes` says why in
  `ineligibility_reason`:
  - `probe` — its probes get no answer. Check the tunnel: is there a
    `tunnel admitted` line for it, and what do the operator's
    `./marketplace.sh status` and `status.sh` say. For a static
    provider, check its URL.
  - `chain` — it answered `eth_chainId` with another network; the log
    has a `wrong chain` line with both ids. Check `health.chain_id`
    and the node.
  - `lag` — it is behind the reference beyond the tolerance.
  - `traffic` — client requests to it failed. Only probes bring it
    back, so it recovers by itself once it answers again.
  - `integrity` — a round found it serving data that is not the
    chain's. The `integrity: divergence confirmed` warning holds both
    answers side by side, or says what the provider answered in
    place of the data. It comes back only by passing a later round,
    never by its probes; its agreement is not refreshed while it is
    out.
  - `relay` — none of its last timed reads was faster than the
    official endpoint's delay, so it is taken for a provider that
    forwards requests and runs no node. The `relay check: no timed
    read of a whole window was faster than the delay` warning holds
    the times. It comes back at its first timed read under the delay,
    never by its probes; its agreement is not refreshed while it is
    out ([RELAY_CHECK.md](RELAY_CHECK.md#the-verdict-and-the-way-back)).
    A node whose round trip to the LB is as long as the delay gets
    the same verdict and cannot serve this LB
    ([LIMITATIONS.md](LIMITATIONS.md#relay-check)).
- **A tunnel client is refused.** The operator's tunnel log has the
  reason the LB gave:
  - `no agreement 0x…` — the agreement has expired or was deleted.
    The operator runs `./marketplace.sh status`, and posts a new offer
    if the agreement is gone.
  - `port N requested, agreement assigns M` or `signature was not made
    by the agreement's provider over this agreement id` — the tunnel
    settings are from another agreement or another key. The operator
    runs `./marketplace.sh start-tunnel` again.
  - Every client refused at once: the LB is down or still starting.
    The tunnel server cannot reach the admission route and turns
    everyone away until it answers; the clients retry on their own.
- **`a refresh did not land`.** The line carries the sidecar's error
  and the key's balance. A dry key is the usual cause (`the LB key is
  low on GLM` comes first).
- **`the offers could not be read: this poll's discovery is
  skipped`.** The reference failed the query: an outage, or a spent
  quota (429). Serving is not affected; offers wait for a poll that
  succeeds.
- **A provider stuck far behind stays eligible.** The reference is
  behind as well, or it is unreachable, and lag is judged only against
  it. Check `ARKIV_RPC_URL` and look for `reference unanswered`.
- **`boot window closed with no provider admitted` at start, with no
  `eligibility flip` lines.** Nothing passed its first probes: check the
  tunnels and `health.chain_id`. The line alone is normal after a
  restart of the whole stack: the tunnels come back after the window,
  and the `eligibility flip` lines follow.
- **`reference unanswered: chain head lag goes unchecked`.** Not an
  outage: serving continues, only lag verdicts stop. The line appears
  once per change of state, as does its counterpart `reference
  answered`, and carries the reason the read failed for. Check
  `ARKIV_RPC_URL` and `ARKIV_API_KEY` — a metered endpoint answers 429
  when the key is missing or the quota is spent.
- **Clients get `no healthy provider`.** No provider is eligible;
  `/nodes` says why for each, as above.
- **The LB exits at start.** A config error names the field. A config
  the container cannot read needs `chmod 644 config.toml`, and a
  sidecar that cannot read its key needs `writer.key` owned by uid
  1000 ([First deployment](#first-deployment)).
- **After a crash** (the process killed, an out-of-memory stop, a host
  reboot): Docker starts the LB again, and nothing is to be done by
  hand. Started again, the LB reads its agreements and their open
  counter records back from the chain, so each provider's count
  resumes from what the last flush wrote; the tunnel clients reconnect
  on their own, with no re-onboarding, and `/nodes` fills in within
  the boot window. What is
  lost is the counting since the last flush, daily by default: a
  deliberate stop writes the counts first, a crash cannot. A flush
  that landed but whose answer the crash cut off is read back like any
  other, and nothing is counted twice. If crashes are a pattern, a
  shorter `flush_interval` bounds the loss, at a write per interval.
