//! Upstream CDK 0.18 receive-only adapter. One process owns one durable wallet.
use crate::config::{Config, InputLimits};
use cdk::{
    mint_url::MintUrl,
    nuts::{
        CheckStateRequest, CheckStateResponse, CurrencyUnit, PreMintSecrets, Proofs, PublicKey,
        State, Token,
    },
    wallet::{
        BaseHttpClient, HttpClient, MintConnector, RateLimitConfig, ReceiveOptions, WalletBuilder,
    },
    Wallet,
};
use cdk_common::{
    database::{self, WalletDatabase},
    wallet::{
        KeysetLoadPolicy, OperationData, ReceiveSagaState, Transaction, TransactionDirection,
        TransactionId, TransactionStatus, WalletSaga, WalletSagaState,
    },
    ProofsMethods,
};
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, Semaphore};
use zeroize::{Zeroize, Zeroizing};

pub type Database = Arc<dyn WalletDatabase<database::Error> + Send + Sync>;
const NS: &str = "keychat-receipts-v1";
const MAX_PAYMENT_WORKERS: usize = 64;
pub(super) const MAX_ACTIVE_GAS_RECEIVES: usize = 4;

pub struct CashuWallet {
    pub db: Database,
    history: Option<history::TransactionHistory>,
    wallets: BTreeMap<(String, String), Wallet>,
    batch_mint_transports: BTreeMap<(String, String), batch_transport::BatchMintTransport>,
    gate: Mutex<()>,
    workers: Arc<Semaphore>,
    scope: String,
    seed: Zeroizing<[u8; 64]>,
    _lock: File,
    registration: Mutex<batch::Registration>,
    batch_wake: tokio::sync::Notify,
    batch_health: Arc<batch::BatchHealth>,
    input_limits: InputLimits,
}
#[derive(Debug)]
pub struct KeysetUnavailable;

impl std::fmt::Display for KeysetUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("proof keyset unavailable")
    }
}

impl std::error::Error for KeysetUnavailable {}

#[derive(Debug)]
pub enum InvalidTicket {
    Invalid(&'static str),
    AlreadyClaimed,
    InsufficientAmount,
}

impl std::fmt::Display for InvalidTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid(detail) => detail,
            Self::AlreadyClaimed => "proof already claimed",
            Self::InsufficientAmount => "net payment amount is insufficient",
        })
    }
}

impl std::error::Error for InvalidTicket {}

#[derive(Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub event: String,
    pub fingerprint: String,
    pub mint: MintUrl,
    pub unit: CurrencyUnit,
    pub input_ys: Vec<String>,
    pub amount: u64,
    pub price: u64,
    pub paid: bool,
    pub transaction_id: Option<String>,
    // Persisted before invoking CDK recovery. CDK may mark a receive Completed
    // when inputs are spent even if /restore returns no outputs; require custody.
    pub recovery_outputs: Option<Vec<(String, u64)>>,
    // Secret recovery material, not a new ticket supplied on retry. Older rows
    // deserialize without it and remain denied if not already confirmed.
    #[serde(default)]
    original: Option<OriginalReceive>,
    #[serde(default)]
    recovery_attempted: bool,
    #[serde(default)]
    queued_at: Option<u64>,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default)]
    members: Option<Vec<String>>,
    #[serde(default)]
    failure: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct OriginalReceive {
    scope: String,
    token: String,
    binding: String,
}
impl Drop for OriginalReceive {
    fn drop(&mut self) {
        self.token.zeroize();
    }
}
pub struct ParsedToken {
    pub token: Token,
    pub mint: MintUrl,
    pub unit: CurrencyUnit,
    pub amount: u64,
}
fn hash(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p);
    }
    faster_hex::hex_string(&h.finalize())
}

