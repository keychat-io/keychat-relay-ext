//! Evidence and forward recovery for an atomic GAS receive rejected by spent inputs.
use super::*;
use cdk::{
    nuts::{BlindSignature, BlindedMessage, RestoreRequest},
    wallet::HttpTransport,
};

pub(super) const RESOLUTION_NS: &str = "keychat-gas-receive-isolation-v1";
pub(super) const MANUAL_REVIEW: &str = "spent original input requires manual collection review";
const RESOLVED_PARENT: &str = "original receive failed; collecting eligible members separately";
const COMPENSATED_MEMBER_REVIEW: &str = "failed original receive requires manual collection review";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OutputPlan {
    start: u32,
    end: u32,
    blinded: Vec<BlindedMessage>,
}

impl OutputPlan {
    pub(super) fn from_saga(saga: &WalletSaga) -> Option<Self> {
        if saga.state != WalletSagaState::Receive(ReceiveSagaState::SwapRequested) {
            return None;
        }
        let OperationData::Receive(data) = &saga.data else {
            return None;
        };
        Some(Self {
            start: data.counter_start?,
            end: data.counter_end?,
            blinded: data.blinded_messages.clone()?,
        })
    }

    pub(super) fn expected(&self, wallet: &CashuWallet) -> anyhow::Result<Vec<(String, u64)>> {
        ensure!(
            self.end >= self.start && self.end - self.start <= 4096 && !self.blinded.is_empty(),
            "invalid receive plan counter range"
        );
        let lookup: BTreeMap<_, _> = self
            .blinded
            .iter()
            .map(|o| ((o.keyset_id, o.blinded_secret), o.amount))
            .collect();
        let blinded: HashSet<_> = self
            .blinded
            .iter()
            .map(|output| output.blinded_secret)
            .collect();
        ensure!(
            blinded.len() == self.blinded.len(),
            "duplicate blinded outputs"
        );
        let keysets: HashSet<_> = self.blinded.iter().map(|o| o.keyset_id).collect();
        let mut expected = Vec::with_capacity(lookup.len());
        for keyset in keysets {
            let premints =
                PreMintSecrets::restore_batch(keyset, &wallet.seed, self.start, self.end)?;
            for premint in premints.secrets {
                if let Some(amount) = lookup.get(&(keyset, premint.blinded_message.blinded_secret))
                {
                    let y = cdk::dhke::hash_to_curve(&premint.secret.to_bytes())?;
                    expected.push((y.to_string(), u64::from(*amount)));
                }
            }
        }
        ensure!(
            lookup.len() == expected.len(),
            "cannot identify receive plan outputs"
        );
        expected.sort_unstable();
        Ok(expected)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreEvidence {
    outputs: Vec<BlindedMessage>,
    signatures: Vec<BlindSignature>,
    #[serde(default)]
    promises: Vec<BlindSignature>,
}

#[derive(Serialize, Deserialize)]
struct Resolution {
    fingerprint: String,
    operation: uuid::Uuid,
    // Absent only when the exact Failed receive was already compensated by CDK.
    plan: Option<OutputPlan>,
    expected: Vec<(String, u64)>,
    spent: Vec<String>,
}

impl Resolution {
    fn affects(&self, r: &Receipt) -> bool {
        r.input_ys
            .iter()
            .any(|y| self.spent.binary_search(y).is_ok())
    }
}

impl CashuWallet {
    pub(super) async fn mixed_resolution_pending(&self, r: &Receipt) -> anyhow::Result<bool> {
        Ok((r.members.is_some() || r.queued_at.is_some())
            && self
                .db
                .kv_read(RESOLUTION_NS, &self.scope, &r.event)
                .await?
                .is_some())
    }

    // Called under the receive gate. Resume the journal even if a database call
    // committed and lost its reply.
    pub(in crate::cashu) async fn resolve_mixed_receive(
        &self,
        r: &mut Receipt,
    ) -> anyhow::Result<bool> {
        if r.paid
            || r.failure.is_some()
            || r.transaction_id.is_some()
            || (r.members.is_none() && (r.queued_at.is_none() || r.batch_id.is_none()))
        {
            return Ok(false);
        }
        let saved = self
            .db
            .kv_read(RESOLUTION_NS, &self.scope, &r.event)
            .await?;
        let resolution: Option<Resolution> =
            saved.as_deref().map(serde_json::from_slice).transpose()?;
        let Some(mut tx) = self.isolation_transaction(r).await? else {
            ensure!(resolution.is_none(), "missing isolated receive transaction");
            return Ok(false);
        };
        let operation = tx
            .saga_id
            .ok_or_else(|| anyhow!("missing receive operation id"))?;
        let sagas = self.db.get_incomplete_sagas().await?;
        let saga = self.db.get_saga(&operation).await?;
        ensure!(
            saga.as_ref() == sagas.iter().find(|candidate| candidate.id == operation),
            "inconsistent incomplete receive operations"
        );
        if !self
            .gas_can_continue_with_sagas(r, &sagas, Some(operation))
            .await?
        {
            return Ok(false);
        }
        let proofs = self.original_proofs(r).await?;
        let plan = saga.as_ref().and_then(OutputPlan::from_saga);
        if let Some(saga) = &saga {
            let owner = self.gas_saga_owner(saga).await?;
            if plan.is_none() || owner.as_ref().is_none_or(|owner| owner.event != r.event) {
                ensure!(resolution.is_none(), "isolated receive operation changed");
                return Ok(false);
            }
        } else if tx.status != TransactionStatus::Failed {
            ensure!(resolution.is_none(), "isolated receive lost its operation");
            return Ok(false);
        }
        self.check_isolation_members(r, resolution.as_ref()).await?;
        let Some(mut expected) = r
            .recovery_outputs
            .clone()
            .or_else(|| resolution.as_ref().map(|record| record.expected.clone()))
            .or(plan.as_ref().map(|_| Vec::new()))
        else {
            return Ok(false);
        };
        expected.sort_unstable();
        if let Some(planned) = &plan {
            let derived = planned.expected(self)?;
            ensure!(
                expected.is_empty() || expected == derived,
                "receive recovery plan changed"
            );
            expected = derived;
        }
        let input_ys = proofs.ys()?;
        if !self.no_isolated_output_custody(r, &tx, &expected).await? {
            ensure!(resolution.is_none(), "isolated receive has output custody");
            return Ok(false);
        }
        let reserved = self.db.get_reserved_proofs(&operation).await?;
        let local_inputs = self.db.get_proofs_by_ys(input_ys.clone()).await?;
        let original_reservation = local_inputs.len() == proofs.len()
            && reserved.len() == proofs.len()
            && local_inputs.iter().all(|info| {
                info.mint_url == r.mint
                    && info.unit == r.unit
                    && info.state == State::Pending
                    && info.used_by_operation == Some(operation)
                    && info.created_by_operation.is_none()
                    && proofs.contains(&info.proof)
                    && info.proof.y().is_ok_and(|y| y == info.y)
                    && reserved.contains(info)
            });
        let no_reservation = local_inputs.is_empty() && reserved.is_empty();
        if !(saga.is_some() && original_reservation
            || tx.status == TransactionStatus::Failed && no_reservation)
        {
            ensure!(
                resolution.is_none(),
                "isolated receive input reservations changed"
            );
            return Ok(false);
        }
        let resolution = if let Some(mut resolution) = resolution {
            ensure!(
                resolution.fingerprint == r.fingerprint
                    && resolution.operation == operation
                    && resolution.expected == expected
                    && resolution.spent.windows(2).all(|pair| pair[0] < pair[1])
                    && resolution
                        .spent
                        .iter()
                        .all(|y| r.input_ys.binary_search(y).is_ok())
                    && (saga.is_none() || resolution.plan == plan),
                "isolated receive journal binding mismatch"
            );
            if let Some(plan) = &resolution.plan {
                ensure!(
                    plan.expected(self)? == expected,
                    "isolated receive plan changed"
                );
            }
            let Some(spent) = self.isolation_spent_inputs(r, input_ys.clone()).await? else {
                return Ok(false);
            };
            if resolution
                .spent
                .iter()
                .any(|y| spent.binary_search(y).is_err())
                || !self
                    .stable_empty_restore(r, resolution.plan.as_ref(), &input_ys, &spent)
                    .await?
            {
                return Ok(false);
            }
            if spent != resolution.spent {
                resolution.spent = spent;
                self.save_isolation(r, &resolution).await?;
            }
            resolution
        } else {
            let Some(spent) = self.isolation_spent_inputs(r, input_ys.clone()).await? else {
                return Ok(false);
            };
            if tx.status == TransactionStatus::Pending
                && (spent.is_empty() || spent.len() == input_ys.len())
            {
                return Ok(false);
            }
            if !self
                .stable_empty_restore(r, plan.as_ref(), &input_ys, &spent)
                .await?
            {
                return Ok(false);
            }
            if plan.is_none() {
                // CDK already compensated this exact Failed receive.
                ensure!(
                    r.recovery_attempted
                        && saga.is_none()
                        && tx.status == TransactionStatus::Failed
                        && no_reservation,
                    "unverified historical GAS compensation"
                );
            }
            let resolution = Resolution {
                fingerprint: r.fingerprint.clone(),
                operation,
                plan,
                expected,
                spent,
            };
            r.recovery_attempted = true;
            r.recovery_outputs = Some(resolution.expected.clone());
            self.save(r).await?;
            self.save_isolation(r, &resolution).await?;
            resolution
        };

        // Mirror CDK 0.18 receive compensation through typed wallet APIs, with the
        // journal durable before the first mutation.
        let scoped = scoped_db::for_receive(&self.db, operation, &proofs);
        if tx.status == TransactionStatus::Pending {
            tx.status = TransactionStatus::Failed;
            scoped.add_transaction(tx).await?;
        }
        if original_reservation {
            scoped.update_proofs(Vec::new(), input_ys).await?;
        }
        if saga.is_some() {
            scoped.delete_saga(&operation).await?;
        }

        if let Some(members) = &r.members {
            for id in members {
                let mut member = self
                    .load(id)
                    .await?
                    .ok_or_else(|| anyhow!("missing batch member"))?;
                if resolution.affects(&member) && member.failure.is_none() {
                    member.failure = Some(MANUAL_REVIEW.into());
                    self.save(&member).await?;
                }
            }
            r.failure = Some(RESOLVED_PARENT.into());
        } else {
            r.failure = Some(
                if resolution.affects(r) {
                    MANUAL_REVIEW
                } else {
                    COMPENSATED_MEMBER_REVIEW
                }
                .into(),
            );
        }
        self.save(r).await?;
        if !resolution.spent.is_empty() {
            warn!(
                spent_inputs = resolution.spent.len(),
                "GAS spent inputs require manual collection review"
            );
        }
        Ok(true)
    }

    async fn save_isolation(&self, r: &Receipt, resolution: &Resolution) -> anyhow::Result<()> {
        self.db
            .kv_write(
                RESOLUTION_NS,
                &self.scope,
                &r.event,
                &serde_json::to_vec(resolution)?,
            )
            .await?;
        Ok(())
    }

    async fn stable_empty_restore(
        &self,
        r: &Receipt,
        plan: Option<&OutputPlan>,
        input_ys: &[PublicKey],
        spent: &[String],
    ) -> anyhow::Result<bool> {
        let Some(plan) = plan else {
            return Ok(true);
        };
        let transport = self
            .batch_mint_transport(&r.mint, &r.unit)
            .ok_or_else(|| anyhow!("missing GAS mint transport"))?;
        let url = r.mint.join_paths(&["v1", "restore"])?;
        let restored: RestoreEvidence = transport
            .http_post(
                url,
                None,
                &RestoreRequest {
                    outputs: plan.blinded.clone(),
                },
            )
            .await?;
        Ok(restored.outputs.is_empty()
            && restored.signatures.is_empty()
            && restored.promises.is_empty()
            && self
                .isolation_spent_inputs(r, input_ys.to_vec())
                .await?
                .as_deref()
                == Some(spent))
    }

    async fn isolation_transaction(&self, r: &Receipt) -> anyhow::Result<Option<Transaction>> {
        let txs = self.gas_receive_transactions(r).await?;
        let [tx] = txs.as_slice() else {
            return Ok(None);
        };
        Ok((self.bound_gas_transaction(r, tx)
            && matches!(
                tx.status,
                TransactionStatus::Pending | TransactionStatus::Failed
            ))
        .then(|| tx.clone()))
    }

    pub(in crate::cashu) async fn gas_receive_transactions(
        &self,
        r: &Receipt,
    ) -> anyhow::Result<Vec<Transaction>> {
        let mut txs = self.related_transactions(r).await?;
        if let Some(parent_id) = &r.batch_id {
            let parent = self
                .load(parent_id)
                .await?
                .ok_or_else(|| anyhow!("missing batch parent"))?;
            if parent.failure.is_some() {
                ensure!(
                    parent
                        .members
                        .as_ref()
                        .is_some_and(|members| members.contains(&r.event)),
                    "GAS parent does not own member"
                );
                self.validate_batch(&parent).await?;
                txs.retain(|tx| {
                    !(tx.status == TransactionStatus::Failed
                        && self.bound_gas_transaction(&parent, tx))
                });
            }
        }
        Ok(txs)
    }

    async fn check_isolation_members(
        &self,
        r: &Receipt,
        resolution: Option<&Resolution>,
    ) -> anyhow::Result<()> {
        if let Some(members) = &r.members {
            self.validate_batch(r).await?;
            for id in members {
                let member = self
                    .load(id)
                    .await?
                    .ok_or_else(|| anyhow!("missing GAS member"))?;
                ensure!(
                    member.batch_id.as_ref() == Some(&r.event)
                        && !member.paid
                        && member.transaction_id.is_none()
                        && !member.recovery_attempted
                        && member.recovery_outputs.is_none()
                        && (member.failure.is_none()
                            || member.failure.as_deref() == Some(MANUAL_REVIEW)
                                && resolution.is_some_and(|record| record.affects(&member))),
                    "GAS isolation member binding mismatch"
                );
            }
        } else {
            self.claim_original(r).await?;
        }
        Ok(())
    }

    pub(in crate::cashu) async fn no_isolated_output_custody(
        &self,
        r: &Receipt,
        tx: &Transaction,
        expected: &[(String, u64)],
    ) -> anyhow::Result<bool> {
        if expected.is_empty()
            || expected.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || expected
                .iter()
                .any(|(y, amount)| *amount == 0 || r.input_ys.binary_search(y).is_ok())
        {
            return Ok(false);
        }
        let total = expected.iter().try_fold(0u64, |sum, (_, amount)| {
            sum.checked_add(*amount)
                .ok_or_else(|| anyhow!("receive output amount overflow"))
        })?;
        if total != u64::from(tx.amount) {
            return Ok(false);
        }
        let output_ys = expected
            .iter()
            .map(|(y, _)| y.parse::<PublicKey>())
            .collect::<Result<Vec<_>, _>>()?;
        if output_ys
            .iter()
            .zip(expected)
            .any(|(key, (encoded, _))| key.to_string() != *encoded)
            || !self
                .db
                .get_proofs_by_ys(output_ys.clone())
                .await?
                .is_empty()
        {
            return Ok(false);
        }
        if let Some(history) = &self.history {
            return Ok(history
                .by_proofs(output_ys.iter().map(PublicKey::to_bytes).collect())
                .await?
                .is_empty());
        }
        Ok(self
            .db
            .list_transactions(None, None, None)
            .await?
            .iter()
            .all(|tx| tx.ys.iter().all(|y| !output_ys.contains(y))))
    }

    pub(in crate::cashu) async fn isolation_spent_inputs(
        &self,
        r: &Receipt,
        input_ys: Vec<PublicKey>,
    ) -> anyhow::Result<Option<Vec<String>>> {
        let response = self
            .check_mint_proof_states(&r.mint, &r.unit, input_ys)
            .await?;
        let mut actual = Vec::with_capacity(response.states.len());
        let mut spent = Vec::new();
        for state in response.states {
            let y = state.y.to_string();
            match state.state {
                State::Spent => spent.push(y.clone()),
                State::Unspent => (),
                _ => return Ok(None),
            }
            actual.push(y);
        }
        actual.sort_unstable();
        spent.sort_unstable();
        Ok((actual == r.input_ys).then_some(spent))
    }
}

impl CashuWallet {
    pub(in crate::cashu) fn bound_gas_transaction(
        &self,
        receipt: &Receipt,
        tx: &Transaction,
    ) -> bool {
        self.exact_receive_transaction(receipt, tx)
            && tx
                .saga_id
                .is_some_and(|id| tx.id() == TransactionId::from_saga_id(id))
            && tx.metadata.get("keychat_event") == Some(&receipt.event)
            && tx.metadata.get("keychat_scope") == Some(&self.scope)
            && tx.metadata.get("keychat_proofs") == Some(&receipt.fingerprint)
            && (receipt.price..=receipt.amount).contains(&u64::from(tx.amount))
            && u64::from(tx.amount).checked_add(u64::from(tx.fee)) == Some(receipt.amount)
    }

    pub(in crate::cashu) async fn gas_saga_owner(
        &self,
        saga: &WalletSaga,
    ) -> anyhow::Result<Option<Receipt>> {
        let OperationData::Receive(data) = &saga.data else {
            return Ok(None);
        };
        let Some(tx) = self
            .db
            .get_transaction(TransactionId::from_saga_id(saga.id))
            .await?
        else {
            return Ok(None);
        };
        let Some(event) = tx.metadata.get("keychat_event") else {
            return Ok(None);
        };
        let Some(r) = self.load(event).await? else {
            return Ok(None);
        };
        if r.paid
            || r.failure.is_some()
            || (r.members.is_none() && (r.queued_at.is_none() || r.batch_id.is_none()))
            || !self.bound_gas_transaction(&r, &tx)
            || tx.saga_id != Some(saga.id)
            || saga.mint_url != r.mint
            || saga.unit != r.unit
            || saga.quote_id.is_some()
            || !matches!(saga.state, WalletSagaState::Receive(_))
            || u64::from(saga.amount) != r.amount
            || data.amount != Some(saga.amount)
            || r.original
                .as_ref()
                .is_none_or(|original| data.token.as_ref() != Some(&original.token))
        {
            return Ok(None);
        }
        if let Some(parent) = &r.batch_id {
            let Some(parent) = self.load(parent).await? else {
                return Ok(None);
            };
            if parent.failure.is_none()
                || !parent
                    .members
                    .as_ref()
                    .is_some_and(|ids| ids.contains(&r.event))
            {
                return Ok(None);
            }
        }
        self.original_proofs(&r).await?;
        Ok(Some(r))
    }

    pub(in crate::cashu) async fn gas_can_continue_with_sagas(
        &self,
        r: &Receipt,
        sagas: &[WalletSaga],
        own: Option<uuid::Uuid>,
    ) -> anyhow::Result<bool> {
        if r.members.is_none() && r.queued_at.is_none() {
            // Preserve the legacy global no-start and per-wallet recovery guards.
            return Ok(match own {
                None => sagas.is_empty(),
                Some(id) => !sagas
                    .iter()
                    .any(|s| s.id != id && s.mint_url == r.mint && s.unit == r.unit),
            });
        }
        if own.is_none() && sagas.len() >= MAX_ACTIVE_GAS_RECEIVES {
            return Ok(false);
        }
        for saga in sagas.iter().filter(|s| Some(s.id) != own) {
            let Some(other) = self.gas_saga_owner(saga).await? else {
                return Ok(false);
            };
            // CDK persists proofs by Y, also across different mint/unit wallets.
            if other
                .input_ys
                .iter()
                .any(|y| r.input_ys.binary_search(y).is_ok())
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
