//! Policy decisions are independent of routing. Trust must be established by
//! endpoint enforcement, not inferred from pool names or loopback alone.
use super::scanner::Verdict;
use crate::config::SecurityConfig;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    TrustedLocalOnly,
    RejectDetected,
    RejectIncomplete,
}

/// explicit_local must describe the entire requested route (not merely the
/// first candidate). Every actual destination still needs T8 enforcement.
pub fn decide(
    cfg: &SecurityConfig,
    verdict: &Verdict,
    explicit_local: bool,
    trusted: bool,
) -> Decision {
    if !cfg.enabled {
        return Decision::Allow;
    }
    match verdict {
        Verdict::Clean => Decision::Allow,
        Verdict::Incomplete { .. } => Decision::RejectIncomplete,
        Verdict::Detected { .. } if !cfg.block_local && explicit_local && trusted => {
            Decision::TrustedLocalOnly
        }
        Verdict::Detected { .. } => Decision::RejectDetected,
    }
}

const GUIDANCE: &str = "Request blocked because it contains a potential credential. Remove or redact the credential and try again.";

/// Dedicated schema leaves existing wire_error behavior unchanged. Location
/// and matched text are deliberately omitted: the error body is
/// client-facing and must never echo any part of a credential (the exact
/// match is available on the verdict for gated `--debug` diagnostics).
pub fn secret_detected_body(anthropic: bool) -> Value {
    if anthropic {
        json!({"type":"error", "error":{"type":"invalid_request_error", "message":GUIDANCE}})
    } else {
        json!({"error":{"type":"secret_detected", "code":"secret_detected", "message":GUIDANCE, "param":null}})
    }
}

pub fn secret_detected_error(anthropic: bool) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(secret_detected_body(anthropic)),
    )
        .into_response()
}

pub fn incomplete_error(anthropic: bool) -> Response {
    let message = "Request could not be inspected safely. Reduce its size or correct malformed embedded JSON and try again.";
    let body = if anthropic {
        json!({"type":"error", "error":{"type":"invalid_request_error", "message":message}})
    } else {
        json!({"error":{"type":"inspection_incomplete", "code":"inspection_incomplete", "message":message, "param":null}})
    };
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// Worker/admission overload is transient server state, not an input
/// problem: 503 with generic guidance, never a payload echo.
pub fn overload_error(anthropic: bool) -> Response {
    let message = "Secret scan workers are saturated. Retry shortly.";
    let body = if anthropic {
        json!({"type":"error", "error":{"type":"overloaded_error", "message":message}})
    } else {
        json!({"error":{"type":"scan_overloaded", "code":"scan_overloaded", "message":message, "param":null}})
    };
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::patterns::Category;
    #[test]
    fn policy_matrix() {
        let match_ = Verdict::Detected {
            category: Category::ApiKey,
            location: "messages[0].content".into(),
            matched_text: "sk-proj-synthetic".into(),
        };
        for block_local in [false, true] {
            let cfg = SecurityConfig {
                block_local,
                ..SecurityConfig::default()
            };
            for explicit in [false, true] {
                for trusted in [false, true] {
                    assert_eq!(
                        decide(&cfg, &match_, explicit, trusted),
                        if !block_local && explicit && trusted {
                            Decision::TrustedLocalOnly
                        } else {
                            Decision::RejectDetected
                        }
                    );
                    assert_eq!(
                        decide(
                            &cfg,
                            &Verdict::Incomplete {
                                cause: crate::security::scanner::IncompleteCause::Bytes
                            },
                            explicit,
                            trusted
                        ),
                        Decision::RejectIncomplete
                    );
                    assert_eq!(
                        decide(&cfg, &Verdict::Clean, explicit, trusted),
                        Decision::Allow
                    );
                }
            }
        }
        assert_eq!(
            decide(
                &SecurityConfig {
                    enabled: false,
                    ..SecurityConfig::default()
                },
                &match_,
                false,
                false
            ),
            Decision::Allow
        );
    }
    #[tokio::test]
    async fn exact_envelopes() {
        for anthropic in [false, true] {
            let response = secret_detected_error(anthropic);
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let expected = if anthropic {
                json!({"type":"error","error":{"type":"invalid_request_error","message":GUIDANCE}})
            } else {
                json!({"error":{"type":"secret_detected","code":"secret_detected","message":GUIDANCE,"param":null}})
            };
            assert_eq!(bytes.as_ref(), expected.to_string().as_bytes());
            assert_eq!(
                incomplete_error(anthropic).status(),
                StatusCode::BAD_REQUEST
            );
        }
        // overload is 503 for both protocols — transient, not input;
        // envelopes are byte-exact
        for anthropic in [false, true] {
            let response = overload_error(anthropic);
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let expected = if anthropic {
                json!({"type":"error","error":{"type":"overloaded_error","message":"Secret scan workers are saturated. Retry shortly."}})
            } else {
                json!({"error":{"type":"scan_overloaded","code":"scan_overloaded","message":"Secret scan workers are saturated. Retry shortly.","param":null}})
            };
            assert_eq!(bytes.as_ref(), expected.to_string().as_bytes());
        }
    }
}
