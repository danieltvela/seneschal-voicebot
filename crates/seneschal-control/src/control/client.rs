use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;
use tracing::{debug, error, trace, warn};

/// Client for the Seneschal Control API.
///
/// Provides programmatic control over the seneschal pipeline for testing,
/// debugging, and automation. Supports both sync and async operations.
#[derive(Clone)]
pub struct ControlClient {
    client: Client,
    base_url: String,
    token: Option<String>,
}

/// Builder for configuring `ControlClient` instances.
pub struct ControlClientBuilder {
    base_url: String,
    token: Option<String>,
    timeout: Duration,
    connect_timeout: Duration,
}

/// Response from the health check endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub service: String,
}

/// Response from the state endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct StateResponse {
    /// Stable pipeline token: `idle` | `listening` | `thinking` | `speaking` | `paused`.
    pub state: String,
    pub utterance_id: Option<u64>,
    pub tts_muted: bool,
    /// Present when `state == "paused"` (e.g. `"consolidation"`).
    #[serde(default)]
    pub pause_reason: Option<String>,
    /// Conversation mode token, optional for older daemons (issue #5).
    #[serde(default)]
    pub conversation_mode: Option<String>,
}

/// Request body for the mute endpoint.
#[derive(Debug, Clone, Serialize)]
struct MuteRequest {
    muted: bool,
}

/// Request body for the input endpoint.
#[derive(Debug, Clone, Serialize)]
struct InputRequest {
    text: String,
}

/// Errors specific to the Control API client.
#[derive(Debug, Error)]
pub enum ControlClientError {
    #[error("HTTP request failed: {0}")]
    HttpError(#[from] reqwest::Error),

    #[error("API returned error status {status}: {message}")]
    ApiError { status: StatusCode, message: String },

    #[error("SSE stream closed unexpectedly")]
    StreamClosed,

    #[error("Connection timeout after {duration:?}")]
    ConnectionTimeout { duration: Duration },

    #[error("Invalid SSE event format: {0}")]
    InvalidEventFormat(String),

    #[error("Server not responding to health checks")]
    HealthCheckFailed,

    #[error("Event wait timeout after {0:?}")]
    WaitTimeout(Duration),

    #[error("State assertion failed: expected {expected}, got {actual}")]
    StateAssertionFailed { expected: String, actual: String },
}

/// Events emitted by the seneschal control system.
///
/// Must stay in lockstep with [`super::broadcast::ControlEvent`]. Unknown
/// server variants fail to deserialize and are skipped by the SSE parser.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientControlEvent {
    StateChanged {
        state: String,
        utterance_id: Option<u64>,
        #[serde(default)]
        pause_reason: Option<String>,
    },
    Transcript {
        utterance_id: u64,
        text: String,
        #[serde(default)]
        source: Option<String>,
    },
    /// Diagnostics-only live STT partial (issue #28).
    SttPartial {
        segment_seq: u64,
        revision: u64,
        text: String,
        legacy_delta: bool,
    },
    /// Diagnostics-only per-segment shadow metrics (issue #28).
    SttShadowReport {
        report: seneschal_common::PartialShadowReport,
    },
    LlmToken {
        utterance_id: u64,
        token: String,
    },
    LlmDone {
        utterance_id: u64,
        full_text: String,
    },
    TtsStart {
        utterance_id: u64,
    },
    ToolCall {
        name: String,
        result: String,
    },
    MuteChanged {
        muted: bool,
    },
    ConversationModeChanged {
        mode: String,
    },
    ModelDownloadProgress {
        model_id: String,
        download_id: String,
        phase: String,
        downloaded_bytes: u64,
        #[serde(default)]
        total_bytes: Option<u64>,
        #[serde(default)]
        current_file: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    Error {
        message: String,
    },
    SystemNotification {
        text: String,
    },
    McpNotification {
        server_name: String,
        method: String,
        params: serde_json::Value,
    },
    AgentTaskStarted {
        task_id: String,
        agent_name: String,
        objective: String,
    },
    AgentTaskRunning {
        task_id: String,
        objective: String,
    },
    AgentTaskDelegated {
        task_id: String,
        objective: String,
    },
    AgentTaskFinalizing {
        task_id: String,
        objective: String,
    },
    AgentTaskCompleted {
        task_id: String,
        objective: String,
        result: String,
    },
    AgentTaskFailed {
        task_id: String,
        message: String,
    },
    AgentPermissionRequested {
        task_id: String,
        agent_name: String,
        description: String,
        options: Vec<seneschal_common::PermissionOptionWire>,
    },
    AgentPermissionResolved {
        task_id: String,
        option_id: String,
    },
}

impl ControlClientBuilder {
    /// Create a new builder with default settings.
    pub fn new() -> Self {
        Self {
            base_url: "http://127.0.0.1:8080".to_string(),
            token: None,
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(5),
        }
    }

