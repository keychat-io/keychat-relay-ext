//! CDK 0.18 recovery enumerates all sagas for a mint/unit and cleans up
//! unrelated quotes. Limit that entry point to one prevalidated receive.
//! Used under the wallet operation lock. No new operations or KV writes.
use super::Database as DynDatabase;
use cdk_common::{
    bitcoin::bip32::DerivationPath,
    database::{Error, WalletDatabase},
    mint_url::MintUrl,
    nuts::{
        CurrencyUnit, Id, KeySet, KeySetInfo, Keys, MintInfo, Proof, PublicKey, SpendingConditions,
        State,
    },
    wallet::{
        self, MintQuote as WalletMintQuote, ProofInfo, Transaction, TransactionDirection,
        TransactionId,
    },
};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::Arc,
};
use uuid::Uuid;

pub(super) fn for_receive(db: &DynDatabase, id: Uuid, original: &[Proof]) -> DynDatabase {
    Arc::new(ReceiveDatabase {
        inner: db.clone(),
        id,
        original: original.to_vec(),
    })
}

struct ReceiveDatabase {
    inner: DynDatabase,
    id: Uuid,
    original: Vec<Proof>,
}

impl fmt::Debug for ReceiveDatabase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReceiveDatabase")
    }
}

fn outside_scope() -> Error {
    Error::Internal("operation outside selected GAS receive".into())
}

