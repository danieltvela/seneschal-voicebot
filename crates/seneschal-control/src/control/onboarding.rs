//! First-run onboarding support behind the Control API (issue #36).
//!
//! The wizard is an orchestration surface over Settings, Models and Audio. This
//! module centralizes the per-OS recommendation and the capability-aware
//! presets so the frontend does not hard-code a hardware/backend matrix, and
//! keeps every answer limited to backends that are actually compiled into the
//! running daemon.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use seneschal_common::presets::{PresetChoice, available_presets};
use seneschal_core::stt;
use seneschal_core::tts::TtsEngine;

const ENDPOINT_TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingDefaults {
    /// `macos`, `linux`, `windows`, ... (`std::env::consts::OS`).
    pub platform: &'static str,
    pub gpu_available: bool,
    pub recommended_stt: String,
    pub recommended_tts: String,
    /// Ordered presets valid for this host and compiled provider set.
    pub presets: Vec<PresetChoice>,
}

/// Recommend a working backend pair for this build and host.
///
/// The recommendation is a sensible starting point, never a hard restriction:
/// the wizard only offers backends reported by `GET /control/config.providers`.
fn pick_provider(preferred: &[&'static str], stt: &[&str], tts: &[&str]) -> &'static str {
    preferred
        .iter()
        .find(|candidate| stt.contains(candidate) || tts.contains(candidate))
        .copied()
        // The test/control-only build may have no TTS feature; OpenAI-compatible
        // is still the safest wire value for a desktop sidecar build.
        .unwrap_or("openai")
}

pub fn defaults(gpu_available: bool) -> OnboardingDefaults {
    let platform = std::env::consts::OS;
    let stt = stt::supported_providers();
    let tts = TtsEngine::supported_providers();

    let (recommended_stt, recommended_tts) = if platform == "macos" {
        (
            pick_provider(&["speech", "whisper", "nemotron"], &stt, &tts),
            pick_provider(&["avspeech", "kokoro", "openai"], &stt, &tts),
        )
    } else if gpu_available
        && stt.contains(&"nemotron")
        && (tts.is_empty() || tts.contains(&"openai"))
    {
        ("nemotron", "openai")
    } else {
        (
            pick_provider(&["whisper", "nemotron"], &stt, &tts),
            pick_provider(&["kokoro", "openai", "phonon", "avspeech"], &stt, &tts),
        )
    };

    let mut presets = available_presets(platform, &stt, &tts);
    if presets.is_empty() {
        // Control-only/test builds may compile no TTS backend. Keep a BYO
        // entry so the wizard still renders; the desktop sidecar always
        // compiles real backends and gets only capability-valid presets.
        presets.push(PresetChoice {
            id: "byo-endpoint".to_string(),
            title: "Bring your own endpoint".to_string(),
            description: "Point Seneschal at an OpenAI-compatible URL and API key; test the connection and a tool call before saving.".to_string(),
            recommended_stt: stt.first().copied().unwrap_or("whisper").to_string(),
            recommended_tts: "openai".to_string(),
            requires_endpoint: true,
            uses_local_models: false,
            requires_nemo_services: false,
        });
    }
    OnboardingDefaults {
        platform,
        gpu_available,
        recommended_stt: recommended_stt.to_string(),
        recommended_tts: recommended_tts.to_string(),
        presets,
    }
}

/// Request body for the BYO endpoint connection + tool-call test.
#[derive(Debug, Clone, Deserialize)]
pub struct EndpointTestRequest {
    pub url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: String,
}

/// One check result of the endpoint probe, safe to render in the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndpointCheck {
    pub area: &'static str,
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndpointTestResponse {
    pub ok: bool,
    pub checks: Vec<EndpointCheck>,
    pub models: Vec<String>,
}

fn models_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

fn chat_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

/// Test a BYO OpenAI-compatible endpoint with a real connection and tool-call.
///
/// The probe first lists models, then sends a chat completion request with a
/// single `ping` tool and requires a real `tool_calls` response. It never logs
/// or returns the API key.
pub async fn test_llm_endpoint(request: &EndpointTestRequest) -> EndpointTestResponse {
    let url = request.url.trim();
    let model = request.model.trim();
    let api_key = request.api_key.trim();
    let mut checks = Vec::new();
    if url.is_empty() || model.is_empty() {
        checks.push(EndpointCheck {
            area: "configuration",
            ok: false,
            message: "URL and model are required.".to_string(),
            hint: Some("Fill in the endpoint URL and model before testing.".to_string()),
        });
        return EndpointTestResponse {
            ok: false,
            checks,
            models: Vec::new(),
        };
    }

    let client = match reqwest::Client::builder()
        .timeout(ENDPOINT_TEST_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            checks.push(EndpointCheck {
                area: "connection",
                ok: false,
                message: format!("Could not build the HTTP client: {error}"),
                hint: None,
            });
            return EndpointTestResponse {
                ok: false,
                checks,
                models: Vec::new(),
            };
        }
    };

    let mut models_request = client.get(models_url(url));
    if !api_key.is_empty() {
        models_request = models_request.bearer_auth(api_key);
    }
    let mut models = Vec::new();
    match models_request.send().await {
        Ok(response) if response.status().is_success() => {
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
            if let Some(items) = body.get("data").and_then(|value| value.as_array()) {
                models = items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(|id| id.as_str()))
                    .map(str::to_string)
                    .collect();
            }
            if models.is_empty() || models.iter().any(|candidate| candidate == model) {
                checks.push(EndpointCheck {
                    area: "connection",
                    ok: true,
                    message: format!("Endpoint reachable (HTTP {status})."),
                    hint: None,
                });
            } else {
                checks.push(EndpointCheck {
                    area: "connection",
                    ok: false,
                    message: format!("Endpoint reachable, but model '{model}' is not listed."),
                    hint: Some(format!("Available models: {}.", models.join(", "))),
                });
            }
        }
        Ok(response) => {
            let status = response.status().as_u16();
            let hint = if matches!(status, 401 | 403) {
                "Check the API key."
            } else {
                "Check that the URL points at an OpenAI-compatible server."
            };
            checks.push(EndpointCheck {
                area: "connection",
                ok: false,
                message: format!("Endpoint responded with HTTP {status}."),
                hint: Some(hint.to_string()),
            });
        }
        Err(error) => {
            checks.push(EndpointCheck {
                area: "connection",
                ok: false,
                message: format!("Could not connect to the endpoint: {error}"),
                hint: Some(
                    "Start the server, check the URL and network, then test again.".to_string(),
                ),
            });
        }
    }

    if checks.last().is_some_and(|check| !check.ok) {
        return EndpointTestResponse {
            ok: false,
            checks,
            models,
        };
    }

    let payload = serde_json::json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": "Call the ping tool with value ok. Do not answer in text."
        }],
        "tools": [{
            "type": "function",
            "function": {
                "name": "ping",
                "description": "Connection test tool",
                "parameters": {
                    "type": "object",
                    "properties": { "value": { "type": "string" } },
                    "required": ["value"]
                }
            }
        }],
        "tool_choice": "auto",
        "max_tokens": 64,
        "temperature": 0.0
    });
    let mut chat_request = client.post(chat_url(url)).json(&payload);
    if !api_key.is_empty() {
        chat_request = chat_request.bearer_auth(api_key);
    }
    match chat_request.send().await {
        Ok(response) if response.status().is_success() => {
            let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
            let tool_called = body
                .pointer("/choices/0/message/tool_calls")
                .and_then(|value| value.as_array())
                .is_some_and(|calls| {
                    calls.iter().any(|call| {
                        call.pointer("/function/name")
                            .and_then(|name| name.as_str())
                            == Some("ping")
                    })
                });
            if tool_called {
                checks.push(EndpointCheck {
                    area: "tool_call",
                    ok: true,
                    message: "Model returned a real tool call (ping).".to_string(),
                    hint: None,
                });
            } else {
                checks.push(EndpointCheck {
                    area: "tool_call",
                    ok: false,
                    message: "The model answered without calling the ping tool.".to_string(),
                    hint: Some(
                        "Use a tool-calling model or a server that supports OpenAI function calling."
                            .to_string(),
                    ),
                });
            }
        }
        Ok(response) => {
            let status = response.status().as_u16();
            checks.push(EndpointCheck {
                area: "tool_call",
                ok: false,
                message: format!("The chat completion request failed with HTTP {status}."),
                hint: Some(
                    "Check that the model name is served and the endpoint supports /v1/chat/completions."
                        .to_string(),
                ),
            });
        }
        Err(error) => {
            checks.push(EndpointCheck {
                area: "tool_call",
                ok: false,
                message: format!("The chat completion request failed: {error}"),
                hint: Some("Check the endpoint URL and network.".to_string()),
            });
        }
    }

    EndpointTestResponse {
        ok: checks.iter().all(|check| check.ok),
        checks,
        models,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_prefers_the_zero_download_native_pair() {
        let defaults = defaults(false);
        if std::env::consts::OS == "macos" {
            assert!(stt::supported_providers().contains(&defaults.recommended_stt.as_str()));
            let tts = TtsEngine::supported_providers();
            if tts.is_empty() {
                assert_eq!(defaults.recommended_tts, "openai");
            } else {
                assert!(tts.contains(&defaults.recommended_tts.as_str()));
            }
            if stt::supported_providers().contains(&"speech") {
                assert_eq!(defaults.recommended_stt, "speech");
            }
            if tts.contains(&"avspeech") {
                assert_eq!(defaults.recommended_tts, "avspeech");
            }
        }
    }

    #[test]
    fn linux_defaults_are_compilation_aware() {
        let defaults = defaults(false);
        if std::env::consts::OS == "linux" {
            assert!(stt::supported_providers().contains(&defaults.recommended_stt.as_str()));
            let tts = TtsEngine::supported_providers();
            if tts.is_empty() {
                // The isolated control crate can be built without TTS features;
                // the desktop sidecar always compiles at least OpenAI TTS.
                assert_eq!(defaults.recommended_tts, "openai");
            } else {
                assert!(tts.contains(&defaults.recommended_tts.as_str()));
            }
            if !stt::supported_providers().contains(&"nemotron") {
                assert_eq!(defaults.recommended_stt, "whisper");
            }
        }
    }

    #[test]
    fn gpu_can_prefer_the_nemo_pair_on_non_macos_hosts() {
        let defaults = defaults(true);
        if std::env::consts::OS != "macos"
            && stt::supported_providers().contains(&"nemotron")
            && (TtsEngine::supported_providers().is_empty()
                || TtsEngine::supported_providers().contains(&"openai"))
        {
            assert_eq!(defaults.recommended_stt, "nemotron");
            assert_eq!(defaults.recommended_tts, "openai");
        }
        assert!(defaults.gpu_available);
    }

    #[test]
    fn presets_only_recommend_compiled_providers() {
        let defaults = defaults(false);
        let stt = stt::supported_providers();
        let tts = TtsEngine::supported_providers();
        assert!(!defaults.presets.is_empty());
        assert!(
            defaults
                .presets
                .iter()
                .any(|preset| preset.id == "byo-endpoint")
        );
        for preset in &defaults.presets {
            assert!(stt.contains(&preset.recommended_stt.as_str()));
            if tts.is_empty() {
                assert_eq!(preset.recommended_tts, "openai");
            } else {
                assert!(tts.contains(&preset.recommended_tts.as_str()));
            }
        }
    }

    #[tokio::test]
    async fn mocked_endpoint_passes_connection_and_tool_call_test() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "mock-model" }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "ping", "arguments": "{\"value\":\"ok\"}" }
                        }]
                    }
                }]
            })))
            .mount(&server)
            .await;

        let result = test_llm_endpoint(&EndpointTestRequest {
            url: format!("{}/v1", server.uri()),
            model: "mock-model".to_string(),
            api_key: "test-key".to_string(),
        })
        .await;
        assert!(result.ok, "{result:?}");
        assert_eq!(result.checks.len(), 2);
        assert!(result.checks.iter().all(|check| check.ok));
        assert_eq!(result.models, vec!["mock-model"]);

        let requests = server.received_requests().await.unwrap();
        let chat = requests
            .iter()
            .find(|request| request.method == "POST")
            .expect("chat request");
        let body: serde_json::Value = serde_json::from_slice(&chat.body).unwrap();
        assert_eq!(body["model"], "mock-model");
        assert_eq!(body["tools"][0]["function"]["name"], "ping");
    }

    #[tokio::test]
    async fn mocked_endpoint_without_tool_call_fails_with_guided_hint() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "mock-model" }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": { "role": "assistant", "content": "ok" }
                }]
            })))
            .mount(&server)
            .await;

        let result = test_llm_endpoint(&EndpointTestRequest {
            url: server.uri(),
            model: "mock-model".to_string(),
            api_key: String::new(),
        })
        .await;
        assert!(!result.ok);
        let tool = result
            .checks
            .iter()
            .find(|check| check.area == "tool_call")
            .unwrap();
        assert!(!tool.ok);
        assert!(tool.hint.as_deref().unwrap_or("").contains("tool"));
    }

    #[tokio::test]
    async fn mocked_endpoint_reports_wrong_model_and_auth_failure() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "other-model" }]
            })))
            .mount(&server)
            .await;
        let result = test_llm_endpoint(&EndpointTestRequest {
            url: server.uri(),
            model: "missing-model".to_string(),
            api_key: String::new(),
        })
        .await;
        assert!(!result.ok);
        assert!(
            result.checks[0]
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("other-model")
        );

        let unauthorized = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&unauthorized)
            .await;
        let result = test_llm_endpoint(&EndpointTestRequest {
            url: unauthorized.uri(),
            model: "mock-model".to_string(),
            api_key: "bad".to_string(),
        })
        .await;
        assert!(!result.ok);
        assert!(
            result.checks[0]
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("API key")
        );
    }
}
