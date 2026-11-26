//! Catalog-backed offline adapter. One fetch creates an immutable metadata
//! snapshot so discovery, prices and capabilities cannot mix refresh generations.
use super::{
    catalog::{fetch_openai_catalog, CatalogModel},
    provider::{Fetch, ProviderAdapter},
    schema::{OfferingCapabilities, Pricing, ProviderOffering, Support},
};
use futures::future::BoxFuture;

/// One explicitly configured endpoint/account only. Credentials live in the
/// request builder during fetch and are not retained by this snapshot.
pub struct OpenAiCatalogAdapter {
    offerings: Fetch<Vec<ProviderOffering>>,
}

impl OpenAiCatalogAdapter {
    pub async fn refresh(
        request: reqwest::RequestBuilder,
        mappings: Vec<ProviderOffering>,
        observed_at_unix: u64,
    ) -> Result<Self, String> {
        validate_mappings(&mappings)?;
        let catalog = fetch_openai_catalog(request, observed_at_unix).await;
        Ok(Self {
            offerings: join_catalog(catalog, mappings),
        })
    }
}

fn validate_mappings(mappings: &[ProviderOffering]) -> Result<(), String> {
    let mut identities = std::collections::BTreeSet::new();
    for mapping in mappings {
        if mapping.provider.trim().is_empty()
            || mapping.account.trim().is_empty()
            || mapping.upstream_id.trim().is_empty()
        {
            return Err(
                "catalog adapter requires explicit provider/account/model identities".into(),
            );
        }
        if let Some(first) = mappings.first() {
            if mapping.provider != first.provider || mapping.account != first.account {
                return Err("catalog adapter mappings must belong to one provider/account".into());
            }
        }
        if !identities.insert(mapping.id()) {
            return Err("catalog adapter has duplicate offering mappings".into());
        }
        mapping.pricing.validate()?;
    }
    Ok(())
}

fn join_catalog(
    catalog: Fetch<Vec<CatalogModel>>,
    mappings: Vec<ProviderOffering>,
) -> Fetch<Vec<ProviderOffering>> {
    let (rows, mut errors) = match catalog {
        Fetch::Complete(rows) => (rows, Vec::new()),
        Fetch::Partial { data, errors } => (data, errors),
        Fetch::Failed { message } => return Fetch::Failed { message },
        Fetch::Unsupported => return Fetch::Unsupported,
    };
    let mut data = Vec::new();
    for (index, mut offering) in mappings.into_iter().enumerate() {
        let Some(row) = rows
            .iter()
            .find(|row| row.upstream_id == offering.upstream_id)
        else {
            errors.push(format!(
                "mapping {index}: absent or ambiguous catalog row; availability unconfirmed"
            ));
            continue;
        };
        // Manual pricing is an entire operator-owned quote. Do not mix its
        // partial rates with provider rates or give it a new freshness timestamp.
        if offering.pricing.is_unknown() {
            offering.pricing = row.pricing.clone();
        }
        let fill = |declared: Support, catalog: Support| {
            if declared == Support::Unknown {
                catalog
            } else {
                declared
            }
        };
        offering.capabilities = OfferingCapabilities {
            vision: fill(offering.capabilities.vision, row.capabilities.vision),
            reasoning: fill(offering.capabilities.reasoning, row.capabilities.reasoning),
            tools: fill(offering.capabilities.tools, row.capabilities.tools),
            structured_output: fill(
                offering.capabilities.structured_output,
                row.capabilities.structured_output,
            ),
        };
        // Never modify canonical identity, execution context, pools or profiles.
        data.push(offering);
    }
    data.sort_by_key(ProviderOffering::id);
    if errors.is_empty() {
        Fetch::Complete(data)
    } else {
        Fetch::Partial { data, errors }
    }
}

fn project<T>(
    input: &Fetch<Vec<ProviderOffering>>,
    map: impl Fn(&ProviderOffering) -> T,
) -> Fetch<Vec<T>> {
    match input {
        Fetch::Complete(data) => Fetch::Complete(data.iter().map(map).collect()),
        Fetch::Partial { data, errors } => Fetch::Partial {
            data: data.iter().map(map).collect(),
            errors: errors.clone(),
        },
        Fetch::Failed { message } => Fetch::Failed {
            message: message.clone(),
        },
        Fetch::Unsupported => Fetch::Unsupported,
    }
}

impl ProviderAdapter for OpenAiCatalogAdapter {
    fn discover_models(&self) -> BoxFuture<'_, Fetch<Vec<ProviderOffering>>> {
        Box::pin(async { self.offerings.clone() })
    }
    fn fetch_pricing(&self) -> BoxFuture<'_, Fetch<Vec<(String, Pricing)>>> {
        Box::pin(async { project(&self.offerings, |o| (o.id(), o.pricing.clone())) })
    }
    fn fetch_capabilities(&self) -> BoxFuture<'_, Fetch<Vec<(String, OfferingCapabilities)>>> {
        Box::pin(async { project(&self.offerings, |o| (o.id(), o.capabilities.clone())) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Pool, WireKind},
        ranking::schema::ModelVariant,
    };

    fn mapping() -> ProviderOffering {
        ProviderOffering {
            variant: ModelVariant::plain("canonical/model"),
            provider: "provider".into(),
            account: "account".into(),
            upstream_id: "upstream".into(),
            wire: WireKind::OpenAi,
            pricing: Pricing::unknown(),
            capabilities: OfferingCapabilities::default(),
            pools: vec![Pool::Quota],
            profiles: vec!["private".into()],
        }
    }

    #[test]
    fn mappings_are_account_scoped_and_duplicates_rejected() {
        let a = mapping();
        assert!(validate_mappings(std::slice::from_ref(&a)).is_ok());
        assert!(validate_mappings(&[a.clone(), a.clone()]).is_err());
        let mut b = a.clone();
        b.account = "other".into();
        assert!(validate_mappings(&[a, b]).is_err());
    }

    #[test]
    fn explicit_overrides_and_access_survive_catalog_refresh() {
        let mut a = mapping();
        a.pricing.uncached_input_per_mtok = Some(1.0);
        a.capabilities.vision = Support::Unsupported;
        let row = CatalogModel {
            upstream_id: a.upstream_id.clone(),
            context_tokens: Some(999),
            pricing: Pricing::from_costs(2.0, 8.0),
            capabilities: OfferingCapabilities {
                vision: Support::Supported,
                tools: Support::Supported,
                ..Default::default()
            },
        };
        let Fetch::Complete(result) = join_catalog(Fetch::Complete(vec![row]), vec![a.clone()])
        else {
            panic!()
        };
        assert_eq!(result[0].pricing, a.pricing);
        assert!(!result[0].pricing.complete_for_paid());
        assert_eq!(result[0].capabilities.vision, Support::Unsupported);
        assert_eq!(result[0].capabilities.tools, Support::Supported);
        assert_eq!(result[0].variant, a.variant);
        assert_eq!(result[0].pools, a.pools);
        assert_eq!(result[0].profiles, a.profiles);
    }

    #[test]
    fn failures_and_missing_rows_are_not_confirmed_removals() {
        assert!(matches!(
            join_catalog(Fetch::Complete(vec![]), vec![mapping()]),
            Fetch::Partial { .. }
        ));
        assert!(matches!(
            join_catalog(
                Fetch::Failed {
                    message: "offline".into()
                },
                vec![mapping()]
            ),
            Fetch::Failed { .. }
        ));
        assert!(matches!(
            project::<()>(&Fetch::Unsupported, |_| ()),
            Fetch::Unsupported
        ));
    }
}
