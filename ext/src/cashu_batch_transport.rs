use super::Database;
use cdk::wallet::{HttpTransport, RateLimitConfig, RateLimiterManager};
use cdk_common::{nuts::nut22::AuthToken, HttpError, RawResponse};
use serde::{de::DeserializeOwned, Serialize};
use std::{future::Future, time::Duration};
use url::Url;

const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const BUDGET_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub(super) struct BatchMintTransport {
    timeout: Duration,
    budget: Option<(RateLimiterManager, Duration)>,
}

impl BatchMintTransport {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            timeout: timeout.min(MAX_REQUEST_TIMEOUT),
            budget: None,
        }
    }

    pub(super) fn with_budget(mut self, config: RateLimitConfig, db: Database) -> Self {
        let refill = Duration::from_secs(60) / config.refill_per_minute.get();
        self.budget = Some((RateLimiterManager::new(config, Some(db)), refill));
        self
    }

    async fn request<T, F>(
        &self,
        url: Url,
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
                .map_err(|_| HttpError::Other("mint HTTP budget wait timed out".into()))?;
        }

        // bitreq 0.3.7 can strand a pooled connection if a response future is
        // cancelled. Give every dispatch a single-use client. The request and
        // its connection die with this future, including external cancellation.
        match tokio::time::timeout(self.timeout, send(cdk_http_client::Async::default(), url)).await
        {
            // A mint's NUT-19 cache TTL can otherwise drive CDK's in-call
            // replay loop beyond this deadline. Keep ambiguous outcomes in
            // the durable saga, where recovery can replay the original swap.
            Err(_) => Err(HttpError::Other("mint HTTP request timed out".into())),
            Ok(Err(error @ (HttpError::Connection(_) | HttpError::Timeout))) => {
                Err(HttpError::Other(error.to_string()))
            }
            Ok(response) => response,
        }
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
        self.request(url, |client, url| async move {
            client.http_get(url, auth).await
        })
        .await
    }

    async fn http_get_raw(
        &self,
        url: Url,
        auth: Option<AuthToken>,
    ) -> Result<RawResponse, HttpError> {
        self.request(url, |client, url| async move {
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
        let swap = url.path().ends_with("/v1/swap");
        match self
            .request(url, |client, url| async move {
                client.http_post(url, auth, payload).await
            })
            .await
        {
            // CDK may interpret a transient status body as a definitive
            // business rejection and compensate a potentially committed swap.
            Err(HttpError::Status { status, .. })
                if swap && (matches!(status, 408 | 429) || (500..600).contains(&status)) =>
            {
                Err(HttpError::Other(format!(
                    "mint swap returned HTTP {status}"
                )))
            }
            response => response,
        }
    }

    async fn http_post_form_raw<P: Serialize + Send + Sync>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, HttpError> {
        self.request(url, |client, url| async move {
            client.http_post_form_raw(url, auth, payload).await
        })
        .await
    }
}

#[cfg(test)]
#[path = "cashu_batch_transport_tests.rs"]
mod tests;
