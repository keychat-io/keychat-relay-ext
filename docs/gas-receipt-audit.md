# Offline GAS receipt audit

Run the audit against a protected, self-contained SQLite snapshot from a GAS CDK 0.18 wallet. Use an offline snapshot whose contents stay fixed throughout the audit. A database copied without its live WAL may omit committed records. The audit rejects SQLite sidecar files next to the snapshot.

```sh
python3 scripts/audit_gas_receipts.py /path/to/offline-gas-snapshot.sqlite
```

The report contains event counts by currency unit. It counts each receipt once and uses synthetic batch manifests to link member events.

| Field | Local receipt evidence |
| --- | --- |
| `paid` | The event receipt is marked paid. |
| `unresolved` | The event was accepted through batching and has no paid, failed, manual-review, or quarantine record. |
| `legacy` | The event has an unresolved synchronous receipt without a batch acceptance timestamp. |
| `failed` | The event has a durable failure marker for collection. |
| `manual_review` | The event has a durable manual-review marker for a spent input or a failed original receive. |
| `quarantined` | The event belongs to a quarantined batch or has an explicit legacy quarantine marker. |

`failed_with_original` and `manual_review_with_original` count how many receipts in those categories still have a bound original token in the snapshot. Retention establishes which local records remain available for a separate investigation.

The audit checks the SQLite schema and receipt, manifest, and quarantine bindings before producing counts. It opens the snapshot read-only and keeps event IDs, proof identifiers, tokens, relay scopes, and Mint URLs out of its output. The report describes local receipt records. It does not check Mint state, assess recoverability, or move funds. Invalid or unavailable input produces a diagnostic on standard error and a nonzero exit status.

```sh
python3 -B -m unittest discover -s scripts -p 'test_audit_gas_receipts.py'
```
