//! Provider metadata contracts, separate from inference wire adapters.
//! Not connected to serving: failures and unsupported operations remain
//! explicit rather than looking like an empty, authoritative catalog.

use super::schema::{ModelVariant, OfferingCapabilities, Pricing, ProviderOffering};
use crate::{
    config::{Pool, WireKind},
    discover::Discovered,
};
use futures::future::BoxFuture;

#[derive(Debug, Clone, PartialEq)]
pub enum Fetch<T> {
    Complete(T),
    Partial { data: T, errors: Vec<String> },
    Unsupported,
    Failed { message: String },
}

/// Adapter implementations own their HTTP client and private credentials.
/// Error messages must be sanitized before being persisted or logged.
pub trait ProviderAdapter: Send + Sync {
    fn discover_models(&self) -> BoxFuture<'_, Fetch<Vec<ProviderOffering>>>;
    fn fetch_pricing(&self) -> BoxFuture<'_, Fetch<Vec<(String, Pricing)>>>;
    fn fetch_capabilities(&self) -> BoxFuture<'_, Fetch<Vec<(String, OfferingCapabilities)>>>;
}

/// Explicit bridge for legacy discoveries. The caller must resolve canonical
/// identity and supply an opaque account reference; names are not evidence
/// of variant equivalence. This does not alter legacy discovery or routing.
/// Capabilities are supplied separately: missing discovery data must not be
/// inferred as support for vision, tools, or structured output.
pub fn from_discovered(
    discovered: &Discovered,
    variant: ModelVariant,
    provider: String,
    account_ref: String,
    wire: WireKind,
    capabilities: OfferingCapabilities,
    observed_at_unix: u64,
) -> Result<ProviderOffering, String> {
    let pools = discovered
        .pools
        .iter()
        .map(|p| p.parse::<Pool>())
        .collect::<Result<Vec<_>, _>>()?;
    let mut pricing = match discovered.price {
        Some((input, output)) => {
            let p = Pricing::from_costs(input, output);
            if !p.complete_for_paid() {
                return Err("invalid discovered token pricing".into());
            }
            p
        }
        None => Pricing::unknown(),
    };
    pricing.observed_at_unix = Some(observed_at_unix);
    Ok(ProviderOffering {
        variant,
        provider,
        account: account_ref,
        upstream_id: discovered.name.clone(),
        wire,
        pricing,
        capabilities,
        pools,
        profiles: discovered.profiles.clone(),
    })
}

/// Build offline records only for explicitly mapped config models. Legacy
/// cost defaults are deliberately not imported as evidence of free pricing.
pub fn from_config(cfg: &crate::config::Config) -> Result<Vec<ProviderOffering>, String> {
    cfg.validate()?;
    cfg.ranking
        .models
        .iter()
        .map(|mapping| {
            let model = cfg
                .models
                .iter()
                .find(|m| m.id == mapping.model_id)
                .expect("mapping validated");
            let pricing = Pricing {
                uncached_input_per_mtok: mapping.input_per_mtok,
                output_per_mtok: mapping.output_per_mtok,
                ..Pricing::unknown()
            };
            pricing.validate()?;
            Ok(ProviderOffering {
                variant: ModelVariant {
                    canonical_id: mapping.canonical_id.clone(),
                    revision: mapping.revision.clone(),
                    reasoning_effort: mapping.reasoning_effort.clone(),
                    quantization: mapping.quantization.clone(),
                    context_tokens: model.context,
                    evaluation_setup: Some(mapping.evaluation_setup.clone()),
                },
                provider: model.id.split('/').next().unwrap_or(&model.id).into(),
                account: mapping.account_ref.clone(),
                upstream_id: model.upstream_name().into(),
                wire: model.wire_kind(),
                pricing,
                // Only explicit declarations; no name heuristic in ranking metadata.
                capabilities: OfferingCapabilities::from_legacy(&model.capabilities)?,
                pools: model
                    .pool
                    .iter()
                    .map(|p| p.parse())
                    .collect::<Result<_, _>>()?,
                profiles: model.profiles.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_preserves_unknown_prices_and_visibility_without_credentials() {
        let mut d = Discovered {
            id: "p/m".into(),
            name: "m".into(),
            base_url: "https://secret@example.test".into(),
            auth: Some("key:literal-secret".into()),
            pools: vec!["ondemand".into()],
            context: None,
            price: None,
            local: false,
            profiles: vec!["private".into()],
        };
        let convert = |d: &Discovered| {
            from_discovered(
                d,
                ModelVariant::plain("canonical/m"),
                "p".into(),
                "account-1".into(),
                WireKind::OpenAi,
                OfferingCapabilities::default(),
                42,
            )
        };
        let offering = convert(&d).unwrap();
        assert!(!offering.pricing.complete_for_paid());
        assert_eq!(offering.profiles, d.profiles);
        let json = serde_json::to_string(&offering).unwrap();
        assert!(!json.contains("secret"));
        d.price = Some((f64::NAN, 1.0));
        assert!(convert(&d).is_err());
        d.price = Some((1.5, 6.0));
        assert_eq!(convert(&d).unwrap().pricing.output_per_mtok, Some(6.0));
    }
}
