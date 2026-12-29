from contextlib import closing
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

import audit_gas_receipts as gas


SCOPE = "wss://private-relay.invalid"
MINT = "https://private-mint.invalid"
TOKEN = "cashuBprivate-original-token"
SAGA_ID = "0b38a03a-16a6-436b-a57b-b7f7797410b7"
TRANSACTION_ID = SAGA_ID.replace("-", "").encode("ascii").hex()


def event_id(number):
    return f"{number:064x}"


def add_original(row):
    row["original"] = {
        "scope": SCOPE,
        "token": TOKEN,
        "binding": gas.binding_hash(
            "original-receive-v1", SCOPE, row["event"], MINT, row["unit"],
            ",".join(row["input_ys"]), row["fingerprint"],
            row["amount"].to_bytes(8, "big"), row["price"].to_bytes(8, "big"), TOKEN,
        ),
    }


def receipt(number, unit="stamp", queued=True, original=True, **state):
    ys = [f"02{number:064x}"]
    row = {
        "event": event_id(number), "mint": MINT, "unit": unit, "input_ys": ys,
        "fingerprint": gas.binding_hash(MINT, ",".join(ys)), "amount": 2,
        "price": 1, "paid": False, "queued_at": 100 if queued else None, **state,
    }
    if original:
        add_original(row)
    return row


def manifest(children, **state):
    unit = children[0]["unit"]
    members = sorted(child["event"] for child in children)
    ys = sorted(y for child in children for y in child["input_ys"])
    row = {
        "event": "gas_batch_" + gas.binding_hash(SCOPE, MINT, unit, ",".join(members)),
        "members": members, "mint": MINT, "unit": unit, "input_ys": ys,
        "fingerprint": gas.binding_hash(MINT, ",".join(ys)),
        "amount": sum(child["amount"] for child in children),
        "price": sum(child["price"] for child in children), "paid": False, **state,
    }
    add_original(row)
    return row


class GasAuditTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.snapshot = Path(directory.name) / "private database ?#.sqlite"
        with closing(sqlite3.connect(self.snapshot)) as database, database:
            database.executescript(
                """
                CREATE TABLE kv_store (
                    primary_namespace TEXT NOT NULL,
                    secondary_namespace TEXT NOT NULL,
                    key TEXT NOT NULL,
                    value BLOB NOT NULL,
                    PRIMARY KEY (primary_namespace, secondary_namespace, key)
                );
                CREATE TABLE keychat_transaction_proofs_v1 (proof_y BLOB, transaction_id BLOB);
                """
            )

    def insert(self, namespace, scope, key, value):
        with closing(sqlite3.connect(self.snapshot)) as database, database:
            database.execute("INSERT INTO kv_store VALUES (?, ?, ?, ?)", (namespace, scope, key, value))

    def save_receipts(self, *rows):
        for row in rows:
            self.insert(gas.RECEIPTS, SCOPE, row["event"], json.dumps(row).encode())

    def run_audit(self, filename=None):
        return subprocess.run(
            [sys.executable, "-B", str(Path(gas.__file__)), str(filename or self.snapshot)],
            capture_output=True, text=True, check=False,
        )

    def test_counts_receipts_without_counting_manifests_or_changing_snapshot(self):
        paid, unassigned = receipt(1, paid=True), receipt(2)
        failed = receipt(3, failure="original payment definitively rejected")
        review, sibling = receipt(4, failure=gas.SPENT_INPUT_REVIEW), receipt(5)
        failed_receive_review = receipt(10, failure=gas.FAILED_RECEIVE_REVIEW)
        isolated_batch = manifest(
            [review, sibling, failed_receive_review], failure="collecting eligible members",
        )
        review["batch_id"] = isolated_batch["event"]
        sibling["batch_id"] = isolated_batch["event"]
        failed_receive_review["batch_id"] = isolated_batch["event"]
        left, right = receipt(6), receipt(7)
        quarantine_batch = manifest(
            [left, right], recovery_attempted=True, recovery_outputs=[["out", 2]],
        )
        left["batch_id"] = quarantine_batch["event"]
        legacy = receipt(8, "sat", queued=False, original=False)
        failed_no_original = receipt(9, "sat", queued=False, original=False, failure="failed")
        self.save_receipts(
            paid, unassigned, failed, review, sibling, left, right, legacy, failed_no_original,
            isolated_batch, quarantine_batch, failed_receive_review,
        )
        self.insert(
            gas.QUARANTINE, SCOPE, quarantine_batch["event"], json.dumps({
                "reason": "spent_inputs_missing_custody",
                "batch_id": quarantine_batch["event"],
                "receipt_fingerprint": quarantine_batch["fingerprint"],
                "saga_id": SAGA_ID, "transaction_id": TRANSACTION_ID,
                "net_amount": 2, "observed_at": 200,
            }).encode(),
        )
        self.insert(gas.RECEIPTS, "proof-claims", "raw-proof-claim", b"raw owner ID")
        self.insert(gas.RECEIPTS, "sas-storage", "sas-receipt", b"excluded")
        before = self.snapshot.read_bytes(), self.snapshot.stat().st_mtime_ns
        result = self.run_audit()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertEqual(json.loads(result.stdout), {"units": {
            "stamp": {
                "paid": 1, "unresolved": 2, "legacy": 0, "failed": 1,
                "failed_with_original": 1, "manual_review": 2,
                "manual_review_with_original": 2, "quarantined": 2,
            },
            "sat": {
                "paid": 0, "unresolved": 0, "legacy": 1, "failed": 1,
                "failed_with_original": 0, "manual_review": 0,
                "manual_review_with_original": 0, "quarantined": 0,
            },
        }})
        for private in (SCOPE, MINT, TOKEN, TRANSACTION_ID, quarantine_batch["event"]):
            self.assertNotIn(private, result.stdout)
        self.assertEqual(before, (self.snapshot.read_bytes(), self.snapshot.stat().st_mtime_ns))
        self.assertEqual(list(self.snapshot.parent.iterdir()), [self.snapshot])

    def assert_closed(self, result, *private_values):
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("GAS receipt audit failed", result.stderr)
        for value in (str(self.snapshot), SCOPE, MINT, TOKEN, *private_values):
            self.assertNotIn(value, result.stderr)

    def test_legacy_marker_only_counts_the_bound_original(self):
        old = receipt(1, queued=False, recovery_attempted=True, recovery_outputs=[["out", 2]])
        other = receipt(2, queued=False, recovery_attempted=True, recovery_outputs=[["out", 2]])
        self.save_receipts(old, other)
        marker = json.dumps({
            "reason": "spent_inputs_missing_custody", "observed_at": 123,
            "receipt_digest": gas.binding_hash(SCOPE, old["event"], json.dumps(old).encode()),
        }).encode()
        self.insert(gas.LEGACY_QUARANTINE, SCOPE, old["event"], marker)
        counts = gas.audit(self.snapshot)["stamp"]
        self.assertEqual((counts["legacy"], counts["quarantined"], counts["paid"]), (1, 1, 0))
        self.insert(gas.LEGACY_QUARANTINE, SCOPE, other["event"], marker)
        self.assert_closed(self.run_audit(), other["event"])

    def test_missing_snapshot_and_sidecars(self):
        missing = self.snapshot.parent / "protected-name.sqlite"
        self.assert_closed(self.run_audit(missing), str(missing))
        self.assertFalse(missing.exists())
        sidecar = Path(str(self.snapshot) + "-wal")
        sidecar.write_bytes(b"offline WAL fixture")
        self.assert_closed(self.run_audit())
        self.assertEqual(sidecar.read_bytes(), b"offline WAL fixture")

    def test_inconsistent_batch_rejects_entire_report(self):
        valid = receipt(1)
        incomplete_manifest = manifest([receipt(2)])
        self.save_receipts(valid, incomplete_manifest)
        self.assert_closed(self.run_audit(), valid["event"], incomplete_manifest["event"])

    def test_modified_original_rejects_entire_report(self):
        modified = receipt(1)
        modified["original"]["token"] = "cashuBchanged-private-token"
        self.save_receipts(modified)
        self.assert_closed(self.run_audit(), modified["original"]["token"])

    def test_quarantine_without_manifest_rejects_entire_report(self):
        self.save_receipts(receipt(1))
        self.insert(gas.QUARANTINE, SCOPE, "private-record-key", json.dumps({
            "saga_id": SAGA_ID,
        }).encode())
        self.assert_closed(self.run_audit(), SAGA_ID, "private-record-key")

    def test_unrelated_sqlite_schema_fails_closed(self):
        unrelated = self.snapshot.parent / "unrelated.sqlite"
        with closing(sqlite3.connect(unrelated)) as database, database:
            database.execute("CREATE TABLE example (key BLOB)")
        self.assert_closed(self.run_audit(unrelated), str(unrelated))


if __name__ == "__main__":
    unittest.main()
