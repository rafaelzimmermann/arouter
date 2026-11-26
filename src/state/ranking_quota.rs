//! Opt-in account-scoped quota bridge for offline ranking adapters. Reuses
//! native fetchers without reading or mutating serving quota state. Explicit
//! account binding avoids the legacy provider-prefix aggregation ambiguity.
use crate::{
    quotaeng::{self, FetchErr, NativeKind, NativeSample},
    ranking::{
        provider::{AccountQuota, Fetch, ProviderAdapter, QuotaKnowledge, QuotaUsage},
        schema::{OfferingCapabilities, Pricing, ProviderOffering},
    },
};
use futures::future::BoxFuture;

/// Private credentials are never part of returned quota records or diagnostics.
pub struct NativeQuotaAdapter<A> {
    inner: A,
    provider: String,
    account: String,
    kind: NativeKind,
    base_url: String,
    api_key: String,
    http: reqwest::Client,
}

impl<A: ProviderAdapter> NativeQuotaAdapter<A> {
    /// Bind a single-account adapter explicitly. Validate its offerings before
    /// using credentials; no provider-prefix inference or automatic polling.
    pub async fn new(
        inner: A,
        provider: String,
        account: String,
        kind: NativeKind,
        base_url: String,
        api_key: String,
        http: reqwest::Client,
    ) -> Result<Self, String> {
        if provider.trim().is_empty() || account.trim().is_empty() {
            return Err("quota bridge requires explicit provider/account identities".into());
        }
        let offerings = match inner.discover_models().await {
            Fetch::Complete(data) | Fetch::Partial { data, .. } => data,
            _ => return Err("quota bridge cannot validate adapter account".into()),
        };
        if offerings.is_empty()
            || offerings
                .iter()
                .any(|o| o.provider != provider || o.account != account)
        {
            return Err("quota bridge requires matching single-account offerings".into());
        }
        Ok(Self {
            inner,
            provider,
            account,
            kind,
            base_url,
            api_key,
            http,
        })
    }
}

fn normalize(sample: NativeSample, observed_at_unix: u64) -> Result<QuotaKnowledge, String> {
    if sample.is_empty() {
        return Ok(QuotaKnowledge::Unknown);
    }
    if sample
        .windows
        .iter()
        .any(|w| !w.pct.is_finite() || !(0.0..=100.0).contains(&w.pct))
    {
        return Err("quota source returned invalid usage".into());
    }
    Ok(QuotaKnowledge::Observed {
        observed_at_unix,
        windows: sample
            .windows
            .into_iter()
            .map(|w| QuotaUsage {
                label: w.label,
                used_percent: w.pct,
                reset_unix: w.reset_unix,
            })
            .collect(),
        // Balance dollars are not quota percentages or model prices.
        balance_available: sample.balance.map(|b| b.available),
    })
}

impl<A: ProviderAdapter> ProviderAdapter for NativeQuotaAdapter<A> {
    fn discover_models(&self) -> BoxFuture<'_, Fetch<Vec<ProviderOffering>>> {
        self.inner.discover_models()
    }
    fn fetch_pricing(&self) -> BoxFuture<'_, Fetch<Vec<(String, Pricing)>>> {
        self.inner.fetch_pricing()
    }
    fn fetch_capabilities(&self) -> BoxFuture<'_, Fetch<Vec<(String, OfferingCapabilities)>>> {
        self.inner.fetch_capabilities()
    }
    fn fetch_quota(&self) -> BoxFuture<'_, Fetch<AccountQuota>> {
        Box::pin(async {
            let sample = match quotaeng::fetch_native(
                self.kind,
                &self.base_url,
                Some(&self.api_key),
                &self.http,
            )
            .await
            {
                Ok(sample) => sample,
                Err(error) => {
                    return Fetch::Failed {
                        message: match error {
                            FetchErr::RateLimited => "quota HTTP status 429".into(),
                            FetchErr::Http(status, _) => format!("quota HTTP status {status}"),
                            FetchErr::Other(_) => "quota fetch or parse failure".into(),
                        },
                    }
                }
            };
            match normalize(sample, crate::quota::unix_now()) {
                Ok(knowledge) => Fetch::Complete(AccountQuota {
                    provider: self.provider.clone(),
                    account: self.account.clone(),
                    knowledge,
                }),
                Err(message) => Fetch::Failed { message },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_stale_and_invalid_are_not_fresh() {
        assert_eq!(
            normalize(NativeSample::default(), 10).unwrap(),
            QuotaKnowledge::Unknown
        );
        let mut sample = NativeSample::default();
        sample.windows.push(crate::quota::QuotaWindow {
            label: "weekly".into(),
            pct: 25.0,
            reset_unix: Some(100),
            pace: None,
        });
        let known = normalize(sample.clone(), 10).unwrap();
        assert!(known.is_fresh(20, 10));
        assert!(!known.is_fresh(21, 10));
        assert!(!known.is_fresh(9, 10));
        assert!(!QuotaKnowledge::Unknown.is_fresh(20, 10));
        for invalid in [f64::NAN, -1.0, 101.0] {
            sample.windows[0].pct = invalid;
            assert!(normalize(sample.clone(), 10).is_err());
        }
    }
}
