#!/usr/bin/env python3
"""Count local GAS receipt outcomes from a standalone SQLite snapshot."""

import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
from uuid import UUID


RECEIPTS = "keychat-receipts-v1"
QUARANTINE = "keychat-gas-quarantine-v1"
LEGACY_QUARANTINE = "keychat-gas-legacy-quarantine-v1"
SPENT_INPUT_REVIEW = "spent original input requires manual collection review"
FAILED_RECEIVE_REVIEW = "failed original receive requires manual collection review"
HEX_ID = re.compile(r"[0-9a-f]{64}")
PROOF_Y = re.compile(r"0[23][0-9a-f]{64}")
UNITS = {"sat", "stamp"}
COUNTS = (
    "paid", "unresolved", "legacy", "failed", "failed_with_original",
    "manual_review", "manual_review_with_original", "quarantined",
)


class AuditError(ValueError):
    """An input problem with a fixed diagnostic safe to print."""


def require(condition, message):
    if not condition:
        raise AuditError(message)


def decode_row(data):
    def unique_object(pairs):
        result = dict(pairs)
        require(len(result) == len(pairs), "duplicate JSON field in GAS storage")
        return result

    require(isinstance(data, bytes), "invalid GAS storage value")
    row = json.loads(data, object_pairs_hook=unique_object)
    require(isinstance(row, dict), "invalid GAS storage record")
    return row


def is_u64(number):
    return type(number) is int and 0 <= number < 2**64


def is_hex_id(value):
    return isinstance(value, str) and HEX_ID.fullmatch(value) is not None


def binding_hash(*fields):
    digest = hashlib.sha256()
    for field in fields:
        data = field.encode() if isinstance(field, str) else field
        digest.update(len(data).to_bytes(8, "big"))
        digest.update(data)
    return digest.hexdigest()


def read_receipt(scope, key, data):
    row = decode_row(data)
    mint, unit = row.get("mint"), row.get("unit")
    ys = row.get("input_ys")
    amount, price = row.get("amount"), row.get("price")
    paid, failure, queued = row.get("paid"), row.get("failure"), row.get("queued_at")
    members = row.get("members")
    require(
        row.get("event") == key and bool(scope)
        and isinstance(mint, str) and bool(mint)
        and isinstance(unit, str) and unit in UNITS
        and is_u64(amount) and is_u64(price) and 0 < price <= amount
        and type(paid) is bool
        and (failure is None or (isinstance(failure, str) and failure and not paid))
        and (queued is None or is_u64(queued))
        and isinstance(ys, list) and bool(ys)
        and all(isinstance(y, str) and PROOF_Y.fullmatch(y) for y in ys)
        and ys == sorted(set(ys))
        and row.get("fingerprint") == binding_hash(mint, ",".join(ys)),
        "invalid GAS receipt",
    )
    if members is None:
        require(is_hex_id(key), "invalid GAS event key")
    else:
        require(
            isinstance(members, list) and bool(members)
            and all(is_hex_id(member) for member in members)
            and len(set(members)) == len(members)
            and row.get("batch_id") is None and queued is None
            and key == "gas_batch_" + binding_hash(scope, mint, unit, ",".join(sorted(members))),
            "invalid GAS batch manifest",
        )
    original = row.pop("original", None)
    if original is not None:
        require(isinstance(original, dict), "invalid original GAS receipt")
        token = original.get("token")
        require(
            isinstance(token, str) and token.startswith(("cashuA", "cashuB"))
            and original.get("scope") == scope
            and original.get("binding") == binding_hash(
                "original-receive-v1", scope, key, mint, unit, ",".join(ys),
                row["fingerprint"], amount.to_bytes(8, "big"), price.to_bytes(8, "big"), token,
            ),
            "invalid original GAS receipt binding",
        )
    row["has_original"] = original is not None
    return row


def check_quarantine(batch, key, record):
    saga_id = record.get("saga_id")
    require(isinstance(saga_id, str), "invalid GAS quarantine record")
    try:
        transaction_id = UUID(saga_id).hex.encode("ascii").hex()
    except ValueError:
        raise AuditError("invalid GAS quarantine record") from None
    net = record.get("net_amount")
    require(
        batch is not None and batch.get("members") is not None
        and batch.get("recovery_attempted") is True
        and isinstance(batch.get("recovery_outputs"), list) and bool(batch["recovery_outputs"])
        and not batch["paid"] and batch.get("failure") is None
        and record.get("reason") == "spent_inputs_missing_custody"
        and record.get("batch_id") == key and record.get("receipt_fingerprint") == batch["fingerprint"]
        and record.get("transaction_id") == transaction_id
        and batch.get("transaction_id") in (None, transaction_id)
        and is_u64(net) and batch["price"] <= net <= batch["amount"]
        and is_u64(record.get("observed_at")),
        "invalid GAS quarantine record",
    )


