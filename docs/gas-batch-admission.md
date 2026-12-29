# Durable gas admission and batch collection

Gas's checked-in template enables local admission followed by background collection.
A permit means the original ticket has been durably reserved for this event and
relay scope; it does **not** mean funds have already been collected. This accepts
the risk of early admission preceding collection. It adds no remote anti-fraud,
refund, replacement-charge or relay-storage transaction guarantee. SAS retains
its synchronous confirmed-receipt behavior.

## Capacity and timing

The checked-in GAS template uses these settings.

```toml
[batch]
enabled = true
size = 50
max_wait_seconds = 10
max_pending = 10000
stamp_requests_per_minute = 600
stamp_burst = 30
```

Omitting the section preserves synchronous behavior. Explicit TOML values
override the defaults, so a deployed configuration that specifies 100 still
caps the queue at 100 after an upgrade. For compatibility, an explicit cap of
10 to 49 with no batch size retains the old size of 10. Each mint and unit has its
own limit. It counts unique events waiting for collection and events in flight.
Paid events no longer count. Existing accepted event replays remain permitted at
capacity, consume no new ticket, and never reset the original queue age. Free
kinds do not consume tickets. All current allow-list, kind, unit, token bounds,
amount and per-input net-fee checks remain in force. Queue buckets never combine
different mints or units. Aggregate proof count, canonical token bytes and amount
stay within the existing input limits; unusually large tickets can produce a
smaller batch. With 50 ordinary single-proof tickets ready together the worker
can settle them in one merged CDK receive. A partial batch becomes eligible
when its oldest ticket reaches 10 seconds under the template. Worker and
network availability can delay completion beyond that time.

Size each queue for peak arrivals during a slowdown and for the amount of
service you can afford to provide before collection. At 100 new events per
second an empty 10,000-slot queue can absorb at most 100 seconds of a complete
outage. Sustainable throughput still depends on SQLite, wallet and mint
latency. The cap bounds outstanding events only. Definitively failed receipts
free slots, so cumulative losses can exceed the value of one full queue.

## Admission diagnostics

At INFO level every denied EventAdmit emits `gas admission rejected` with
`kind` when available, `event_ref` (the Relay's eight hex digits, or
`unknown`), a fixed `reason` and three booleans. Match time, kind and prefix against
`GRPC rejected event`. Prefixes can collide. These records count attempts,
including retries. They do not establish who sent the event or whether a
wallet deducted funds. A transport failure can precede any GAS decision.

- `clientv2` follows Keychat's discovery convention. At least one outer
  `clientv` tag has a numeric second element of 2 or higher. Anyone can
  supply this tag, and a missing tag cannot rule out a Keychat client.
- `has_cashu` means the ticket field was nonempty, even if parsing failed.
- `has_auth` means the trusted Relay supplied a 32-byte NIP-42 session key.
  GAS does not infer authentication from the outer event's signing key.

| Reason | Meaning |
| --- | --- |
| `missing_ticket` | The Cashu field was absent or empty |
| `malformed_ticket`, `invalid_ticket` | Token parsing or input bounds failed, or proof validation failed |
| `unsupported_payment` | No configured price for the mint, unit and kind |
| `ticket_reused` | A proof is already claimed for another event. Replaying an admitted event remains permitted |
| `insufficient_amount` | Submitted value after fees is below the price. GAS cannot inspect the sender's balance |
| `rate_limited` | The source reached the failed-payment limit |
| `queue_full`, `queue_overloaded` | Queue capacity or per-source congestion control |
| `keyset_unavailable` | Mint keyset metadata is missing or a proof keyset cannot be resolved |
| `backend_unavailable`, `status_unavailable` | Admission or status lookup could not complete |
| `admission_disabled`, `payment_unresolved` | Paid admission disabled or a previous payment remains unresolved |
| `missing_event`, `invalid_event_id` | Malformed RPC request |

The diagnostic excludes ticket material, message contents, full IDs, IPs,
public keys and raw errors. Client replies retain the existing wording.

## Congestion and retries

Pressure is measured independently for each mint and unit. Thresholds are
based on occupancy before accepting a new event.

| Occupancy | New paid events | Collection |
| --- | --- | --- |
| Below 50% | Normal admission | Batch size or oldest ticket deadline |
| 50% to below 80% | Normal admission | Partial batches eligible immediately |
| 80% to below 95% | Throttle unusually busy sources | Continue draining |
| 95% to below 100% | Reduce source budgets further | Continue draining |
| 100% or more | Retry when a slot opens | Continue draining |

During congestion, budgets apply to new admissions using the relay's NIP-42
session key and client IP when available. The IP budget is larger to allow for
shared networks. The outer event signing key is independent of the session.
Only trusted relays should reach GAS. Ensure proxies supply the actual client
address to the relay. With neither identity available the hard queue limit
still applies. The source limiter uses temporary process-local hashes.
It keeps up to 10,000 keys and 10,000 IP entries and expires idle entries
after a minute on the next sweep. If a map fills, the other budget and
the hard capacity still apply to new sources. Falling below 80% resets
the congestion episode for that queue.

