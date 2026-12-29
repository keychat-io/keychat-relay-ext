//! Guard every checkstate response used during CDK recovery, including a state
//! change between the admission preflight and CDK's own replay/check/restore.
use cdk::wallet::HttpTransport;
use cdk_common::{
    error::ErrorResponse,
    nuts::{
        nut22::AuthToken, CheckStateRequest, CheckStateResponse, RestoreRequest, RestoreResponse,
        State,
    },
    HttpError, RawResponse,
};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use url::Url;

#[derive(Debug, Clone, Default)]
pub(super) struct RecoveryTransport<T> {
    inner: T,
    batch_replay_rejected: Option<Arc<AtomicBool>>,
}

impl<T> RecoveryTransport<T> {
    pub(super) fn batch(inner: T) -> Self {
        Self {
            inner,
            batch_replay_rejected: Some(Arc::default()),
        }
    }
}

fn definitive_swap_rejection(error: &HttpError) -> bool {
    let HttpError::Status { status, message } = error else {
        return false;
    };
    (400..500).contains(status)
        && serde_json::from_str::<ErrorResponse>(message)
            .is_ok_and(|response| cdk::Error::from(response).is_definitive_failure())
}

fn valid_restore(request: &RestoreRequest, response: &RestoreResponse) -> bool {
    if response.outputs.is_empty() && response.signatures.is_empty() {
        return true;
    }
    if response.outputs.len() != request.outputs.len()
        || response.signatures.len() != request.outputs.len()
    {
        return false;
    }
    let mut expected: HashMap<_, _> = request
        .outputs
        .iter()
        .map(|output| (output.blinded_secret, output))
        .collect();
    response
        .outputs
        .iter()
        .zip(&response.signatures)
        .all(|(output, signature)| {
            expected
                .remove(&output.blinded_secret)
                .is_some_and(|planned| {
                    output.keyset_id == planned.keyset_id
                        && (output.amount == cdk::Amount::ZERO || output.amount == planned.amount)
                        && signature.keyset_id == planned.keyset_id
                        && signature.amount == planned.amount
                })
        })
}

#[tonic::async_trait]
impl<T: HttpTransport> HttpTransport for RecoveryTransport<T> {
    fn with_proxy(
        &mut self,
        proxy: Url,
        matcher: Option<&str>,
        invalid: bool,
    ) -> Result<(), HttpError> {
        self.inner.with_proxy(proxy, matcher, invalid)
    }
    async fn http_get<R: DeserializeOwned>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
    ) -> Result<R, HttpError> {
        self.inner.http_get(url, auth).await
    }
    async fn http_get_raw(
        &self,
        url: Url,
        auth: Option<AuthToken>,
    ) -> Result<RawResponse, HttpError> {
        self.inner.http_get_raw(url, auth).await
    }
    async fn http_post<P: Serialize + Send + Sync, R: DeserializeOwned>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<R, HttpError> {
        if let Some(rejected) = &self.batch_replay_rejected {
            if url.path().ends_with("/v1/swap") {
                let result = self.inner.http_post(url, auth, payload).await;
                let definitive = result.as_ref().is_err_and(definitive_swap_rejection);
                rejected.store(definitive, Ordering::Relaxed);
                return result;
            }
            if url.path().ends_with("/v1/restore") {
                let request: RestoreRequest =
                    serde_json::from_value(serde_json::to_value(payload)?)?;
                let response: RestoreResponse = self
                    .inner
                    .http_post(url, auth, payload)
                    .await
                    .map_err(|error| {
                        // CDK can finish a receive without custody after treating a
                        // definitive restore error as an unavailable restore.
                        match error {
                            HttpError::Status { status, .. } => {
                                HttpError::Other(format!("mint restore returned HTTP {status}"))
                            }
                            error => error,
                        }
                    })?;
                if !valid_restore(&request, &response) {
                    return Err(HttpError::Other(
                        "inconsistent recovery restore response".into(),
                    ));
                }
                return Ok(serde_json::from_value(serde_json::to_value(response)?)?);
            }
        }
        if !url.path().ends_with("/v1/checkstate") {
            return self.inner.http_post(url, auth, payload).await;
        }
        let request: CheckStateRequest = serde_json::from_value(serde_json::to_value(payload)?)?;
        let response: CheckStateResponse = self.inner.http_post(url, auth, payload).await?;
        let mut expected: Vec<_> = request.ys.iter().map(ToString::to_string).collect();
        expected.sort();
        let mut actual: Vec<_> = response.states.iter().map(|s| s.y.to_string()).collect();
        actual.sort();
        let spent = response.states.iter().all(|s| s.state == State::Spent);
        let unspent = response.states.iter().all(|s| s.state == State::Unspent);
        // CDK checks state even after an ambiguous replay failure. A still
        // unspent proof can belong to a swap whose response deadline elapsed
        // while the mint was still processing it.
        let may_compensate = self
            .batch_replay_rejected
            .as_ref()
            .is_none_or(|rejected| rejected.load(Ordering::Relaxed));
        if expected.is_empty() || actual != expected || !(spent || (unspent && may_compensate)) {
            return Err(HttpError::Other(
                "recovery proof state is unresolved".into(),
            ));
        }
        Ok(serde_json::from_value(serde_json::to_value(response)?)?)
    }
    async fn http_post_form_raw<P: Serialize + Send + Sync>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, HttpError> {
        self.inner.http_post_form_raw(url, auth, payload).await
    }
}
