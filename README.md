# keychat-relay-ext

`keychat-relay-gas` authorizes paid Nostr events through the existing EventAdmit
gRPC API. It accepts configured legacy sat or stamp rules. The gas template enables
fast durable ticket reservation and groups up to 50 events per CDK 0.18 receive.
The oldest waiting event becomes eligible after 10 seconds. Each mint and unit
can have up to 10,000 outstanding events, including those in flight.
A permit can precede collection. GAS retries uncertain Mint responses with
backoff, isolates spent tickets in mixed batches and reports stalled collection.
Spent inputs without verified wallet custody require manual review. See the
[offline receipt audit](docs/gas-receipt-audit.md) for historical failures.
Omitting the batch configuration preserves synchronous confirmed-receipt
admission. The wallet and queue use one SQLite database owned by one process.
Read the
[batch admission design](docs/gas-batch-admission.md) for bounds and recovery.

`keychat-relay-sas` retains the storage authorization HTTP API and sat size prices.
It does not accept stamp. Explicit `allow_free = true` also permits zero-priced
SAS size ranges; gas still rejects `allow_free`. Both services use strict mint allow-lists and protected
persistent seed configuration; the checked-in TOML files contain no secrets.

Build and verify with:

```sh
cargo check --workspace --all-targets --locked
cargo test -p keychat-relay-ext --locked
```

Tests use loopback-only temporary mints and generated test proofs. Read the
[receiver and data cutover guide](docs/cdk018-cutover.md) before provisioning a
service. Existing CDK 0.11, cashu-wallet SQLite or Redb databases must be preserved
with their matching tools and must never be opened by this new runtime.

## GAS author trust boundary

For admitted kind 1059 events, the GAS stream forwards `author_pubkey` as the raw
32-byte outer signing public key from `EventRequest.event.pubkey`. NIP-42 session
identity is independent. Missing and incorrectly sized keys are omitted.

The upstream relay verifies the canonical event ID and Schnorr signature for
WebSocket events before sending the admission RPC. GAS relies on that verification
and checks the key length. Restrict access to both RPCs to trusted peers.
Consumers should use this metadata for push suppression only from explicitly
trusted GAS sources whose upstream verification path has been verified.

## SAS public upload and download URLs

SAS accepts two optional environment variables, loaded once at startup:

```sh
MEDIA_PUBLIC_UPLOAD_URL=https://example-bucket.s3-accelerate.amazonaws.com
MEDIA_PUBLIC_BASE_URL=https://cdn.example.com
```

- `MEDIA_PUBLIC_UPLOAD_URL` sets the base for the signed PUT `url`. The final
  public host and path participate in SigV4 signing; the service does not replace
  the hostname after signing.
- `MEDIA_PUBLIC_BASE_URL` sets the base for the unsigned GET `access_url`.

Each configured base gets `/<object-key>` appended, preserving an optional path
prefix and accepting a trailing slash. For the example above, an object named
`hash` returns `https://example-bucket.s3-accelerate.amazonaws.com/hash?X-Amz-...`
and `https://cdn.example.com/hash`. SAS does not append the bucket name again.
The variables are independent. An unset or empty variable preserves that field's
existing AWS endpoint URL, including its bucket path. Nonempty values must be
absolute HTTPS URLs without credentials, query parameters or fragments; invalid
configuration fails at startup.

Keep the existing AWS credentials, region and endpoint configuration. Both public
endpoints must serve the configured bucket and object keys. For the accelerate
example, configure `AWS_BUCKET=example-bucket` and enable S3 Transfer Acceleration
on that bucket; configure the CDN origin to serve those same keys. These variables
do not enable AWS acceleration, configure the CDN, move objects, or rewrite URLs
in existing messages. Clients still send the returned upload headers unchanged.

### Download acceleration only

To upload new objects through the ordinary S3 endpoint and return accelerated
download URLs for the same bucket, use:

```sh
AWS_BUCKET=example-bucket
AWS_REGION=us-east-1
AWS_ENDPOINT_URL=https://s3.us-east-1.amazonaws.com
MEDIA_PUBLIC_BASE_URL=https://example-bucket.s3-accelerate.amazonaws.com
```

Leave `MEDIA_PUBLIC_UPLOAD_URL` unset. Enable Transfer Acceleration and the
required upload/public-read permissions on `example-bucket` first. The returned
PUT URL uses the ordinary regional endpoint; `access_url` uses the acceleration
endpoint. Both address the same object in `example-bucket`. Existing messages keep
their saved URLs and require their original storage to remain available.

Verify locally without contacting AWS or reading production credentials:

```sh
cargo test -p keychat-relay-ext --bin keychat-relay-sas --locked
```