| Source | At 80%, burst / refill per minute | At 95%, burst / refill per minute |
| --- | --- | --- |
| Authenticated session key | 30 / 60 | 10 / 30 |
| Client IP | 120 / 240 | 60 / 120 |

On a congestion rejection, back off and retry the same event and ticket.
Queue saturation and infrastructure failures do not count as invalid tickets
for the GAS payment failure limit. GAS applies IP penalties only to a valid
relay-supplied IP address. IPv4 and its IPv4-mapped IPv6 representation share
one budget. Previously admitted events and free kinds
bypass queue pressure checks. Each upward threshold crossing reports the
mint bucket, unit, pending count, assigned count, capacity and age of the
oldest unassigned ticket. These logs contain no client or ticket identifiers.
When retries occur, the one-minute GAS summary separates queue-full, source
throttle and backend-unavailable counts. Enable info-level logging to see it.
The default warning level includes pressure transitions.

## Storage and ordering

The existing CDK SQLite KV store, protected owner marker, seed and fixed scope
remain the sole state owners. There is one process and one serialized background
wallet worker. No new service, database or per-message spawned retry task exists.
Original ticket material is stored only in protected wallet state and is never
included in service logs. Protect and back up the database, owner file and seed
together.

Each queue keeps a count that includes in-flight events and an ordered set of
unassigned events. The in-memory entries contain scheduling data and input
sizes. The full tickets stay in SQLite until needed. The scheduler rotates
between ready queues and limits each turn to one new batch. As long as
settlement progresses it can continue immediately. An unresolved wallet
operation takes priority, with a one-second retry delay that new admissions
cannot bypass.

Admission has a local registration lock, separate from the wallet network
gate. It uses cached keyset metadata and CDK's pure fee calculation. Unknown or
ambiguous keysets reject retryably and request refresh by the bounded worker,
outside the local lock. Startup performs local reconstruction before serving;
metadata warmup and legacy-operation network recovery run in the background.
Neither a cached new admission nor an accepted replay waits for a stalled swap,
wallet status request or recovery network operation.

The event receipt (including original token and accepted timestamp) is written
before canonical proof claims, and all claims must be durable before a permit.
A failed or cancelled write marks the local index for reconstruction. Startup or
the next registration scans receipts, completes partial claims without replacing
another event's owner, and rebuilds a small unfinished-work index. New admissions
use that index and direct receipt/claim lookups, not a scan of historical receipts.
Proof claims use canonical Ys, so alternate A/B encodings cannot spend another
event's reservation.

### Transaction lookup

The first GAS startup with this version adds a reverse index to the same
CDK 0.18 SQLite file. Plan for extra disk space and one pass over existing
transactions. The index maps each compressed proof Y to every associated
transaction ID, including partial matches and failed transactions. CDK reads
the candidate rows by ID. The receiver still checks the mint, input set,
transaction state and recovery evidence before deciding whether to collect.
An index hit alone never authorizes payment.

The initial backfill and trigger installation run in a single transaction.
Subsequent CDK inserts, changes and deletes update the index in the same
SQLite transaction as the wallet write. Back up the complete wallet database
with its ownership marker. Do not edit the index separately. Recheck the
transaction schema and proof encoding before upgrading CDK. SAS does not
install this index.

### Batch persistence

Before network collection, an immutable `gas_batch_<digest>` receipt records the
fixed member IDs, union of original proofs, mint, unit and checked total price.
Its namespace cannot collide with the 64-hex real event IDs. This manifest is
written before member assignments. Reconstruction validates the exact member
originals and union and completes partial assignments. A member cannot belong to
two manifests. Proof claims stay owned by original events; the batch validates
those fixed owners instead of replacing their claims. Successful batch receipt
state is persisted before marking member receipts paid. A crash during member
finalization resumes those updates without another collection.

## Recovery and failures

Synthetic batches reuse the current receipt/original-token binding, CDK saga,
exact input matching and recovered-output custody guards. An uncertain receive
recovers the original operation; it never swaps a replacement ticket or counts
SPENT alone as collection. Empty restore, mixed/PENDING state, missing recovery
plans and unreachable mints remain unresolved. One uncertain wallet operation
can delay further collection, while local admission remains available up to the
queue bound.

### Missing wallet outputs

An incoming CDK transaction can be marked Completed after a recovery that
found spent inputs and restored no outputs. GAS still requires the expected
proofs in its wallet to mark the batch paid. A sender or another holder of
the original tickets can spend them between admission and collection. A
Mint's SPENT response alone cannot identify the recipient. Clients should
keep status checks separate from reclaim and avoid reclaiming an admitted
ticket while collection can still be in progress.

For an unresolved batch, GAS checks for one matching completed receive,
the original members and recovery plan, no outstanding wallet operation or
reservations, no local inputs or expected outputs, and a fresh Mint response
confirming every exact input spent. If all checks pass, GAS records the batch
for manual review in the same wallet's `keychat-gas-quarantine-v1` KV namespace
before removing it from scheduling and pending capacity. This also applies to
eligible batches reconstructed from older receipts. Reopening the database
honors durable review records without another swap. Original receipts, proof
claims and event replay permissions survive. The record grants no paid
status, refund, replacement charge or separate collection of members.