    /// Set the base URL for the control API.
    pub fn base_url(mut self, url: &str) -> Self {
        self.base_url = url.trim_end_matches('/').to_string();
        self
    }

    /// Set the Control API bearer token. Credentials are sent only in the
    /// `Authorization` header, never in URLs.
    pub fn token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.token = if token.is_empty() { None } else { Some(token) };
        self
    }

    /// Set the request timeout.
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = duration;
        self
    }

    /// Set the connection timeout.
    pub fn connect_timeout(mut self, duration: Duration) -> Self {
        self.connect_timeout = duration;
        self
    }

    /// Build the `ControlClient`.
    pub fn build(self) -> Result<ControlClient> {
        let client = Client::builder()
            .tcp_keepalive(Duration::from_secs(60))
            .tcp_nodelay(true)
            .connect_timeout(self.connect_timeout)
            .timeout(self.timeout)
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .context("failed to build HTTP client")?;

        Ok(ControlClient {
            client,
            base_url: self.base_url,
            token: self.token,
        })
    }
}

impl Default for ControlClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlClient {
    /// Create a new client with default settings. When no explicit token is
    /// configured, `CONTROL_ACCESS_TOKEN` (and accepted aliases) is used.
    pub async fn new(base_url: &str) -> Result<Self> {
        let token = super::security::env_first(&[
            "CONTROL_ACCESS_TOKEN",
            "CONTROL_API_TOKEN",
            "CONTROL_AUTH_TOKEN",
            "CONTROL_API_KEY",
            "CONTROL_TOKEN",
            "SENESCHAL_CONTROL_TOKEN",
            "SENESCHAL_CONTROL_ACCESS_TOKEN",
        ]);
        let mut builder = Self::builder().base_url(base_url);
        if let Some(token) = token {
            builder = builder.token(token);
        }
        builder.build()
    }

    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    /// Create a builder for custom configuration.
    pub fn builder() -> ControlClientBuilder {
        ControlClientBuilder::new()
    }

    // ============================================================================
    // HEALTH & STATE
    // ============================================================================

    /// Check if the seneschal control server is healthy.
    pub async fn health_check(&self) -> Result<HealthResponse, ControlClientError> {
        let url = format!("{}/control/health", self.base_url);
        let response = self
            .authorize(self.client.get(&url))
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;

        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }

