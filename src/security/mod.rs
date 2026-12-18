//! Local secret detection (docs/secret-detection-plan.md): keep detected
//! credentials from reaching remote inference providers.
//!
//! Not to be confused with `ranking::security`, which is task-route
//! ranking evidence and unrelated to payload scanning.
//!
//! - `patterns` (T2) — text-level credential detectors; returns the
//!   rule category and the exact matched secret value (for redaction
//!   and gated diagnostics, never for client-facing output).

pub mod destination;
pub mod patterns;
pub mod policy;
pub mod scanner;
pub mod worker;

/// Lifetime destination restriction carried by a request whose payload
/// contained a detected credential and was granted a trusted-local
/// exemption (policy decision `TrustedLocalOnly`). `None` means no
/// restriction. While T8 enforcement is being integrated, requests are
/// never granted exemptions, so this stays `None` in practice.
#[derive(Debug, Clone, Copy)]
pub struct Restriction;

/// Destination failed the trusted-endpoint check. Only dispatch sites
/// see this; they return a generic terminal rejection that never echoes
/// the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotTrusted;

impl Restriction {
    /// Terminal policy check before any adapter dispatch. The final URL
    /// used for dispatch is the same one validated here.
    pub fn authorize(&self, cfg: &crate::config::Config, url: &str) -> Result<(), NotTrusted> {
        destination::trusted_endpoint(cfg, url)
            .then_some(())
            .ok_or(NotTrusted)
    }
}
