//! SQLite lookups around CDK 0.18's transaction history. CDK owns the rows.
use super::{MintUrl, TransactionId};
use parking_lot::Mutex;
use rusqlite::{params, Connection, TransactionBehavior};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};

pub(super) struct TransactionHistory(Arc<Mutex<Connection>>);

impl TransactionHistory {
    pub(super) async fn open(path: PathBuf) -> anyhow::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let mut conn =
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            conn.busy_timeout(Duration::from_secs(10))?;
            conn.pragma_update(None, "synchronous", "FULL")?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let objects: u32 = tx.query_row(
                "SELECT count(*) FROM sqlite_schema
                 WHERE (type = 'table' AND name = 'keychat_transaction_proofs_v1')
                    OR (type = 'index' AND name = 'keychat_transaction_proofs_by_transaction_v1')
                    OR (type = 'trigger' AND name IN (
                        'keychat_transaction_proofs_insert_v1', 'keychat_transaction_proofs_update_v1',
                        'keychat_transaction_proofs_delete_v1'
                    ))",
                [],
                |row| row.get(0),
            )?;
            match objects {
                0 => {
                    tx.execute_batch(include_str!("cashu_history.sql"))?;
                    // Stream old rows so migration memory does not grow with wallet history.
                    let mut read = tx.prepare("SELECT id, ys FROM transactions")?;
                    let mut rows = read.query([])?;
                    let mut write = tx.prepare(
                        "INSERT INTO keychat_transaction_proofs_v1 (proof_y, transaction_id)
                        VALUES (?1, ?2) ON CONFLICT (proof_y, transaction_id) DO NOTHING",
                    )?;
                    while let Some(row) = rows.next()? {
                        let id: Vec<u8> = row.get(0)?;
                        let ys: Vec<u8> = row.get(1)?;
                        anyhow::ensure!(
                            id.len() == 32 && ys.len().is_multiple_of(33),
                            "invalid CDK transaction identifier bytes"
                        );
                        for y in ys.chunks_exact(33) {
                            write.execute(params![y, id])?;
                        }
                    }
                }
                5 => {}
                _ => anyhow::bail!("CDK transaction proof index schema is incomplete"),
            }
            tx.commit()?;
            Ok(Self(Arc::new(Mutex::new(conn))))
        })
        .await?
    }

    pub(super) async fn by_proofs(
        &self,
        ys: Vec<[u8; 33]>,
    ) -> anyhow::Result<BTreeSet<TransactionId>> {
        let conn = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.lock();
            let tx = conn.transaction()?;
            let mut ids = BTreeSet::new();
            {
                let mut query = tx.prepare_cached(PROOF_QUERY)?;
                for y in ys {
                    let mut rows = query.query(params![&y[..]])?;
                    while let Some(row) = rows.next()? {
                        let id: Vec<u8> = row.get(0)?;
                        ids.insert(TransactionId::from_slice(&id)?);
                    }
                }
            }
            tx.commit()?;
            Ok(ids)
        })
        .await?
    }

    pub(super) async fn has_saga_transaction(
        &self,
        mint: &MintUrl,
        saga_id: String,
    ) -> anyhow::Result<bool> {
        let conn = Arc::clone(&self.0);
        let mint = mint.clone();
        tokio::task::spawn_blocking(move || {
            // CDK already indexes saga_id. Check every candidate because a
            // batch-quote transaction's primary key differs from the saga ID.
            let conn = conn.lock();
            let mut query =
                conn.prepare_cached("SELECT mint_url FROM transactions WHERE saga_id = ?1")?;
            let mut rows = query.query([saga_id])?;
            while let Some(row) = rows.next()? {
                let candidate: MintUrl = row.get::<_, String>(0)?.parse()?;
                if candidate == mint {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await?
    }
}

const PROOF_QUERY: &str =
    "SELECT transaction_id FROM keychat_transaction_proofs_v1 WHERE proof_y = ?1";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_lookup_uses_a_primary_key_search() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE transactions (id BLOB PRIMARY KEY, ys BLOB NOT NULL)")
            .unwrap();
        conn.execute_batch(include_str!("cashu_history.sql"))
            .unwrap();
        let plan: String = conn
            .query_row(
                &format!("EXPLAIN QUERY PLAN {PROOF_QUERY}"),
                [&[0_u8; 33][..]],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("SEARCH") && plan.contains("PRIMARY KEY (proof_y=?)"),
            "{plan}"
        );
    }
}