        response
            .json::<HealthResponse>()
            .await
            .map_err(ControlClientError::HttpError)
    }

    /// Get the current pipeline state.
    pub async fn get_state(&self) -> Result<StateResponse, ControlClientError> {
        let url = format!("{}/control/state", self.base_url);
        let response = self
            .authorize(self.client.get(&url))
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;

        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }

        response
            .json::<StateResponse>()
            .await
            .map_err(ControlClientError::HttpError)
    }

    /// Get the conversation history.
    pub async fn get_history(&self) -> Result<Vec<serde_json::Value>, ControlClientError> {
        let url = format!("{}/control/history", self.base_url);
        let response = self
            .authorize(self.client.get(&url))
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;

        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }

        response
            .json::<Vec<serde_json::Value>>()
            .await
            .map_err(ControlClientError::HttpError)
    }

    // ============================================================================
    // CONTROL ACTIONS
    // ============================================================================

    /// Mute or unmute TTS output.
    pub async fn set_mute(&self, muted: bool) -> Result<(), ControlClientError> {
        let url = format!("{}/control/mute", self.base_url);
        let body = MuteRequest { muted };

        let response = self
            .authorize(self.client.post(&url))
            .json(&body)
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;

        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }

        Ok(())
    }

    /// Trigger barge-in to interrupt current speech.
    pub async fn barge_in(&self) -> Result<(), ControlClientError> {
        let url = format!("{}/control/barge_in", self.base_url);

        let response = self
            .authorize(self.client.post(&url))
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;

        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }

        Ok(())
    }

    /// Send text input to the pipeline (bypasses STT).
    pub async fn send_input(&self, text: &str) -> Result<(), ControlClientError> {
        let url = format!("{}/control/input", self.base_url);
        let body = InputRequest {
            text: text.to_string(),
        };

        let response = self
            .authorize(self.client.post(&url))
            .json(&body)
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;

        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }

        Ok(())
    }

    // ============================================================================
    // REVIEW SURFACES (issue #60)
    // ============================================================================

    /// Load profile, rules, memories and their audit trail.
    pub async fn get_memory_review(&self) -> Result<serde_json::Value, ControlClientError> {
        self.get_json("/control/memory").await
    }

    /// List the external-action audit trail.
    pub async fn get_action_audit(&self) -> Result<serde_json::Value, ControlClientError> {
        self.get_json("/control/actions").await
    }

    /// Revert a previously applied memory/context action.
    pub async fn revert_action(&self, id: &str) -> Result<serde_json::Value, ControlClientError> {
        self.post_json(
            &format!("/control/actions/{id}/revert"),
            &serde_json::json!({}),
        )
        .await
    }

    /// Pending approval actions and PermissionGate slots.
    pub async fn get_approvals(&self) -> Result<serde_json::Value, ControlClientError> {
        self.get_json("/control/approvals").await
    }

    /// Approve or deny a pending approval by audit/task id.
    pub async fn resolve_approval(&self, id: &str, allow: bool) -> Result<(), ControlClientError> {
        let path = if allow {
            format!("/control/approvals/{id}/approve")
        } else {
            format!("/control/approvals/{id}/deny")
        };
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .authorize(self.client.post(&url))
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;
        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }
        Ok(())
    }

    /// Durable task ledger joined with pending action approvals.
    pub async fn get_tasks(&self) -> Result<serde_json::Value, ControlClientError> {
        self.get_json("/control/tasks").await
    }

    async fn get_json(&self, path: &str) -> Result<serde_json::Value, ControlClientError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .authorize(self.client.get(&url))
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;
        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }
        response
            .json::<serde_json::Value>()
            .await
            .map_err(ControlClientError::HttpError)
    }

    async fn post_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, ControlClientError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self
            .authorize(self.client.post(&url))
            .json(body)
            .send()
            .await
            .map_err(ControlClientError::HttpError)?;
        if !response.status().is_success() {
            let status = response.status();
            let message = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(ControlClientError::ApiError { status, message });
        }
        response
            .json::<serde_json::Value>()
            .await
            .map_err(ControlClientError::HttpError)
    }

    // ============================================================================
    // SSE STREAMING
    // ============================================================================

    /// Subscribe to the SSE event stream.
    ///
    /// Returns a channel receiver that will receive events as they occur.
    /// The channel has a buffer of 100 events.
    pub async fn subscribe_events(
        &self,
    ) -> Result<mpsc::Receiver<ClientControlEvent>, ControlClientError> {
        let url = format!("{}/control/events", self.base_url);
        let (tx, rx) = mpsc::channel(100);
        let client = self.client.clone();
        let token = self.token.clone();

        tokio::spawn(async move {
            let mut request = client.get(&url).header(header::ACCEPT, "text/event-stream");
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = match request.send().await {
                Ok(resp) => resp,
                Err(e) => {
                    error!(target: "control_client", "Failed to connect to SSE stream: {}", e);
                    return;
                }
            };

            if !response.status().is_success() {
                error!(target: "control_client", "SSE connection failed: {}", response.status());
                return;
            }

            let mut stream = response.bytes_stream();
            let mut buffer = String::new();

            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        buffer.push_str(&String::from_utf8_lossy(&bytes));

                        // Process complete SSE events in buffer
                        while let Some(pos) = buffer.find("\n\n") {
                            let event_text = buffer[..pos].to_string();
                            buffer = buffer[pos + 2..].to_string();

                            if let Some(event) = Self::parse_sse_event(&event_text)
                                && tx.send(event).await.is_err()
                            {
                                trace!(target: "control_client", "Event receiver dropped, closing SSE stream");
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        error!(target: "control_client", "SSE stream error: {}", e);
                        break;
                    }
                }
            }

            debug!(target: "control_client", "SSE stream closed");
        });

        Ok(rx)
    }

    /// Parse a single SSE event from text.
    fn parse_sse_event(text: &str) -> Option<ClientControlEvent> {
        let mut data = None;

        for line in text.lines() {
            if let Some(d) = line.strip_prefix("data: ") {
                data = Some(d);
            }
        }

        let data = data?;

        match serde_json::from_str::<ClientControlEvent>(data) {
            Ok(event) => Some(event),
            Err(e) => {
                warn!(target: "control_client", "Failed to parse SSE event: {} (data: {})", e, data);
                None
            }
        }
    }

    // ============================================================================
    // AI-AGENT TESTING UTILITIES
    // ============================================================================

    /// Wait for the pipeline to reach a specific state.
    pub async fn wait_for_state(
        &self,
        expected_state: &str,
        timeout: Duration,
    ) -> Result<(), ControlClientError> {
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            if tokio::time::Instant::now() > deadline {
                return Err(ControlClientError::WaitTimeout(timeout));
            }

            let state = self.get_state().await?;
            if state.state == expected_state {
                return Ok(());
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Wait for a specific event matching the predicate.
    pub async fn wait_for_event<F>(
        &self,
        predicate: F,
        timeout: Duration,
    ) -> Result<ClientControlEvent, ControlClientError>
    where
        F: Fn(&ClientControlEvent) -> bool,
    {
        let mut rx = self.subscribe_events().await?;
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());

            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(event)) => {
                    if predicate(&event) {
                        return Ok(event);
                    }
                }
                Ok(None) => {
                    return Err(ControlClientError::StreamClosed);
                }
                Err(_) => {
                    return Err(ControlClientError::WaitTimeout(timeout));
                }
            }
        }
    }

    /// Poll state until a predicate returns true.
    pub async fn poll_state<F>(
        &self,
        predicate: F,
        timeout: Duration,
        interval: Duration,
    ) -> Result<StateResponse, ControlClientError>
    where
        F: Fn(&StateResponse) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            if tokio::time::Instant::now() > deadline {
                return Err(ControlClientError::WaitTimeout(timeout));
            }

            let state = self.get_state().await?;
            if predicate(&state) {
                return Ok(state);
            }

            tokio::time::sleep(interval).await;
        }
    }

    /// Assert that the current state matches expected value.
    pub async fn assert_state(&self, expected: &str) -> Result<(), ControlClientError> {
        let state = self.get_state().await?;
        if state.state != expected {
            return Err(ControlClientError::StateAssertionFailed {
                expected: expected.to_string(),
                actual: state.state,
            });
        }
        Ok(())
    }

    /// Execute an action and wait for expected state transition.
    ///
    /// This is useful for testing state machine transitions:
    /// - Ensure we're in `from_state`
    /// - Execute the action
    /// - Wait for transition to `to_state`
    pub async fn transaction<F>(
        &self,
        from_state: &str,
        action: F,
        to_state: &str,
        timeout: Duration,
    ) -> Result<(), ControlClientError>
    where
        F: std::future::Future<Output = Result<(), ControlClientError>>,
    {
        // Verify starting state
        self.assert_state(from_state).await?;

        // Execute the action
        action.await?;

        // Wait for destination state
        self.wait_for_state(to_state, timeout).await
    }

    /// Convenience: Send input and wait for processing to complete.
    pub async fn send_input_and_wait(
        &self,
        text: &str,
        timeout: Duration,
    ) -> Result<String, ControlClientError> {
        // Subscribe to events before sending input
        let mut rx = self.subscribe_events().await?;

        // Send the input
        self.send_input(text).await?;

        // Collect the full LLM response
        let mut full_response = String::new();
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());

            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(event)) => match event {
                    ClientControlEvent::LlmToken { token, .. } => {
                        full_response.push_str(&token);
                    }
                    ClientControlEvent::LlmDone { full_text, .. } => {
                        full_response = full_text;
                        return Ok(full_response);
                    }
                    _ => {}
                },
                Ok(None) => {
                    return Err(ControlClientError::StreamClosed);
                }
                Err(_) => {
                    return Err(ControlClientError::WaitTimeout(timeout));
                }
            }
        }
    }
}

