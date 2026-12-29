use super::Database;
use cdk::wallet::{HttpTransport, RateLimitConfig, RateLimiterManager};
use cdk_common::{
    error::{ErrorCode, ErrorResponse},
    nuts::nut22::AuthToken,
    HttpError, RawResponse,
};
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Serialize};
use std::{fmt, future::Future, sync::Arc, time::Duration};
use url::Url;

const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const BUDGET_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_MINT_ERROR_BYTES: usize = 4096;

fn mint_error_code(message: &str) -> Option<ErrorCode> {
    if message.len() > MAX_MINT_ERROR_BYTES {
        return None;
    }
    serde_json::from_str::<ErrorResponse>(message)
        .ok()
        .map(|response| response.code)
}

fn is_proof_rejection(status: u16, code: ErrorCode) -> bool {
    status == 400
        && matches!(
            code,
            ErrorCode::TokenNotVerified
                | ErrorCode::DuplicateInputs
                | ErrorCode::WitnessMissingOrInvalid
        )
}

pub(super) fn is_swap_proof_rejection(error: &HttpError) -> bool {
    match error {
        HttpError::Status { status, message } => {
            mint_error_code(message).is_some_and(|code| is_proof_rejection(*status, code))
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MintRequestFailure {
    operation: &'static str,
    reason: &'static str,
    status: Option<u16>,
    cashu_code: Option<u16>,
}

impl fmt::Display for MintRequestFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(status) = self.status {
            write!(f, "mint {} returned HTTP {status}", self.operation)?;
            if let Some(code) = self.cashu_code {
                write!(f, " (Cashu code {code})")?;
            }
            Ok(())
        } else {
            write!(f, "mint HTTP {}", self.reason)
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct BatchMintTransport {
    timeout: Duration,
    budget: Option<(RateLimiterManager, Duration)>,
    failure: Arc<Mutex<Option<MintRequestFailure>>>,
}

impl BatchMintTransport {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            timeout: timeout.min(MAX_REQUEST_TIMEOUT),
            budget: None,
            failure: Arc::default(),
        }
    }

    pub(super) fn with_budget(mut self, config: RateLimitConfig, db: Database) -> Self {
        let refill = Duration::from_secs(60) / config.refill_per_minute.get();
        self.budget = Some((RateLimiterManager::new(config, Some(db)), refill));
        self
    }

    pub(super) fn take_diagnostic(&self) -> Option<MintRequestFailure> {
        self.failure.lock().take()
    }

    fn record_failure(&self, failure: MintRequestFailure) -> HttpError {
        *self.failure.lock() = Some(failure);
        // A status-bearing error lets CDK compensate even on a plain 4xx.
        // Other also suppresses CDK's in-call transport retry loop.
        HttpError::Other(failure.to_string())
    }

    async fn request<T, F>(
        &self,
        url: Url,
        operation: &'static str,
        send: impl FnOnce(cdk_http_client::Async, Url) -> F,
    ) -> Result<T, HttpError>
    where
        F: Future<Output = Result<T, HttpError>>,
    {
        if let Some((limiter, refill)) = &self.budget {
            let bucket = limiter.bucket_for(&url);
            // CDK's waiting acquire charges a future reservation immediately.
            // Charge a slot only when ready, so cancellation while waiting
            // cannot accumulate budget debt on an idle connection.
            let interval = (*refill).min(BUDGET_POLL_INTERVAL);
            let wait = async {
                while !bucket.try_acquire().await {
                    tokio::time::sleep(interval).await;
                }
            };
            tokio::time::timeout(*refill + Duration::from_secs(1), wait)
                .await
                .map_err(|_| {
                    self.record_failure(MintRequestFailure {
                        operation,
                        reason: "budget wait timed out",
                        status: None,
                        cashu_code: None,
                    })
                })?;
        }

        // bitreq 0.3.7 can strand a pooled connection if a response future is
        // cancelled. Give every dispatch a single-use client. The request and
        // its connection die with this future, including external cancellation.
        let error =
            match tokio::time::timeout(self.timeout, send(cdk_http_client::Async::default(), url))
                .await
            {
                Err(_) => HttpError::Timeout,
                Ok(Err(error)) => error,
                Ok(Ok(response)) => return Ok(response),
            };
        let (reason, status, cashu_code) = match error {
            HttpError::Status { status, message } => {
                let code = mint_error_code(&message);
                if let Some(code) =
                    code.filter(|code| operation == "swap" && is_proof_rejection(status, *code))
                {
                    // Forward the typed evidence CDK needs, discarding the
                    // mint-supplied detail.
                    let response = ErrorResponse::new(code, String::new());
                    return Err(HttpError::Status {
                        status,
                        message: serde_json::to_string(&response)?,
                    });
                }
                ("HTTP status", Some(status), code.map(|code| code.to_code()))
            }
            HttpError::Timeout => ("request timed out", None, None),
            HttpError::Connection(_) => ("connection failed", None, None),
            HttpError::Serialization(_) => ("JSON exchange failed", None, None),
            _ => ("request failed", None, None),
        };
        Err(self.record_failure(MintRequestFailure {
            operation,
            reason,
            status,
            cashu_code,
        }))
    }
}

#[tonic::async_trait]
impl HttpTransport for BatchMintTransport {
    fn with_proxy(&mut self, _: Url, _: Option<&str>, _: bool) -> Result<(), HttpError> {
        Err(HttpError::Proxy("batch mint proxy is unsupported".into()))
    }

    async fn http_get<R: DeserializeOwned>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
    ) -> Result<R, HttpError> {
        self.request(url, "metadata", |client, url| async move {
            client.http_get(url, auth).await
        })
        .await
    }

    async fn http_get_raw(
        &self,
        url: Url,
        auth: Option<AuthToken>,
    ) -> Result<RawResponse, HttpError> {
        self.request(url, "metadata", |client, url| async move {
            client.http_get_raw(url, auth).await
        })
        .await
    }

    async fn http_post<P: Serialize + Send + Sync, R: DeserializeOwned>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<R, HttpError> {
        let path = url.path();
        let operation = if path.ends_with("/v1/swap") {
            "swap"
        } else if path.ends_with("/v1/checkstate") {
            "checkstate"
        } else if path.ends_with("/v1/restore") {
            "restore"
        } else {
            "HTTP"
        };
        self.request(url, operation, |client, url| async move {
            client.http_post(url, auth, payload).await
        })
        .await
    }

    async fn http_post_form_raw<P: Serialize + Send + Sync>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, HttpError> {
        self.request(url, "HTTP", |client, url| async move {
            client.http_post_form_raw(url, auth, payload).await
        })
        .await
    }
}

#[cfg(test)]
#[path = "cashu_batch_transport_tests.rs"]
mod tests;
