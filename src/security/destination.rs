//! Trusted endpoint validation for restricted dispatch. Only direct
//! OpenAI-compatible local engines can qualify; cloud adapters cannot.
use crate::config::Config;

pub fn trusted_endpoint(cfg: &Config, destination: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(destination) else {
        return false;
    };
    if crate::config::loopback_host(destination).is_err()
        || url.host_str() == Some("localhost")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    cfg.local_engines
        .engines
        .iter()
        .filter(|e| e.trusted)
        .any(|engine| {
            crate::config::is_strict_trusted_url(&engine.url)
                && reqwest::Url::parse(&engine.url).is_ok_and(|root| {
                    root.scheme() == url.scheme()
                        && root.host_str() == url.host_str()
                        && root.port_or_known_default() == url.port_or_known_default()
                        && url.path()
                            == format!("{}/v1/chat/completions", root.path().trim_end_matches('/'))
                })
        })
}

/// Separate client: no environment proxy and no redirects. Hostnames are
/// rejected above, preventing DNS rebinding without relying on DNS pinning.
pub fn restricted_client(
    timeouts: &crate::config::TimeoutsConfig,
) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(timeouts.connect_secs))
        .read_timeout(std::time::Duration::from_secs(timeouts.idle_secs))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoint_identity_is_strict() {
        let mut cfg = Config::default();
        cfg.local_engines
            .engines
            .push(crate::config::LocalEngineConfig {
                url: "http://127.0.0.1:11434/engine".into(),
                trusted: true,
                kind: None,
            });
        assert!(trusted_endpoint(
            &cfg,
            "http://127.0.0.1:11434/engine/v1/chat/completions"
        ));
        for url in [
            "https://127.0.0.1:11434/engine/v1/chat/completions",
            "http://127.0.0.1:11435/engine/v1/chat/completions",
            "http://127.0.0.1:11434/other/v1/chat/completions",
            "http://localhost:11434/engine/v1/chat/completions",
            "http://127.0.0.1:11434/engine/v1/chat/completions?relay=remote",
        ] {
            assert!(!trusted_endpoint(&cfg, url), "{url}");
        }
        cfg.local_engines.engines[0].trusted = false;
        assert!(!trusted_endpoint(
            &cfg,
            "http://127.0.0.1:11434/engine/v1/chat/completions"
        ));
    }
}