use futures_util::StreamExt;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_control_client_builder() {
        let client = ControlClient::builder()
            .base_url("http://localhost:9090")
            .timeout(Duration::from_secs(60))
            .build()
            .expect("failed to build client");

        assert_eq!(client.base_url, "http://localhost:9090");
    }

    #[test]
    fn test_parse_sse_event() {
        let event_text =
            "data: {\"type\": \"state_changed\", \"state\": \"idle\", \"utterance_id\": null}";
        let event = ControlClient::parse_sse_event(event_text);

        assert!(event.is_some());
        match event.unwrap() {
            ClientControlEvent::StateChanged {
                state,
                utterance_id,
                pause_reason,
            } => {
                assert_eq!(state, "idle");
                assert_eq!(utterance_id, None);
                assert_eq!(pause_reason, None);
            }
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_parse_sse_event_paused() {
        let event_text = "data: {\"type\":\"state_changed\",\"state\":\"paused\",\"utterance_id\":null,\"pause_reason\":\"consolidation\"}";
        let event = ControlClient::parse_sse_event(event_text).expect("parse");
        match event {
            ClientControlEvent::StateChanged {
                state,
                pause_reason,
                ..
            } => {
                assert_eq!(state, "paused");
                assert_eq!(pause_reason.as_deref(), Some("consolidation"));
            }
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_parse_sse_conversation_mode_changed() {
        let event_text =
            "data: {\"type\":\"conversation_mode_changed\",\"mode\":\"ambient_locked\"}";
        let event = ControlClient::parse_sse_event(event_text).expect("parse");
        match event {
            ClientControlEvent::ConversationModeChanged { mode } => {
                assert_eq!(mode, "ambient_locked");
            }
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn state_response_accepts_legacy_payloads_without_mode() {
        let legacy = r#"{"state":"idle","utterance_id":null,"tts_muted":false}"#;
        let state: StateResponse = serde_json::from_str(legacy).expect("legacy state");
        assert_eq!(state.conversation_mode, None);

        let current = r#"{"state":"idle","utterance_id":null,"tts_muted":false,"conversation_mode":"ambient"}"#;
        let state: StateResponse = serde_json::from_str(current).expect("current state");
        assert_eq!(state.conversation_mode.as_deref(), Some("ambient"));
    }

    #[test]
    fn test_parse_sse_stt_partial() {
        let event_text = "data: {\"type\":\"stt_partial\",\"segment_seq\":4,\"revision\":2,\"text\":\"Hola, señor.\",\"legacy_delta\":false}";
        let event = ControlClient::parse_sse_event(event_text).expect("parse");
        match event {
            ClientControlEvent::SttPartial {
                segment_seq,
                revision,
                text,
                legacy_delta,
            } => {
                assert_eq!(segment_seq, 4);
                assert_eq!(revision, 2);
                assert_eq!(text, "Hola, señor.");
                assert!(!legacy_delta);
            }
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_parse_sse_stt_shadow_report() {
        let event_text = "data: {\"type\":\"stt_shadow_report\",\"report\":{\"segment_seq\":4,\"last_revision\":2,\"partial_count\":2,\"legacy_delta_count\":0,\"changed_partial_count\":1,\"max_revision_depth_chars\":3,\"total_changed_prefix_chars\":1}}";
        let event = ControlClient::parse_sse_event(event_text).expect("parse");
        match event {
            ClientControlEvent::SttShadowReport { report } => {
                assert_eq!(report.segment_seq, 4);
                assert_eq!(report.last_revision, 2);
                assert_eq!(report.partial_count, 2);
                assert_eq!(report.first_partial_latency_ms, None);
            }
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_parse_sse_system_notification() {
        let event_text = "data: {\"type\":\"system_notification\",\"text\":\"hi\"}";
        let event = ControlClient::parse_sse_event(event_text).expect("parse");
        match event {
            ClientControlEvent::SystemNotification { text } => assert_eq!(text, "hi"),
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_parse_sse_event_transcript() {
        let event_text =
            "data: {\"type\": \"transcript\", \"utterance_id\": 42, \"text\": \"Hello\"}";
        let event = ControlClient::parse_sse_event(event_text);

        assert!(event.is_some());
        match event.unwrap() {
            ClientControlEvent::Transcript {
                utterance_id,
                text,
                source,
            } => {
                assert_eq!(utterance_id, 42);
                assert_eq!(text, "Hello");
                assert_eq!(source, None);
            }
            _ => panic!("wrong event type"),
        }
    }

    #[test]
    fn test_parse_sse_event_transcript_source() {
        let event_text = "data: {\"type\":\"transcript\",\"utterance_id\":42,\"text\":\"Hello\",\"source\":\"text\"}";
        let event = ControlClient::parse_sse_event(event_text).expect("parse");
        match event {
            ClientControlEvent::Transcript { source, .. } => {
                assert_eq!(source.as_deref(), Some("text"));
            }
            _ => panic!("wrong event type"),
        }
    }
}
