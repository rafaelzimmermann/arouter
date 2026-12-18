//! Process-wide bounded scan workers, independent of config reloads.
use super::scanner::{self, Limits, Verdict};
use crate::config::SecurityConfig;
use serde_json::Value;
use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::sync::Semaphore;

static PERMITS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(4)));

/// Why a scan could not produce a verdict. No verdict exists in either
/// case, so callers must fail closed: never forward remotely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanFailure {
    /// Admission or worker pool saturation — transient server state,
    /// surfaced as 503 `scan_overload`.
    Overloaded,
    /// The blocking scan exceeded its deadline.
    /// This is an inspection failure (400 `inspection_incomplete`),
    /// never worker saturation — a pathological payload must not be
    /// reported as a retryable overload.
    Deadline,
    /// The blocking worker task panicked or was cancelled before returning
    /// a verdict. Still fails closed as 400 `inspection_incomplete`, but
    /// with its own cause so panics never masquerade as `scan_deadline`.
    WorkerFailed,
}

/// Short bounded admission wait: overload fails closed. The permit lives in the blocking
/// closure, not the waiting request, so timeout/cancellation cannot exceed
/// the process-wide worker bound. Payload ownership returns only on success.
pub async fn inspect(payload: Value, cfg: SecurityConfig) -> Result<(Value, Verdict), ScanFailure> {
    inspect_with_deadline(payload, cfg, Duration::from_secs(2)).await
}

/// Test seam for the deadline path: `inspect` with a configurable blocking
/// job deadline (production always uses 2s).
pub async fn inspect_with_deadline(
    payload: Value,
    cfg: SecurityConfig,
    deadline: Duration,
) -> Result<(Value, Verdict), ScanFailure> {
    if !cfg.enabled {
        return Ok((payload, Verdict::Clean));
    }
    let permit = tokio::time::timeout(Duration::from_millis(100), PERMITS.clone().acquire_owned())
        .await
        .map_err(|_| ScanFailure::Overloaded)?
        .map_err(|_| ScanFailure::Overloaded)?;
    let job = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut payload = payload;
        let limits = Limits::from_config(&cfg);
        // `redact` sanitizes the payload in place (every match replaced
        // with [REDACTED]) and reports what was redacted; `block` only
        // produces a verdict and leaves the payload untouched. Either
        // way the verdict decides policy downstream.
        let verdict = if cfg.strategy.is_redact() {
            scanner::redact(&mut payload, &cfg, limits)
        } else {
            scanner::scan(&payload, &cfg, limits)
        };
        (payload, verdict)
    });
    tokio::time::timeout(deadline, job)
        .await
        .map_err(|_| ScanFailure::Deadline)?
        .map_err(|_| ScanFailure::WorkerFailed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bounded_worker_scans_and_fails_closed_on_overload() {
        let (payload, verdict) = inspect(
            serde_json::json!({"content":"password=synthetic"}),
            SecurityConfig::default(),
        )
        .await
        .unwrap();
        assert!(payload.is_object());
        assert!(matches!(verdict, Verdict::Detected { .. }));
        // admission saturation → Overloaded (503 scan_overload)
        let permits = PERMITS.clone().acquire_many_owned(4).await.unwrap();
        assert_eq!(
            inspect(Value::Null, SecurityConfig::default())
                .await
                .unwrap_err(),
            ScanFailure::Overloaded
        );
        assert!(inspect(
            Value::Null,
            SecurityConfig {
                enabled: false,
                ..SecurityConfig::default()
            }
        )
        .await
        .is_ok());
        drop(permits);
    }

    #[tokio::test]
    async fn scan_deadline_is_an_inspection_failure_not_overload() {
        // A scan that cannot finish within its deadline reports Deadline
        // (→ 400 inspection_incomplete), never Overloaded (→ 503). A 1ms
        // deadline against a multi-megabyte assignment-heavy payload makes
        // the blocking job reliably lose the race, deterministically.
        let heavy = format!("password=x{}", "k=v;".repeat(2_000_000));
        assert_eq!(
            inspect_with_deadline(
                serde_json::json!({"content":heavy}),
                SecurityConfig::default(),
                Duration::from_millis(1)
            )
            .await
            .unwrap_err(),
            ScanFailure::Deadline
        );
    }
}