pub fn parse_token(input: &str, limits: &InputLimits) -> anyhow::Result<ParsedToken> {
    ensure!(input.len() <= limits.max_token_bytes, "token too large");
    ensure!(
        input.starts_with("cashuA") || input.starts_with("cashuB"),
        "unsupported token format"
    );
    // Only the old A format may use the ordinary Base64 alphabet. Do not accept
    // mixed alphabets, whitespace, payment URI prefixes or noncanonical tails.
    let payload = &input[6..];
    ensure!(
        !payload.bytes().any(|b| b.is_ascii_whitespace()),
        "invalid token encoding"
    );
    let standard = payload.contains(['+', '/']);
    let urlsafe = payload.contains(['-', '_']);
    ensure!(!(standard && urlsafe), "mixed token alphabet");
    let normalized;
    let text = if standard {
        ensure!(
            input.starts_with("cashuA"),
            "legacy Base64 is only supported for cashuA"
        );
        let bytes = if payload.ends_with('=') {
            base64_simd::STANDARD.decode_to_vec(payload)
        } else {
            base64_simd::STANDARD_NO_PAD.decode_to_vec(payload)
        }
        .map_err(|_| anyhow!("invalid legacy token encoding"))?;
        ensure!(
            bytes.len() <= limits.max_token_bytes,
            "decoded token too large"
        );
        normalized = format!(
            "cashuA{}",
            base64_simd::URL_SAFE_NO_PAD.encode_to_string(&bytes)
        );
        &normalized
    } else {
        input
    };
    let token = Token::from_str(text).map_err(|_| anyhow!("invalid cashu token"))?;
    let count: usize = match &token {
        Token::TokenV3(t) => {
            ensure!(t.token.len() == 1, "multiple mints are not supported");
            t.token.iter().map(|t| t.proofs.len()).sum()
        }
        Token::TokenV4(t) => t.token.iter().map(|t| t.proofs.len()).sum(),
    };
    ensure!(
        count > 0 && count <= limits.max_proofs,
        "proof count out of range"
    );
    let mint = token
        .mint_url()
        .map_err(|_| anyhow!("invalid token mint"))?;
    let unit = token.unit().unwrap_or(CurrencyUnit::Sat);
    let amount: u64 = token
        .value()
        .map_err(|_| anyhow!("invalid token amount or duplicate proofs"))?
        .into();
    ensure!(
        amount > 0 && amount <= limits.max_amount,
        "token amount out of range"
    );
    Ok(ParsedToken {
        token,
        mint,
        unit,
        amount,
    })
}

// The lock file is also a format/seed/scope marker. Refuse unmarked databases
// BEFORE opening CDK, so its migrations cannot touch an old SQLite wallet.
fn lock_database(path: &str, identity: &str) -> anyhow::Result<File> {
    let marker = format!("{path}.owner");
    let new = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&marker)
    {
        Ok(f) => {
            if Path::new(path).exists() {
                std::fs::remove_file(&marker)?;
                bail!("refusing an existing unmarked database");
            }
            Some(f)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
        Err(e) => return Err(e.into()),
    };
    let fresh = new.is_some();
    let mut f = match new {
        Some(f) => f,
        None => OpenOptions::new().read(true).write(true).open(&marker)?,
    };
    f.try_lock_exclusive()
        .map_err(|_| anyhow!("wallet is owned by another active process"))?;
    if fresh {
        f.write_all(identity.as_bytes())?;
        f.sync_all()?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .sync_all()?;
    } else {
        let mut stored = String::new();
        f.read_to_string(&mut stored)?;
        ensure!(
            stored == identity,
            "wallet seed, format, mode or relay_scope changed"
        );
        ensure!(
            Path::new(path).is_file(),
            "wallet database missing; restore database and ownership marker together"
        );
    }
    Ok(f)
}

impl CashuWallet {
    pub async fn new(conf: &Config, gas: bool) -> anyhow::Result<Arc<Self>> {
        let words = Zeroizing::new(
            std::env::var(&conf.seed_env)
                .map_err(|_| anyhow!("wallet secret environment variable is missing"))?,
        );
        let mnemonic =
            bip39::Mnemonic::from_str(&words).map_err(|_| anyhow!("invalid wallet mnemonic"))?;
        Self::new_with_seed(conf, gas, Zeroizing::new(mnemonic.to_seed(""))).await
    }