#[tonic::async_trait]
impl WalletDatabase<Error> for ReceiveDatabase {
    async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, Error> {
        self.inner.get_mint(mint_url).await
    }
    async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, Error> {
        self.inner.get_mints().await
    }
    async fn get_mint_keysets(&self, mint_url: MintUrl) -> Result<Option<Vec<KeySetInfo>>, Error> {
        self.inner.get_mint_keysets(mint_url).await
    }
    async fn get_keyset_by_id(&self, keyset_id: &Id) -> Result<Option<KeySetInfo>, Error> {
        self.inner.get_keyset_by_id(keyset_id).await
    }
    async fn get_mint_quote(&self, _quote_id: &str) -> Result<Option<WalletMintQuote>, Error> {
        Err(outside_scope())
    }
    async fn get_mint_quotes(&self) -> Result<Vec<WalletMintQuote>, Error> {
        Ok(vec![])
    }
    async fn get_unissued_mint_quotes(&self) -> Result<Vec<WalletMintQuote>, Error> {
        Err(outside_scope())
    }
    async fn get_melt_quote(&self, _quote_id: &str) -> Result<Option<wallet::MeltQuote>, Error> {
        Err(outside_scope())
    }
    async fn get_melt_quotes(&self) -> Result<Vec<wallet::MeltQuote>, Error> {
        Ok(vec![])
    }
    async fn get_keys(&self, id: &Id) -> Result<Option<Keys>, Error> {
        self.inner.get_keys(id).await
    }
    async fn get_proofs(
        &self,
        _mint_url: Option<MintUrl>,
        _unit: Option<CurrencyUnit>,
        _state: Option<Vec<State>>,
        _spending_conditions: Option<Vec<SpendingConditions>>,
    ) -> Result<Vec<ProofInfo>, Error> {
        Err(outside_scope())
    }
    async fn get_proofs_by_ys(&self, _ys: Vec<PublicKey>) -> Result<Vec<ProofInfo>, Error> {
        Err(outside_scope())
    }
    async fn get_balance(
        &self,
        _mint_url: Option<MintUrl>,
        _unit: Option<CurrencyUnit>,
        _state: Option<Vec<State>>,
    ) -> Result<u64, Error> {
        Err(outside_scope())
    }
    async fn get_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, Error> {
        if transaction_id != TransactionId::from_saga_id(self.id) {
            return Err(outside_scope());
        }
        self.inner.get_transaction(transaction_id).await
    }
    async fn list_transactions(
        &self,
        mint_url: Option<MintUrl>,
        direction: Option<TransactionDirection>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<Transaction>, Error> {
        let transaction = self
            .get_transaction(TransactionId::from_saga_id(self.id))
            .await?;
        Ok(transaction
            .into_iter()
            .filter(|tx| {
                tx.saga_id == Some(self.id)
                    && mint_url.as_ref().is_none_or(|m| m == &tx.mint_url)
                    && direction.as_ref().is_none_or(|d| d == &tx.direction)
                    && unit.as_ref().is_none_or(|u| u == &tx.unit)
            })
            .collect())
    }
    async fn update_proofs(
        &self,
        added: Vec<ProofInfo>,
        removed_ys: Vec<PublicKey>,
    ) -> Result<(), Error> {
        // CDK replaces the entire input set, both on success and on compensation.
        let reserved = self.get_reserved_proofs(&self.id).await?;
        let removed: HashSet<_> = removed_ys.iter().copied().collect();
        let outputs: HashSet<_> = added.iter().map(|p| p.y).collect();
        if removed.len() != removed_ys.len()
            || reserved.len() != removed.len()
            || reserved.iter().any(|p| !removed.contains(&p.y))
            || outputs.len() != added.len()
            || added
                .iter()
                .any(|p| p.used_by_operation.is_some() || p.state != State::Unspent)
            || (!outputs.is_empty()
                && (reserved.is_empty()
                    || !self
                        .inner
                        .get_proofs_by_ys(outputs.into_iter().collect())
                        .await?
                        .is_empty()))
        {
            return Err(outside_scope());
        }
        self.inner.update_proofs(added, removed_ys).await
    }
    async fn update_proofs_state(&self, _ys: Vec<PublicKey>, _state: State) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn add_transaction(&self, transaction: Transaction) -> Result<(), Error> {
        if transaction.saga_id != Some(self.id)
            || transaction.id() != TransactionId::from_saga_id(self.id)
            || transaction.direction != TransactionDirection::Incoming
            || transaction.quote_id.is_some()
        {
            return Err(outside_scope());
        }
        self.inner.add_transaction(transaction).await
    }
    async fn update_mint_url(
        &self,
        _old_mint_url: MintUrl,
        _new_mint_url: MintUrl,
    ) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn increment_keyset_counter(&self, _keyset_id: &Id, _count: u32) -> Result<u32, Error> {
        Err(outside_scope())
    }
    async fn increment_derivation_counter(
        &self,
        _namespace: &str,
        _count: u32,
    ) -> Result<u32, Error> {
        Err(outside_scope())
    }
    async fn add_mint(&self, mint_url: MintUrl, mint_info: Option<MintInfo>) -> Result<(), Error> {
        self.inner.add_mint(mint_url, mint_info).await
    }
    async fn remove_mint(&self, _mint_url: MintUrl) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn add_mint_keysets(
        &self,
        mint_url: MintUrl,
        keysets: Vec<KeySetInfo>,
    ) -> Result<(), Error> {
        self.inner.add_mint_keysets(mint_url, keysets).await
    }
    async fn add_mint_quote(&self, _quote: WalletMintQuote) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn remove_mint_quote(&self, _quote_id: &str) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn add_melt_quote(&self, _quote: wallet::MeltQuote) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn remove_melt_quote(&self, _quote_id: &str) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn add_keys(&self, keyset: KeySet) -> Result<(), Error> {
        self.inner.add_keys(keyset).await
    }
    async fn remove_keys(&self, _id: &Id) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn remove_transaction(&self, _transaction_id: TransactionId) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn add_saga(&self, _saga: wallet::WalletSaga) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn get_saga(&self, id: &uuid::Uuid) -> Result<Option<wallet::WalletSaga>, Error> {
        if id != &self.id {
            return Err(outside_scope());
        }
        self.inner.get_saga(id).await
    }
    async fn update_saga(&self, _saga: wallet::WalletSaga) -> Result<bool, Error> {
        Err(outside_scope())
    }
    async fn delete_saga(&self, id: &uuid::Uuid) -> Result<(), Error> {
        if id != &self.id {
            return Err(outside_scope());
        }
        self.inner.delete_saga(id).await
    }
    async fn get_incomplete_sagas(&self) -> Result<Vec<wallet::WalletSaga>, Error> {
        let saga = self.get_saga(&self.id).await?.ok_or_else(outside_scope)?;
        if saga.id != self.id
            || !matches!(saga.state, wallet::WalletSagaState::Receive(_))
            || !matches!(saga.data, wallet::OperationData::Receive(_))
        {
            return Err(outside_scope());
        }
        Ok(vec![saga])
    }
    async fn reserve_proofs(
        &self,
        _ys: Vec<PublicKey>,
        _operation_id: &uuid::Uuid,
    ) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn release_proofs(&self, _operation_id: &uuid::Uuid) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn get_reserved_proofs(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<ProofInfo>, Error> {
        if operation_id != &self.id {
            return Err(outside_scope());
        }
        let reserved = self.inner.get_reserved_proofs(operation_id).await?;
        // An empty set is possible after the atomic output write. GAS checks
        // actual output custody before acknowledging the recovered receipt.
        if !reserved.is_empty() {
            let saga = self
                .get_saga(operation_id)
                .await?
                .ok_or_else(outside_scope)?;
            if reserved.len() != self.original.len()
                || reserved.iter().any(|p| {
                    p.used_by_operation != Some(self.id)
                        || p.created_by_operation.is_some()
                        || p.state != State::Pending
                        || p.mint_url != saga.mint_url
                        || p.unit != saga.unit
                        || !self.original.contains(&p.proof)
                })
            {
                return Err(outside_scope());
            }
        }
        Ok(reserved)
    }
    async fn reserve_melt_quote(
        &self,
        _quote_id: &str,
        _operation_id: &uuid::Uuid,
    ) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn release_melt_quote(&self, _operation_id: &uuid::Uuid) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn reserve_mint_quote(
        &self,
        _quote_id: &str,
        _operation_id: &uuid::Uuid,
    ) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn release_mint_quote(&self, _operation_id: &uuid::Uuid) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn kv_read(
        &self,
        _primary_namespace: &str,
        _secondary_namespace: &str,
        _key: &str,
    ) -> Result<Option<Vec<u8>>, Error> {
        Err(outside_scope())
    }
    async fn kv_list(
        &self,
        _primary_namespace: &str,
        _secondary_namespace: &str,
    ) -> Result<Vec<String>, Error> {
        Err(outside_scope())
    }
    async fn kv_write(
        &self,
        _primary_namespace: &str,
        _secondary_namespace: &str,
        _key: &str,
        _value: &[u8],
    ) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn kv_remove(
        &self,
        _primary_namespace: &str,
        _secondary_namespace: &str,
        _key: &str,
    ) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn add_p2pk_key(
        &self,
        _pubkey: &PublicKey,
        _derivation_path: DerivationPath,
        _derivation_index: u32,
    ) -> Result<(), Error> {
        Err(outside_scope())
    }
    async fn get_p2pk_key(
        &self,
        _pubkey: &PublicKey,
    ) -> Result<Option<wallet::P2PKSigningKey>, Error> {
        Err(outside_scope())
    }
    async fn list_p2pk_keys(&self) -> Result<Vec<wallet::P2PKSigningKey>, Error> {
        Err(outside_scope())
    }
    async fn latest_p2pk(&self) -> Result<Option<wallet::P2PKSigningKey>, Error> {
        Err(outside_scope())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cashu::tests::fixture_batch;

    #[tokio::test]
    async fn recovery_cannot_enumerate_or_modify_another_receive() {
        let unit = CurrencyUnit::custom("stamp");
        let (gas, mint, url, _dir, server) = fixture_batch(unit.clone(), 0).await;
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let mut inputs = Vec::new();
        for id in [first, second] {
            let mut proof =
                ProofInfo::new(mint.proof(1), url.clone(), State::Pending, unit.clone()).unwrap();
            proof.used_by_operation = Some(id);
            inputs.push(proof.y);
            gas.db.update_proofs(vec![proof], vec![]).await.unwrap();
            gas.db
                .add_saga(wallet::WalletSaga::new(
                    id,
                    wallet::WalletSagaState::Receive(wallet::ReceiveSagaState::ProofsPending),
                    1.into(),
                    url.clone(),
                    unit.clone(),
                    wallet::OperationData::Receive(wallet::ReceiveOperationData {
                        token: Some("local-test".into()),
                        amount: Some(1.into()),
                        counter_start: None,
                        counter_end: None,
                        blinded_messages: None,
                    }),
                ))
                .await
                .unwrap();
        }
        let original = gas
            .db
            .get_reserved_proofs(&first)
            .await
            .unwrap()
            .remove(0)
            .proof;
        let mismatched = for_receive(&gas.db, first, &[mint.proof(1)]);
        assert!(mismatched.get_reserved_proofs(&first).await.is_err());
        let scoped = for_receive(&gas.db, first, &[original]);
        let visible = scoped.get_incomplete_sagas().await.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, first);
        assert!(scoped.get_saga(&second).await.is_err());
        assert!(scoped.delete_saga(&second).await.is_err());
        assert!(scoped.get_reserved_proofs(&second).await.is_err());
        assert!(scoped
            .get_transaction(TransactionId::from_saga_id(second))
            .await
            .is_err());
        assert!(scoped.update_proofs(vec![], inputs.clone()).await.is_err());
        assert!(scoped.update_proofs(vec![], vec![inputs[1]]).await.is_err());
        let mut collision = gas.db.get_reserved_proofs(&second).await.unwrap();
        collision[0].used_by_operation = None;
        collision[0].state = State::Unspent;
        assert!(scoped
            .update_proofs(collision, vec![inputs[0]])
            .await
            .is_err());
        scoped.update_proofs(vec![], vec![inputs[0]]).await.unwrap();
        scoped.delete_saga(&first).await.unwrap();
        assert!(scoped.get_incomplete_sagas().await.is_err());
        assert_eq!(gas.db.get_incomplete_sagas().await.unwrap().len(), 1);
        assert_eq!(
            gas.db.get_reserved_proofs(&second).await.unwrap()[0].y,
            inputs[1]
        );
        server.abort();
    }
}
