//! Durable review records for completed CDK receives without evidence of custody.
use super::*;

// Only an explicit offline review can create this marker. Bind the exact
// stored receipt, including the original ticket and expected outputs.
#[derive(Deserialize)]
struct LegacyQuarantine {
    reason: Reason,
    receipt_digest: String,
    observed_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    SpentInputsMissingCustody,
}

#[derive(Serialize, Deserialize)]
pub(super) struct BatchQuarantine {
    reason: Reason,
    batch_id: String,
    receipt_fingerprint: String,
    transaction_id: String,
    saga_id: String,
    net_amount: u64,
    observed_at: u64,
}

impl BatchQuarantine {
    fn validate(&self, batch: &Receipt) -> anyhow::Result<()> {
        let saga_id = self.saga_id.parse()?;
        ensure!(
            batch.members.is_some()
                && !batch.paid
                && batch.failure.is_none()
                && batch.recovery_attempted
                && batch
                    .recovery_outputs
                    .as_ref()
                    .is_some_and(|ys| !ys.is_empty())
                && self.batch_id == batch.event
                && self.receipt_fingerprint == batch.fingerprint
                && self.transaction_id == TransactionId::from_saga_id(saga_id).to_string()
                && batch
                    .transaction_id
                    .as_ref()
                    .is_none_or(|id| id == &self.transaction_id)
                && (batch.price..=batch.amount).contains(&self.net_amount),
            "invalid gas batch quarantine record"
        );
        Ok(())
    }

    pub(super) fn alert(&self, batch: &Receipt, pending: usize) {
        let reference = self
            .batch_id
            .strip_prefix("gas_batch_")
            .and_then(|id| id.get(..12))
            .unwrap_or("invalid");
        error!(
            batch_ref = %reference,
            unit = %batch.unit,
            amount = self.net_amount,
            members = batch.members.as_ref().unwrap().len(),
            pending,
            reason = "spent_inputs_missing_custody",
            "gas batch quarantined for manual review"
        );
    }
}

impl CashuWallet {
    pub(in crate::cashu) async fn legacy_is_quarantined(
        &self,
        r: &Receipt,
    ) -> anyhow::Result<bool> {
        let Some(bytes) = self
            .db
            .kv_read(LEGACY_QUARANTINE_NS, &self.scope, &r.event)
            .await?
        else {
            return Ok(false);
        };
        let record: LegacyQuarantine = serde_json::from_slice(&bytes)?;
        let raw = self
            .db
            .kv_read(NS, &self.scope, &r.event)
            .await?
            .ok_or_else(|| anyhow!("missing legacy receipt"))?;
        ensure!(
            matches!(record.reason, Reason::SpentInputsMissingCustody)
                && record.observed_at > 0
                && record.receipt_digest
                    == hash(&[self.scope.as_bytes(), r.event.as_bytes(), &raw])
                && !r.paid
                && r.failure.is_none()
                && r.transaction_id.is_none()
                && r.members.is_none()
                && r.queued_at.is_none()
                && r.batch_id.is_none()
                && r.original.is_some()
                && r.recovery_attempted
                && r.recovery_outputs.as_ref().is_some_and(|ys| !ys.is_empty()),
            "invalid legacy quarantine record"
        );
        Ok(true)
    }

    pub(in crate::cashu) async fn batch_is_quarantined(
        &self,
        batch: &Receipt,
    ) -> anyhow::Result<bool> {
        let Some(bytes) = self
            .db
            .kv_read(QUARANTINE_NS, &self.scope, &batch.event)
            .await?
        else {
            return Ok(false);
        };
        let record: BatchQuarantine = serde_json::from_slice(&bytes)?;
        record.validate(batch)?;
        Ok(true)
    }

    pub(super) async fn save_batch_quarantine(
        &self,
        record: &BatchQuarantine,
    ) -> anyhow::Result<()> {
        self.db
            .kv_write(
                QUARANTINE_NS,
                &self.scope,
                &record.batch_id,
                &serde_json::to_vec(record)?,
            )
            .await?;
        Ok(())
    }