Investigate `gas batch quarantined for manual review` against the protected
wallet records. The logged `batch_ref` is the first 12 hex characters after
`gas_batch_`. Use the full manifest and transaction binding for verification.
On restart, `gas batches require manual collection review` gives the count.
Keep the original database, its owner marker and seed together.
Compare the batch, transaction and expected outputs before deciding how to
account for the discrepancy. Do not clear claims or edit the paid flags.
Partial custody, an unavailable Mint or uncertain proof states require
further reconciliation and cannot release a slot through this path.

### Worker health

Only one settlement worker may own a wallet. A monitor reads in-memory
progress independently of the wallet and registration locks. A worker panic
that unwinds triggers reconstruction from durable state before the next
attempt. An alert never starts a second worker or cancels an in-flight
database write.

| Log message | Trigger | What to check |
| --- | --- | --- |
| `gas batch worker attempt stalled` | One turn without progress for 60 seconds | Mint reachability, rate budget and SQLite latency |
| `gas collection stalled with payments pending` | Pending work with no successful collection for `max_wait_seconds + 60` seconds | Recovery warnings, Mint availability and pending counts |

Each alert repeats at most once every five minutes during a continuous
stall. New arrivals cannot reset the collection timer. The timer covers
the whole wallet, so one busy Mint can mask a delay at another. Use the
per-Mint queue pressure logs alongside these alerts. Route the log messages
through the deployment's alerting system.

### Definitive failures

A failed batch may collect each original member separately only after the batch
is definitively resolved. The evidence is either an exact scoped CDK Failed
transaction with compensated saga/reservations/inputs, or a typed definitive CDK
local preparation error plus the existing complete no-request evidence (no
related transaction, saga, input rows or recovery outputs). There is no
error-string matching or manual uncertain-saga clearing. Only that recorded
failed parent is exempted from a child's overlap check. Invalid original members
remain accepted-but-failed with a durable failure record; good original members
can collect. A replay preserves the earlier permit even for a failed collection
and never consumes a new token.

Old confirmed per-event receipts retain their permits. Old unresolved
synchronous receipts retain their original recovery semantics and are recovered
separately, never converted into accepted queue admissions. Disabling batching
refuses startup if asynchronous collection/finalization is outstanding. After
all asynchronous work is resolved, accepted replays still retain their permits.
Rolling this database back to an older binary that does not understand batch
metadata is unsupported; it could collect member originals a second time.

## Mint request budget

In batch mode each Mint HTTP attempt uses an independent client. A cancelled
request cannot leave a pooled connection blocking the next swap or metadata
refresh. The HTTP deadline is `timeout_ms` (10 seconds in the template),
capped at 30 seconds. Rate-limit waiting is bounded separately by one
refill interval plus one second. Metadata, swaps, state checks and recovery
share the wallet's rate budget. A full recovery can involve several requests.
Timeouts and HTTP 408, 429 or 5xx responses to a swap leave its outcome
uncertain, even when the response body describes a definitive rejection.
The worker reconciles the original operation on a subsequent turn.
An ambiguous replay followed by UNSPENT
cannot cancel the operation. A partial or malformed restore keeps recovery
pending.

The template configures the Stamp wallet's CDK HTTP limiter with a refill of
600 requests per minute and a burst of 30. A full bucket can permit up to 630
requests over a minute. Check the mint's budget before applying these values.
An HTTP request can fetch metadata or settle many tickets. Legacy sat wallets
and SAS retain CDK's default budget. Cached admission does
not perform info/key refresh. Structured redacted logs distinguish accepted
queue count, collected event count/net amount by mint/unit, pending work and
unresolved/definitive collection failures; original synchronous metrics retain
their existing meaning.

## Testing

Local tests use generated proofs, a loopback mint, CDK receive and recovery,
and temporary SQLite files. The regular suite covers deadline and capacity
boundaries, key rotation, congestion and recovery after interrupted writes.
It also exercises silent metadata and swap endpoints on the production
worker, delayed settlement, incomplete recovery, lost quarantine write
acknowledgements, offline reconstruction and worker panic recovery.
The concurrent GAS handler test enables the template's Stamp HTTP budget.

Run the separate capacity test from the repository root with:

```sh
cargo test -p keychat-relay-ext --bin keychat-relay-gas --locked --offline \
  stamp_queue_admits_rebuilds_and_settles_10000 -- --ignored --nocapture
```

It fills the wallet queue with 32 concurrent submissions, checks overflow
and replay, reopens SQLite, and drains 10,000 single-proof tickets. It checks
each event against its transaction, all 200 swaps and the unspent balance.
This test bypasses source throttling and disables the test wallet's HTTP
limiter to isolate queue capacity and settlement correctness. Its timings
do not predict production throughput.
