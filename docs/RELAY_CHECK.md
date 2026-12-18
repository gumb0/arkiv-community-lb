# Relay check — how a provider that runs no node is found

**Scope:** how the LB tells a provider that runs a node from one that
passes requests on to a public endpoint. Whether a provider's answers
are right is the integrity check's question, in
[INTEGRITY.md](INTEGRITY.md); whether it answers at all is health, in
[PROXY.md](PROXY.md). Vocabulary: a *relay* is a provider that forwards
what it receives to another endpoint and returns that endpoint's answer;
a *timed read* is one request of this check, whose answer time is
measured.

## Why it exists

Providers are paid per request, and the cheapest way to serve a
request is to pass it on: a provider can send every request to the
official Arkiv RPC endpoint and return what comes back. Its answers are
right, so the integrity check passes, and it answers, so health passes.
But it adds nothing to the network. It runs no node, so it can serve
only what the official endpoint serves, and it is down when that
endpoint is down. The community endpoint is there to serve reads
when the official endpoint does not.

A relay is found by its answer times. A node answers from its own
state. A relay's answer waits on the endpoint it forwards to. Once the
official endpoint holds every anonymous read for a fixed delay, a
relay's answers are never faster than that delay. Until it does, the
check measures and cannot tell such a relay from a node.

## What is measured

A timed read is an `arkiv_getEntity` for one entity, sent to one
provider through its tunnel, the way a client's request is forwarded.
The LB measures the time until the whole answer has arrived.

- **Why `arkiv_getEntity`.** It is a read by key that a node answers
  from its state in one lookup, so its time is the round trip and little
  else. A query's time depends on the query.
- **Which entity.** A key from a page of live entities that the
  integrity check reads from the reference. The page is kept for a day,
  so an entity on it can have expired by the time it is asked for; the
  answer is timed all the same. A key is in use by one timed read at a
  time.
- **What the request looks like.** The request a client's SDK sends, in
  the same shape, with no header that marks it. A provider should not be
  able to answer timed reads one way and client traffic another.
- **What counts.** Three cases:
  - An answer counts by its time, whatever it says: whether it is
    right is for the integrity check.
  - A read that runs into its two-second timeout counts as two
    seconds, a slow answer like any other.
  - A connection that fails, or a status that is not the node's
    answer (the tunnel answered in its place), gives no time.

A timed read is not counted as a served request and does not touch the
provider's health.

## When a provider is read

Every healthy provider gets timed reads, each on a schedule of its own:
the wait before the next one is `interval` times a random factor
between 0.5 and 1.5, so with the default of 10 minutes it is 5 to 15
minutes. A provider cannot tell when its next timed read comes. One
that is unhealthy when its timed read is due gets it as soon as it is
healthy again, so a provider cannot skip a timed read by failing its
probes.

The first timed read waits for the page of entities, which the integrity
check reads the first time it checks a provider after a start.

The answer times are kept in memory, so after a start there are none.
So once the page is there, every healthy provider gets a whole window
of timed reads in a row, `admission_interval` apart, and its window is
full within about half a minute with the default values. After that
the schedule above takes over.

A provider from the marketplace gets the same burst when its tunnel
is first admitted, after its probes and its integrity check have
passed, and its agreement record is extended only after the burst. A
provider that leaves the burst with a relay verdict is not extended,
so its record ends with its first lifetime.

The first admitted tunnel of an agreement after a start of the LB
gets the burst too. After a restart of the whole stack the tunnels
come back after the LB has started, and this way each provider's
window is full soon after its tunnel is up. A tunnel that reconnects
later gets no burst: the schedule already reads that provider.

## What the LB keeps

The answer times of each provider's last `window` timed reads. `/nodes`
shows the fastest of them once the window is full, how many the window
holds, and how long ago the last one was recorded, under
`times.timed_reads` ([PROXY.md](PROXY.md#admin-node-view)).

The fastest answer is the number that matters. A node sometimes answers
slowly, when its line or its host is busy, but it also answers fast. A
relay never answers faster than the endpoint behind it.

## The verdict and the way back

`delay` in the config is the delay the official endpoint adds to a
read. A provider gets a **relay verdict** when its window is full and
no time in it is under `delay`: with the default values, six timed
reads in a row that each took 150 ms or more. One slow answer, or
five, is no verdict. The verdict is logged once, as a warning with the
window's times, the delay and the provider's fastest probe of the
last hour.

A provider with a relay verdict is out of rotation: it gets no client
requests, and its agreement record is not refreshed. `/nodes` shows
`relay` as its `ineligibility_reason`.

The timed reads go on while the provider is out, and one answer under
`delay` lifts the verdict at once. A relay to the official endpoint
cannot give that answer, and a node that was slow for a while gives it
at its next timed read. The probes never lift the verdict.

A provider that stops answering is usually taken out by its health
first, and then gets no timed reads.

## A relay to the LB itself

A provider can also pass its requests on to the LB's own public
endpoint, which adds no delay to a client's read. So the public
listener looks for timed reads that come back to it: a request that
asks for an entity and carries the key of a timed read in flight is
held for `delay`, and then served like any other request. The timed
read it belongs to is then as slow as one passed on to the official
endpoint, and the same verdict follows.

The held request is no proof against the provider whose timed read it
names, since anyone can send that key, so it changes nothing by itself
and is only logged.

## What it does not catch

The known ways past the check are listed in
[LIMITATIONS.md](LIMITATIONS.md#relay-check), with the one case where
an honest node gets the verdict.

## Configuration

The `[relay_check]` section of the config turns the check on; it needs
the `[integrity]` section too. The fields are documented in
`config.example.toml`.