    pub(super) async fn quarantine_member_without_custody(
        &self,
        receipt: &mut Receipt,
    ) -> anyhow::Result<bool> {
        let Some(expected) = &receipt.recovery_outputs else {
            return Ok(false);
        };
        if receipt.paid
            || receipt.failure.is_some()
            || !receipt.recovery_attempted
            || receipt.queued_at.is_none()
            || receipt.batch_id.is_none()
        {
            return Ok(false);
        }
        let related = self.gas_receive_transactions(receipt).await?;
        let [tx] = related.as_slice() else {
            return Ok(false);
        };
        if tx.status != TransactionStatus::Completed || !self.bound_gas_transaction(receipt, tx) {
            return Ok(false);
        }
        let Some(operation) = tx.saga_id else {
            return Ok(false);
        };
        let mut expected = expected.clone();
        expected.sort_unstable();
        if !self
            .gas_can_continue_with_sagas(
                receipt,
                &self.db.get_incomplete_sagas().await?,
                Some(operation),
            )
            .await?
            || self.db.get_saga(&operation).await?.is_some()
            || !self.db.get_reserved_proofs(&operation).await?.is_empty()
            || !self.db.get_proofs_by_ys(tx.ys.clone()).await?.is_empty()
            || !self
                .no_isolated_output_custody(receipt, tx, &expected)
                .await?
            || self
                .isolation_spent_inputs(receipt, tx.ys.clone())
                .await?
                .as_ref()
                != Some(&receipt.input_ys)
        {
            return Ok(false);
        }
        receipt.failure = Some(crate::cashu::mixed::MANUAL_REVIEW.into());
        self.save(receipt).await?;
        warn!(
            spent_inputs = receipt.input_ys.len(),
            "GAS original member requires manual collection review"
        );
        Ok(true)
    }

    /// Runs under the receive gate after an unresolved, error-free reconciliation.
    /// An old CDK Completed row cannot attest to what `/restore` returned.
    pub(super) async fn batch_quarantine_evidence(
        &self,
        batch: &Receipt,
    ) -> anyhow::Result<Option<BatchQuarantine>> {
        let Some(members) = &batch.members else {
            return Ok(None);
        };
        let Some(expected) = &batch.recovery_outputs else {
            return Ok(None);
        };
        if batch.paid || batch.failure.is_some() || !batch.recovery_attempted || expected.is_empty()
        {
            return Ok(None);
        }
        let related = self.related_transactions(batch).await?;
        let [tx] = related.as_slice() else {
            return Ok(None);
        };
        if !self.exact_receive_transaction(batch, tx) || tx.status != TransactionStatus::Completed {
            return Ok(None);
        }
        self.validate_transaction_binding(batch, tx)?;
        let Some(saga_id) = tx.saga_id else {
            return Ok(None);
        };
        if tx.id() != TransactionId::from_saga_id(saga_id) {
            return Ok(None);
        }
        let net_amount = u64::from(tx.amount);
        if net_amount == 0 || !(batch.price..=batch.amount).contains(&net_amount) {
            return Ok(None);
        }

        let mut output_ys = HashSet::with_capacity(expected.len());
        let mut expected_amount = 0u64;
        for (y, amount) in expected {
            let key: PublicKey = y.parse()?;
            if key.to_string() != *y
                || !output_ys.insert(key)
                || batch.input_ys.binary_search(y).is_ok()
                || *amount == 0
            {
                return Ok(None);
            }
            expected_amount = expected_amount
                .checked_add(*amount)
                .ok_or_else(|| anyhow!("recovery amount overflow"))?;
        }
        if expected_amount != net_amount
            || !self
                .gas_can_continue_with_sagas(
                    batch,
                    &self.db.get_incomplete_sagas().await?,
                    Some(saga_id),
                )
                .await?
            || self.db.get_saga(&saga_id).await?.is_some()
            || !self.db.get_reserved_proofs(&saga_id).await?.is_empty()
        {
            return Ok(None);
        }
        let input_ys = tx.ys.clone();
        let local_ys = input_ys.iter().copied().chain(output_ys).collect();
        if !self.db.get_proofs_by_ys(local_ys).await?.is_empty() {
            return Ok(None);
        }
        for id in members {
            let member = self
                .load(id)
                .await?
                .ok_or_else(|| anyhow!("missing member"))?;
            if member.batch_id.as_ref() != Some(&batch.event)
                || member.paid
                || member.failure.is_some()
                || member.transaction_id.is_some()
                || member.recovery_attempted
                || member.recovery_outputs.is_some()
            {
                return Ok(None);
            }
        }

        let response = self
            .check_mint_proof_states(&batch.mint, &batch.unit, input_ys)
            .await?;
        let mut returned = Vec::with_capacity(response.states.len());
        for proof in response.states {
            if proof.state != State::Spent {
                return Ok(None);
            }
            returned.push(proof.y.to_string());
        }
        returned.sort_unstable();
        if returned != batch.input_ys {
            return Ok(None);
        }

        let record = BatchQuarantine {
            reason: Reason::SpentInputsMissingCustody,
            batch_id: batch.event.clone(),
            receipt_fingerprint: batch.fingerprint.clone(),
            transaction_id: tx.id().to_string(),
            saga_id: saga_id.to_string(),
            net_amount,
            observed_at: now(),
        };
        record.validate(batch)?;
        Ok(Some(record))
    }
}