def summarize(receipts, quarantine, isolated):
    owners = {}
    for (scope, key), batch in receipts.items():
        if batch.get("members") is None:
            continue
        require(batch["has_original"], "missing original GAS batch receipt")
        members = []
        for member_id in batch["members"]:
            identity = (scope, member_id)
            member = receipts.get(identity)
            require(
                identity not in owners and member is not None
                and member.get("members") is None and member.get("queued_at") is not None
                and member["has_original"] and member.get("batch_id") in (None, key)
                and (member["mint"], member["unit"]) == (batch["mint"], batch["unit"]),
                "invalid GAS batch membership",
            )
            owners[identity] = (scope, key)
            members.append(member)
        require(
            batch["amount"] == sum(member["amount"] for member in members)
            and batch["price"] == sum(member["price"] for member in members)
            and batch["input_ys"] == sorted(y for member in members for y in member["input_ys"]),
            "invalid GAS batch aggregate",
        )

    for identity, record in quarantine.items():
        check_quarantine(receipts.get(identity), identity[1], record)
    for identity, record in isolated.items():
        row = receipts.get(identity)
        require(
            row is not None and not row["paid"] and row["has_original"]
            and all(row.get(field) is None for field in
                    ("members", "queued_at", "batch_id", "failure", "transaction_id"))
            and row.get("recovery_attempted") is True
            and isinstance(row.get("recovery_outputs"), list) and bool(row["recovery_outputs"])
            and record.get("reason") == "spent_inputs_missing_custody"
            and record.get("receipt_digest") == row["receipt_digest"]
            and is_u64(record.get("observed_at")) and record["observed_at"] > 0,
            "invalid legacy quarantine record",
        )

    counts = {}
    for identity, receipt in receipts.items():
        if receipt.get("members") is not None:
            continue
        parent, batch_id = owners.get(identity), receipt.get("batch_id")
        require(batch_id is None or (parent and batch_id == parent[1]), "missing GAS batch manifest")
        totals = counts.setdefault(receipt["unit"], dict.fromkeys(COUNTS, 0))
        failure = receipt.get("failure")
        if parent in quarantine or identity in isolated:
            require(not receipt["paid"] and failure is None, "inconsistent GAS quarantine member")
            totals["quarantined"] += 1
        elif receipt["paid"]:
            totals["paid"] += 1
        elif failure is not None:
            category = (
                "manual_review"
                if failure in (SPENT_INPUT_REVIEW, FAILED_RECEIVE_REVIEW)
                else "failed"
            )
            totals[category] += 1
            totals[category + "_with_original"] += receipt["has_original"]
        else:
            category = "legacy" if receipt.get("queued_at") is None else "unresolved"
            totals[category] += 1
    return counts


def standalone_snapshot(path):
    require(path.is_file(), "snapshot is unavailable")
    for suffix in ("-wal", "-shm", "-journal"):
        require(not os.path.lexists(str(path) + suffix), "snapshot has SQLite sidecar files")
    stat = path.stat()
    return stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns


def audit(snapshot):
    path = Path(snapshot).resolve(strict=True)
    original_stat = standalone_snapshot(path)
    receipts, quarantine, isolated = {}, {}, {}
    # Immutable mode is appropriate only for offline snapshots and prevents
    # SQLite from opening or creating sidecar files.
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)) as database:
        database.execute("PRAGMA query_only = ON")
        require(
            database.execute("PRAGMA quick_check(1)").fetchall() == [("ok",)],
            "snapshot failed SQLite integrity check",
        )
        require(
            database.execute(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' "
                "AND name IN ('kv_store', 'keychat_transaction_proofs_v1')"
            ).fetchone() == (2,),
            "snapshot lacks the GAS wallet schema",
        )
        for namespace, scope, key, data in database.execute(
            "SELECT primary_namespace, secondary_namespace, key, value FROM kv_store "
            "WHERE (primary_namespace = ? AND secondary_namespace NOT IN ('proof-claims', 'sas-storage')) "
            "OR primary_namespace IN (?, ?)",
            (RECEIPTS, QUARANTINE, LEGACY_QUARANTINE),
        ):
            require(isinstance(scope, str) and isinstance(key, str), "invalid GAS storage key")
            identity = (scope, key)
            table = {RECEIPTS: receipts, QUARANTINE: quarantine, LEGACY_QUARANTINE: isolated}[namespace]
            require(identity not in table, "duplicate GAS storage key")
            table[identity] = (
                read_receipt(scope, key, data) if namespace == RECEIPTS else decode_row(data)
            )
            if namespace == RECEIPTS:
                table[identity]["receipt_digest"] = binding_hash(scope, key, data)
    require(standalone_snapshot(path) == original_stat, "snapshot changed during the audit")
    return summarize(receipts, quarantine, isolated)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", help="path to a self-contained, offline GAS SQLite snapshot")
    arguments = parser.parse_args()
    try:
        counts = audit(arguments.snapshot)
    except AuditError as error:
        print(f"GAS receipt audit failed. {error}.", file=sys.stderr)
        return 1
    except (OSError, ValueError, sqlite3.Error, RecursionError):
        print("GAS receipt audit failed. Snapshot or GAS storage could not be read.", file=sys.stderr)
        return 1
    print(json.dumps({"units": counts}, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
