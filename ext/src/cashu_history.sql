-- CDK 0.18 stores compressed proof Ys as consecutive 33-byte BLOB chunks.
-- Keep this reverse index in the same SQLite transaction as CDK's writes.
CREATE TABLE keychat_transaction_proofs_v1 (
    proof_y BLOB NOT NULL CHECK (typeof(proof_y) = 'blob' AND length(proof_y) = 33),
    transaction_id BLOB NOT NULL CHECK (typeof(transaction_id) = 'blob' AND length(transaction_id) = 32),
    PRIMARY KEY (proof_y, transaction_id)
) WITHOUT ROWID;

CREATE INDEX keychat_transaction_proofs_by_transaction_v1
    ON keychat_transaction_proofs_v1 (transaction_id);

CREATE TRIGGER keychat_transaction_proofs_insert_v1 AFTER INSERT ON transactions
BEGIN
    SELECT RAISE(ABORT, 'invalid CDK transaction identifier bytes')
    WHERE typeof(NEW.id) != 'blob' OR length(NEW.id) != 32
       OR typeof(NEW.ys) != 'blob' OR length(NEW.ys) % 33 != 0;
    INSERT INTO keychat_transaction_proofs_v1 (proof_y, transaction_id)
    WITH RECURSIVE positions(offset) AS (
        SELECT 1 WHERE length(NEW.ys) > 0
        UNION ALL SELECT offset + 33 FROM positions WHERE offset + 33 <= length(NEW.ys)
    )
    SELECT DISTINCT substr(NEW.ys, offset, 33), NEW.id FROM positions;
END;

CREATE TRIGGER keychat_transaction_proofs_update_v1 AFTER UPDATE OF id, ys ON transactions
WHEN OLD.id IS NOT NEW.id OR OLD.ys IS NOT NEW.ys
BEGIN
    SELECT RAISE(ABORT, 'invalid CDK transaction identifier bytes')
    WHERE typeof(NEW.id) != 'blob' OR length(NEW.id) != 32
       OR typeof(NEW.ys) != 'blob' OR length(NEW.ys) % 33 != 0;
    DELETE FROM keychat_transaction_proofs_v1 WHERE transaction_id = OLD.id;
    INSERT INTO keychat_transaction_proofs_v1 (proof_y, transaction_id)
    WITH RECURSIVE positions(offset) AS (
        SELECT 1 WHERE length(NEW.ys) > 0
        UNION ALL SELECT offset + 33 FROM positions WHERE offset + 33 <= length(NEW.ys)
    )
    SELECT DISTINCT substr(NEW.ys, offset, 33), NEW.id FROM positions;
END;

CREATE TRIGGER keychat_transaction_proofs_delete_v1 AFTER DELETE ON transactions
BEGIN
    DELETE FROM keychat_transaction_proofs_v1 WHERE transaction_id = OLD.id;
END;