    async fn new_with_seed(
        conf: &Config,
        gas: bool,
        seed: Zeroizing<[u8; 64]>,
    ) -> anyhow::Result<Arc<Self>> {
        let scope = if gas {
            conf.relay_scope
                .clone()
                .ok_or_else(|| anyhow!("missing relay_scope"))?
        } else {
            "sas-storage".into()
        };
        let identity = hash(&[b"cdk018-receive-only-v1", scope.as_bytes(), seed.as_ref()]);
        let lock = lock_database(&conf.database, &identity)?;
        let path = std::path::PathBuf::from(&conf.database);
        let db: Database = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(path.clone()).await?);
        let history = if gas {
            Some(history::TransactionHistory::open(path).await?)
        } else {
            None
        };
        let mut rules: Vec<_> = conf
            .mints()
            .iter()
            .map(|m| (m.clone(), CurrencyUnit::Sat))
            .collect();
        if gas {
            if let Some(s) = &conf.stamp {
                if s.enabled {
                    rules.push((s.mint.clone(), CurrencyUnit::from_str(&s.unit)?));
                }
            }
        }
        let mut wallets = BTreeMap::new();
        let mut batch_mint_transports = BTreeMap::new();
        for (mint, unit) in rules {
            let key = (mint.to_string(), unit.to_string());
            let mut builder = WalletBuilder::new()
                .mint_url(mint.clone())
                .unit(unit.clone())
                .seed(*seed)
                .localstore(db.clone());
            if gas && conf.batch.enabled {
                let budget = if conf
                    .stamp
                    .as_ref()
                    .is_some_and(|s| s.enabled && s.mint == mint && s.unit == key.1)
                {
                    RateLimitConfig::try_new(
                        conf.batch.stamp_burst,
                        conf.batch.stamp_requests_per_minute,
                    )
                    .ok_or_else(|| anyhow!("invalid stamp rate budget"))?
                } else {
                    RateLimitConfig::default()
                };
                let transport = batch_transport::BatchMintTransport::new(Duration::from_millis(
                    conf.timeout_ms,
                ))
                .with_budget(budget, db.clone());
                builder = builder
                    .without_rate_limiting()
                    .client(BaseHttpClient::with_transport(
                        mint.clone(),
                        transport.clone(),
                        None,
                    ));
                batch_mint_transports.insert(key.clone(), transport);
            }
            wallets.insert(key, builder.build()?);
        }
        let this = Arc::new(Self {
            db,
            history,
            wallets,
            batch_mint_transports,
            gate: Mutex::new(()),
            workers: Arc::new(Semaphore::new(MAX_PAYMENT_WORKERS)),
            scope: hash(&[scope.as_bytes()]),
            seed,
            _lock: lock,
            registration: Mutex::new(batch::Registration::default()),
            batch_wake: tokio::sync::Notify::new(),
            batch_health: Arc::default(),
            input_limits: conf.input.clone(),
        });
        // Reconcile only known intents. No background balance merges, outgoing
        // payments, old database upgrades or untrusted mint discovery.
        if gas {
            this.initialize_batch(&conf.batch).await?;
            if conf.batch.enabled {
                this.start_batch_worker(conf.batch.clone());
                return Ok(this);
            }
        }
        let keys = this.db.kv_list(NS, &this.scope).await?;
        for event in keys {
            if gas {
                if let Some(r) = this.load(&event).await? {
                    if r.queued_at.is_some()
                        || r.members.is_some()
                        || (!r.paid && this.legacy_is_quarantined(&r).await?)
                    {
                        continue;
                    }
                }
            }
            match this.status(event.clone(), conf.timeout_ms).await {
                Ok(Some(true)) => debug!(event_id=%event, "receipt confirmed during startup"),
                _ => warn!(event_id=%event, "receipt unresolved during startup; no permit granted"),
            }
        }
        Ok(this)
    }
    fn wallet(&self, mint: &MintUrl, unit: &CurrencyUnit) -> anyhow::Result<&Wallet> {
        self.wallets
            .get(&(mint.to_string(), unit.to_string()))
            .ok_or_else(|| anyhow!("mint/unit is not allow-listed"))
    }
    fn batch_mint_transport(
        &self,
        mint: &MintUrl,
        unit: &CurrencyUnit,
    ) -> Option<&batch_transport::BatchMintTransport> {
        self.batch_mint_transports
            .get(&(mint.to_string(), unit.to_string()))
    }

    async fn check_mint_proof_states(
        &self,
        mint: &MintUrl,
        unit: &CurrencyUnit,
        ys: Vec<PublicKey>,
    ) -> anyhow::Result<CheckStateResponse> {
        let request = CheckStateRequest { ys };
        Ok(
            if let Some(transport) = self.batch_mint_transport(mint, unit) {
                BaseHttpClient::with_transport(mint.clone(), transport.clone(), None)
                    .post_check_state(request)
                    .await?
            } else {
                HttpClient::new(mint.clone(), None)
                    .post_check_state(request)
                    .await?
            },
        )
    }
    async fn load(&self, event: &str) -> anyhow::Result<Option<Receipt>> {
        let Some(bytes) = self.db.kv_read(NS, &self.scope, event).await? else {
            return Ok(None);
        };
        let receipt: Receipt = serde_json::from_slice(&bytes)?;
        ensure!(receipt.event == event, "receipt event binding mismatch");
        Ok(Some(receipt))
    }
    async fn save(&self, r: &Receipt) -> anyhow::Result<()> {
        self.db
            .kv_write(NS, &self.scope, &r.event, &serde_json::to_vec(r)?)
            .await?;
        Ok(())
    }
    pub async fn confirmed(&self, event: &str) -> anyhow::Result<bool> {
        let _guard = self.gate.lock().await;
        Ok(self.load(event).await?.is_some_and(|r| r.paid))
    }
    /// Reconcile an existing event without looking at a replacement ticket.
    pub async fn status(
        self: &Arc<Self>,
        event: String,
        timeout_ms: u64,
    ) -> anyhow::Result<Option<bool>> {
        let permit = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("payment worker queue is full"))?;
        let this = self.clone();
        let task = tokio::spawn(async move {
            let _permit = permit;
            let _guard = this.gate.lock().await;
            if this.load(&event).await?.is_none() {
                return Ok(None);
            }
            Ok(Some(this.reconcile(&event).await?))
        });
        tokio::time::timeout(Duration::from_millis(timeout_ms), task)
            .await
            .map_err(|_| anyhow!("payment status unresolved"))??
    }
    pub async fn pay(
        self: &Arc<Self>,
        event: String,
        parsed: ParsedToken,
        price: u64,
        timeout_ms: u64,
    ) -> anyhow::Result<u64> {
        let permit = self
            .workers
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("payment worker queue is full"))?;
        let this = self.clone();
        // A disconnected RPC must not drop the receive future or its lock.
        let task = tokio::spawn(async move {
            let _permit = permit;
            let _guard = this.gate.lock().await;
            // Deadline applies to the RPC waiter. Never cancel a CDK/database
            // future mid-operation: the worker retains exclusive ownership.
            this.pay_locked(&event, parsed, price).await
        });
        tokio::time::timeout(Duration::from_millis(timeout_ms), task)
            .await
            .map_err(|_| anyhow!("payment unresolved; retry this event for reconciliation"))??
    }
    async fn pay_locked(
        &self,
        event: &str,
        parsed: ParsedToken,
        price: u64,
    ) -> anyhow::Result<u64> {
        if let Some(r) = self.load(event).await? {
            if r.paid {
                return Ok(0);
            }
            // Never swap the supplied token again or replace an uncertain token.
            return if self.reconcile(event).await? {
                Ok(0)
            } else {
                bail!("original payment unresolved")
            };
        }
        // Reconcile known earlier operations before considering a new ticket.
        // Definitively invalid proofs are compensated by CDK. Ambiguous spent
        // inputs may need restore, whose absent outputs never become a permit.
        if !self.db.get_incomplete_sagas().await?.is_empty() {
            for prior in self.db.kv_list(NS, &self.scope).await? {
                self.reconcile(&prior).await?;
            }
        }
        // Keep recovery unambiguous across different events as well.
        ensure!(
            self.db.get_incomplete_sagas().await?.is_empty(),
            "another receive requires reconciliation before a new payment"
        );
        let w = self
            .wallet(&parsed.mint, &parsed.unit)
            .map_err(|_| InvalidTicket::Invalid("mint/unit is not allow-listed"))?;
        // This is the first network access; only configured mint/unit wallets exist.
        w.keysets(KeysetLoadPolicy::Refresh).await?;
        let keysets = self
            .db
            .get_mint_keysets(parsed.mint.clone())
            .await?
            .ok_or(KeysetUnavailable)?;
        let proofs = parsed
            .token
            .proofs(&keysets)
            .map_err(|_| KeysetUnavailable)?;
        for p in &proofs {
            let keyset = keysets
                .iter()
                .find(|k| k.id == p.keyset_id)
                .ok_or(KeysetUnavailable)?;
            if keyset.unit != parsed.unit {
                return Err(InvalidTicket::Invalid("proof keyset unit mismatch").into());
            }
        }
        let fee: u64 = w.get_proofs_fee(&proofs).await?.total.into();
        if parsed.amount.checked_sub(fee).is_none_or(|net| net < price) {
            return Err(InvalidTicket::InsufficientAmount.into());
        }
        let _registration = self.registration.lock().await;
        let ys = canonical_ys(&proofs)
            .map_err(|_| InvalidTicket::Invalid("invalid or duplicate proofs"))?;
        for y in &ys {
            let key = hash(&[parsed.mint.to_string().as_bytes(), y.as_bytes()]);
            if self.db.kv_read(NS, "proof-claims", &key).await?.is_some() {
                return Err(InvalidTicket::AlreadyClaimed.into());
            }
        }
        let mut r = self.original_receipt(
            event.into(),
            parsed.mint,
            parsed.unit,
            proofs,
            parsed.amount,
            price,
        )?;
        self.save(&r).await?;
        self.claim_original(&r).await?;
        drop(_registration);
        let result = self.receive_original(&mut r).await;
        if self.history.is_some()
            && matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<cdk::Error>()),
                Some(
                    cdk::Error::DHKE(cdk::dhke::Error::TokenNotVerified)
                        | cdk::Error::SignatureMissingOrInvalid
                        | cdk::Error::P2PKConditionsNotMet(_)
                        | cdk::Error::InvalidSpendConditions(_)
                        | cdk::Error::DuplicateInputs
                )
            )
            && self.definitively_failed(&r).await?
        {
            return Err(InvalidTicket::Invalid("mint rejected the original proofs").into());
        }
        result
    }
    fn original_binding(&self, r: &Receipt, token: &str) -> String {
        hash(&[
            b"original-receive-v1",
            self.scope.as_bytes(),
            r.event.as_bytes(),
            r.mint.to_string().as_bytes(),
            r.unit.to_string().as_bytes(),
            r.input_ys.join(",").as_bytes(),
            r.fingerprint.as_bytes(),
            &r.amount.to_be_bytes(),
            &r.price.to_be_bytes(),
            token.as_bytes(),
        ])
    }
    async fn original_proofs(&self, r: &Receipt) -> anyhow::Result<Proofs> {
        let original = r
            .original
            .as_ref()
            .ok_or_else(|| anyhow!("legacy receipt has no original recovery material"))?;
        ensure!(
            original.scope == self.scope
                && original.binding == self.original_binding(r, &original.token),
            "original receipt binding mismatch"
        );
        let token = Token::from_str(&original.token)
            .map_err(|_| anyhow!("invalid original recovery token"))?;
        ensure!(
            token.mint_url()? == r.mint
                && token.unit() == Some(r.unit.clone())
                && u64::from(token.value()?) == r.amount,
            "original token identity mismatch"
        );
        let keysets = self
            .db
            .get_mint_keysets(r.mint.clone())
            .await?
            .ok_or_else(|| anyhow!("original keyset metadata missing"))?;
        let proofs = token.proofs(&keysets)?;
        ensure!(
            !proofs.is_empty() && canonical_ys(&proofs)? == r.input_ys,
            "original proof identity mismatch"
        );
        ensure!(
            hash(&[
                r.mint.to_string().as_bytes(),
                r.input_ys.join(",").as_bytes()
            ]) == r.fingerprint,
            "original fingerprint mismatch"
        );
        for p in &proofs {
            ensure!(
                keysets
                    .iter()
                    .any(|k| k.id == p.keyset_id && k.unit == r.unit),
                "original proof keyset unit mismatch"
            );
        }
        Ok(proofs)
    }
    async fn claim_original(&self, r: &Receipt) -> anyhow::Result<()> {
        if r.members.is_some() {
            return self.validate_batch(r).await;
        }
        // Check the whole set first. Partial writes can then be completed after
        // restart, but another event's claim is never overwritten.
        let mut unclaimed = Vec::new();
        for y in &r.input_ys {
            let key = hash(&[r.mint.to_string().as_bytes(), y.as_bytes()]);
            match self.db.kv_read(NS, "proof-claims", &key).await? {
                Some(owner) => ensure!(
                    owner == r.event.as_bytes(),
                    "original proof belongs to another event"
                ),
                None => unclaimed.push(key),
            }
        }
        for key in unclaimed {
            self.db
                .kv_write(NS, "proof-claims", &key, r.event.as_bytes())
                .await?;
        }
        Ok(())
    }
    async fn receive_original(&self, r: &mut Receipt) -> anyhow::Result<u64> {
        let w = self.wallet(&r.mint, &r.unit)?;
        let mut opts = ReceiveOptions::default();
        opts.metadata
            .insert("keychat_event".into(), r.event.clone());
        opts.metadata
            .insert("keychat_scope".into(), self.scope.clone());
        opts.metadata
            .insert("keychat_proofs".into(), r.fingerprint.clone());
        let original = r
            .original
            .as_ref()
            .ok_or_else(|| anyhow!("original recovery token missing"))?;
        let net: u64 = w
            .receive(&original.token, opts)
            .await
            .map_err(anyhow::Error::new)?
            .into();
        ensure!(
            net >= r.price && net <= r.amount,
            "confirmed net payment is insufficient or invalid"
        );
        let tx = self
            .matching_transaction(r)
            .await?
            .ok_or_else(|| anyhow!("missing CDK receive transaction"))?;
        ensure!(
            tx.status == TransactionStatus::Completed && u64::from(tx.amount) == net,
            "CDK receipt is unconfirmed"
        );
        r.paid = true;
        r.transaction_id = Some(tx.id().to_string());
        self.save(r).await?;
        Ok(net)
    }
    async fn continue_unstarted(
        &self,
        r: &mut Receipt,
        proofs: &Proofs,
        related: &[Transaction],
    ) -> anyhow::Result<bool> {
        if r.recovery_outputs.is_some() || r.transaction_id.is_some() {
            return Ok(false);
        }
        let sagas = self.db.get_incomplete_sagas().await?;
        if !self.gas_can_continue_with_sagas(r, &sagas, None).await? {
            return Ok(false);
        }
        // Evidence of *any* related transaction, including Failed or a partial
        // input set, prohibits creating a new operation. CDK 0.18 durably writes
        // a Pending transaction before post_swap; this receiver never prunes it.
        if !related.is_empty() {
            return Ok(false);
        }
        let ys = proofs.ys()?;
        let stored = self.db.get_proofs_by_ys(ys).await?;
        if !stored.is_empty() {
            // CDK may have stored the original Pending inputs immediately before
            // add_saga. All rows must belong to one orphan operation, exactly
            // match our original inputs, and have no saga or transaction history.
            let Some(op) = stored[0].used_by_operation else {
                return Ok(false);
            };
            if stored.len() != proofs.len()
                || stored.iter().any(|p| {
                    p.state != State::Pending
                        || p.mint_url != r.mint
                        || p.unit != r.unit
                        || p.used_by_operation != Some(op)
                        || p.created_by_operation.is_some()
                        || !proofs.contains(&p.proof)
                })
            {
                return Ok(false);
            }
            if self.db.get_saga(&op).await?.is_some() {
                return Ok(false);
            }
            let has_transaction = if let Some(history) = &self.history {
                history
                    .has_saga_transaction(&r.mint, op.to_string())
                    .await?
            } else {
                self.db
                    .list_transactions(Some(r.mint.clone()), None, None)
                    .await?
                    .iter()
                    .any(|t| t.saga_id == Some(op))
            };
            if has_transaction {
                return Ok(false);
            }
            let reserved = self.db.get_reserved_proofs(&op).await?;
            let reserved_proofs: Proofs = reserved.into_iter().map(|p| p.proof).collect();
            if canonical_ys(&reserved_proofs)? != r.input_ys {
                return Ok(false);
            }
            // No deletion is needed: upstream update_proofs atomically replaces
            // these same inputs with the new operation ID before creating a saga.
        }
        let w = self.wallet(&r.mint, &r.unit)?;
        let fee: u64 = w.get_proofs_fee(proofs).await?.total.into();
        if r.amount.checked_sub(fee).is_none_or(|net| net < r.price) {
            return Ok(false);
        }
        self.claim_original(r).await?;
        // A compensated ProofsPending operation has provably never sent a swap.
        // Reset this guard only after *all* no-request checks above passed.
        r.recovery_attempted = false;
        self.save(r).await?;
        self.receive_original(r).await?;
        Ok(true)
    }
    async fn related_transactions(&self, r: &Receipt) -> anyhow::Result<Vec<Transaction>> {
        let ys = r
            .input_ys
            .iter()
            .map(|y| y.parse::<PublicKey>())
            .collect::<Result<HashSet<_>, _>>()?;
        if let Some(history) = &self.history {
            let mut related = Vec::new();
            for id in history
                .by_proofs(ys.iter().map(PublicKey::to_bytes).collect())
                .await?
            {
                let tx = self
                    .db
                    .get_transaction(id)
                    .await?
                    .ok_or_else(|| anyhow!("indexed CDK transaction is missing"))?;
                ensure!(
                    tx.id() == id && tx.ys.iter().any(|y| ys.contains(y)),
                    "indexed CDK transaction identity mismatch"
                );
                if tx.mint_url == r.mint {
                    related.push(tx);
                }
            }
            Ok(related)
        } else {
            Ok(self
                .db
                .list_transactions(Some(r.mint.clone()), None, None)
                .await?
                .into_iter()
                .filter(|t| t.ys.iter().any(|y| ys.contains(y)))
                .collect())
        }
    }

    fn exact_receive_transaction(&self, r: &Receipt, tx: &Transaction) -> bool {
        if tx.mint_url != r.mint
            || tx.unit != r.unit
            || tx.direction != TransactionDirection::Incoming
            || tx.quote_id.is_some()
            || tx.ys.len() != r.input_ys.len()
        {
            return false;
        }
        let mut ys: Vec<_> = tx.ys.iter().map(ToString::to_string).collect();
        ys.sort();
        ys == r.input_ys
    }

    fn validate_transaction_binding(&self, r: &Receipt, tx: &Transaction) -> anyhow::Result<()> {
        // Early CDK recovery can recreate a missing transaction without metadata.
        // When present, these fields must agree with the exact proof binding.
        for (name, expected) in [
            ("keychat_event", &r.event),
            ("keychat_scope", &self.scope),
            ("keychat_proofs", &r.fingerprint),
        ] {
            ensure!(
                tx.metadata.get(name).is_none_or(|value| value == expected),
                "CDK receive transaction binding mismatch"
            );
        }
        if let Some(id) = &r.transaction_id {
            ensure!(
                tx.id() == id.parse()?,
                "recorded CDK transaction identity mismatch"
            );
        }
        Ok(())
    }

    fn unique_receive_transaction<'a>(
        &self,
        r: &Receipt,
        related: &'a [Transaction],
    ) -> anyhow::Result<Option<&'a Transaction>> {
        let mut matches = related.iter().filter(|t| {
            self.exact_receive_transaction(r, t) && t.status != TransactionStatus::Failed
        });
        let matching = matches.next();
        ensure!(
            matches.next().is_none(),
            "ambiguous receive operations; manual reconciliation required"
        );
        if let Some(tx) = matching {
            self.validate_transaction_binding(r, tx)?;
        }
        Ok(matching)
    }

    async fn matching_transaction(&self, r: &Receipt) -> anyhow::Result<Option<Transaction>> {
        // Finalization only needs the confirmed transaction for collection logs.
        // Unconfirmed receipts must still check all candidates for ambiguity.
        if let Some(id) = r.transaction_id.as_ref().filter(|_| r.paid) {
            let Some(tx) = self.db.get_transaction(id.parse()?).await? else {
                return Ok(None);
            };
            ensure!(
                self.exact_receive_transaction(r, &tx) && tx.status == TransactionStatus::Completed,
                "recorded CDK receive transaction is unconfirmed"
            );
            self.validate_transaction_binding(r, &tx)?;
            return Ok(Some(tx));
        }
        let related = self.related_transactions(r).await?;
        Ok(self.unique_receive_transaction(r, &related)?.cloned())
    }
    async fn reconcile(&self, event: &str) -> anyhow::Result<bool> {
        let Some(mut r) = self.load(event).await? else {
            return Ok(false);
        };
        if r.members.is_some() && self.batch_is_quarantined(&r).await? {
            return Ok(false);
        }
        if r.paid {
            return Ok(true);
        }
        if r.original.is_none() || r.failure.is_some() || self.mixed_resolution_pending(&r).await? {
            return Ok(false);
        }
        if r.queued_at.is_none() && r.members.is_none() && self.legacy_is_quarantined(&r).await? {
            return Ok(false);
        }
        let parent = if r.queued_at.is_some() {
            // Standalone recovery of an accepted member requires its parent's
            // durable fallback outcome and proof claims.
            let Some(parent) = &r.batch_id else {
                return Ok(false);
            };
            let Some(batch) = self.load(parent).await? else {
                return Ok(false);
            };
            if batch.failure.is_none()
                || !batch
                    .members
                    .as_ref()
                    .is_some_and(|members| members.contains(&r.event))
            {
                return Ok(false);
            }
            self.validate_batch(&batch).await?;
            Some(batch)
        } else {
            None
        };
        let original_proofs = self.original_proofs(&r).await?;
        self.claim_original(&r).await?;
        let w = self.wallet(&r.mint, &r.unit)?;
        let sagas = self.db.get_incomplete_sagas().await?;
        let async_gas = r.members.is_some() || r.queued_at.is_some();
        let mut recovery_saga = None;
        let mut initial_all_unspent = false;
        for s in &sagas {
            if s.mint_url != r.mint || s.unit != r.unit {
                continue;
            }
            let OperationData::Receive(data) = &s.data else {
                continue;
            };
            let Some(token) = data.token.as_ref() else {
                continue;
            };
            let token = Token::from_str(token)?;
            let keysets = self
                .db
                .get_mint_keysets(r.mint.clone())
                .await?
                .unwrap_or_default();
            if canonical_ys(&token.proofs(&keysets)?)? != r.input_ys {
                continue;
            }
            let saga_proofs = token.proofs(&keysets)?;
            ensure!(
                saga_proofs.len() == original_proofs.len()
                    && saga_proofs.iter().all(|p| original_proofs.contains(p)),
                "CDK operation differs from original proofs"
            );
            if !self
                .gas_can_continue_with_sagas(&r, &sagas, Some(s.id))
                .await?
            {
                return Ok(false);
            }
            if async_gas {
                let related = self.gas_receive_transactions(&r).await?;
                ensure!(
                    r.original
                        .as_ref()
                        .is_some_and(|original| data.token.as_ref() == Some(&original.token))
                        && s.quote_id.is_none()
                        && u64::from(s.amount) == r.amount
                        && data.amount == Some(s.amount)
                        && related.iter().all(|tx| {
                            tx.saga_id == Some(s.id)
                                && self.exact_receive_transaction(&r, tx)
                                && self.validate_transaction_binding(&r, tx).is_ok()
                        }),
                    "conflicting GAS receive operation binding"
                );
            }
            ensure!(
                recovery_saga.replace(s.id).is_none(),
                "ambiguous receive operation"
            );
            r.recovery_attempted = true;
            self.save(&r).await?;
            let early = matches!(
                s.state,
                WalletSagaState::Receive(ReceiveSagaState::ProofsPending)
            );
            let complete_plan = data
                .blinded_messages
                .as_ref()
                .is_some_and(|o| !o.is_empty())
                && data.counter_start.is_some()
                && data.counter_end.is_some();
            // A SwapRequested saga without its recovery plan is ambiguous.
            // Do not let CDK delete it and later turn an unverifiable Completed
            // transaction into a permit. ProofsPending is compensated locally.
            if !early && !complete_plan {
                return Ok(false);
            }
            if !early {
                // Use the read-only connector, not Wallet::check_proofs_spent
                // (which deletes spent local inputs). Pending, missing, mixed
                // or unavailable remote state must not reach CDK compensation.
                let states = self
                    .check_mint_proof_states(&r.mint, &r.unit, original_proofs.ys()?)
                    .await?;
                let mut returned: Vec<_> = states.states.iter().map(|s| s.y.to_string()).collect();
                returned.sort();
                initial_all_unspent = states.states.iter().all(|s| s.state == State::Unspent);
                if returned != r.input_ys
                    || !(states.states.iter().all(|s| s.state == State::Spent)
                        || initial_all_unspent)
                {
                    return Ok(false);
                }
            }
            if let Some(plan) = mixed::OutputPlan::from_saga(s) {
                let expected = plan.expected(self)?;
                if let Some(previous) = &r.recovery_outputs {
                    let mut previous = previous.clone();
                    previous.sort_unstable();
                    ensure!(previous == expected, "receive recovery plan changed");
                }
                r.recovery_outputs = Some(expected);
                self.save(&r).await?;
            }
        }
        if let Some(operation) = recovery_saga {
            let recovery_client: Arc<dyn MintConnector + Send + Sync> =
                if let Some(transport) = self.batch_mint_transport(&r.mint, &r.unit) {
                    Arc::new(BaseHttpClient::with_transport(
                        r.mint.clone(),
                        recovery_transport::RecoveryTransport::batch(
                            transport.clone(),
                            initial_all_unspent,
                        ),
                        None,
                    ))
                } else {
                    Arc::new(BaseHttpClient::with_transport(
                        r.mint.clone(),
                        recovery_transport::RecoveryTransport::<cdk_http_client::Async>::default(),
                        None,
                    ))
                };
            let recovery_wallet = if async_gas {
                // CDK recovers every same-mint/unit saga it sees. Limit the
                // wallet view to the one whose original has passed preflight.
                WalletBuilder::new()
                    .mint_url(r.mint.clone())
                    .unit(r.unit.clone())
                    .seed(*self.seed)
                    .localstore(scoped_db::for_receive(
                        &self.db,
                        operation,
                        &original_proofs,
                    ))
                    .without_rate_limiting()
                    .shared_client(recovery_client)
                    .build()?
            } else {
                let mut wallet = w.clone();
                wallet.set_client(recovery_client);
                wallet
            };
            recovery_wallet.recover_incomplete_sagas().await?;
        }
        let mut related = self.related_transactions(&r).await?;
        if let Some(parent) = &parent {
            related.retain(|tx| {
                !(tx.status == TransactionStatus::Failed && self.bound_gas_transaction(parent, tx))
            });
        }
        if let Some(tx) = self.unique_receive_transaction(&r, &related)? {
            if tx.status != TransactionStatus::Completed
                || u64::from(tx.amount) < r.price
                || u64::from(tx.amount) > r.amount
            {
                return Ok(false);
            }
            if let Some(expected) = &r.recovery_outputs {
                // Do not accept CDK Completed alone after a recovery attempt.
                let ys = expected
                    .iter()
                    .map(|(y, _)| y.parse())
                    .collect::<Result<Vec<_>, _>>()?;
                let stored = self.db.get_proofs_by_ys(ys).await?;
                let sum =
                    stored.iter().try_fold(0u64, |sum, p| {
                        ensure!(
                            p.mint_url == r.mint
                                && p.unit == r.unit
                                && expected.iter().any(|(y, a)| *y == p.y.to_string()
                                    && *a == u64::from(p.proof.amount)),
                            "recovered output mismatch"
                        );
                        sum.checked_add(p.proof.amount.into())
                            .ok_or_else(|| anyhow!("recovery amount overflow"))
                    })?;
                if stored.len() != expected.len() || sum < r.price || sum != u64::from(tx.amount) {
                    return Ok(false);
                }
            } else if recovery_saga.is_some() || r.recovery_attempted {
                return Ok(false);
            }
            r.paid = true;
            r.transaction_id = Some(tx.id().to_string());
            self.save(&r).await?;
            return Ok(true);
        }
        self.continue_unstarted(&mut r, &original_proofs, &related)
            .await
    }
}
fn canonical_ys(proofs: &Proofs) -> anyhow::Result<Vec<String>> {
    let mut ys: Vec<_> = proofs.ys()?.iter().map(ToString::to_string).collect();
    ys.sort();
    ensure!(
        ys.windows(2).all(|p| p[0] != p[1]),
        "duplicate proof identifiers"
    );
    Ok(ys)
}

#[cfg(test)]
#[path = "cashu_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "cashu_fault_db.rs"]
mod fault_db;

#[path = "cashu_recovery_transport.rs"]
mod recovery_transport;

#[path = "cashu_batch_transport.rs"]
mod batch_transport;

#[path = "cashu_scoped_db.rs"]
mod scoped_db;

#[path = "cashu_history.rs"]
mod history;

#[path = "gas_batch.rs"]
mod batch;

#[path = "gas_mixed.rs"]
mod mixed;
pub use batch::{QueueFull, QueuePressure};
