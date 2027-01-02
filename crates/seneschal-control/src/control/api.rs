use std::convert::Infallible;
use std::net::SocketAddr;
#[cfg(test)]
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::extract::{Extension, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;
use tracing::error;

#[cfg(test)]
fn parse_bind_host(value: Option<&str>) -> anyhow::Result<IpAddr> {
    match value {
        Some(host) => host
            .parse::<IpAddr>()
            .map_err(|error| anyhow::anyhow!("invalid CONTROL_HOST '{host}': {error}")),
        None => Ok(Ipv4Addr::LOCALHOST.into()),
    }
}

#[cfg(test)]
mod bind_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn control_bind_defaults_to_loopback() {
        assert_eq!(
            parse_bind_host(None).expect("default host"),
            IpAddr::from(Ipv4Addr::LOCALHOST)
        );
    }

    #[test]
    fn control_host_accepts_loopback_and_rejects_bad_values() {
        assert_eq!(
            parse_bind_host(Some("127.0.0.1")).expect("valid host"),
            IpAddr::from(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            parse_bind_host(Some("0.0.0.0")).expect("valid host"),
            IpAddr::from(Ipv4Addr::UNSPECIFIED)
        );
        assert!(parse_bind_host(Some("not-an-address")).is_err());
    }
}
use uuid::Uuid;

use super::security::{AuthFailure, ControlSecurity, auth_failure_response, query_has_credentials};

use super::audio::{
    AudioControl, AudioTestError, AudioTestErrorCode, AudioTestKind, TestDurationBody,
    setting_string,
};
use super::broadcast::ControlEvent;
use super::models::{ModelControl, ModelError};
use super::onboarding;
use super::state::ControlState;
use seneschal_common::settings::SettingsPatch;
use seneschal_core::pipeline::frames::PipelineFrame;

/// Build the Control router using environment-configured authentication.
/// Without a configured token the router fails closed (every request 401).
pub fn router(state: Arc<ControlState>) -> Router {
    let port = std::env::var("CONTROL_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    router_with_security(state, Arc::new(ControlSecurity::from_env(port)))
}

/// Build the authenticated Control router with explicit security state.
pub fn router_with_security(state: Arc<ControlState>, security: Arc<ControlSecurity>) -> Router {
    Router::new()
        .route("/control/sessions", get(get_sessions))
        .route("/control/sessions/{id}/messages", get(get_session_messages))
        .route("/control/events", get(sse_events))
        .route("/control/state", get(get_state))
        .route("/control/history", get(get_history))
        .route("/control/health", get(get_health))
        .route("/control/pair", post(post_pair))
        .route("/control/pairing", get(get_pairing))
        .route("/control/mute", post(post_mute))
        .route("/control/barge_in", post(post_barge_in))
        .route("/control/input", post(post_input))
        .route("/control/permissions", get(get_permissions))
        .route("/control/permission", post(post_permission))
        .route("/control/memory", get(get_memory_review))
        .route("/control/actions", get(get_action_audit))
        .route("/control/actions/{id}/revert", post(post_action_revert))
        .route("/control/approvals", get(get_approvals))
        .route(
            "/control/approvals/{id}/approve",
            post(post_approval_approve),
        )
        .route("/control/approvals/{id}/deny", post(post_approval_deny))
        .route("/control/tasks", get(get_tasks))
        .route("/control/config", get(get_config))
        .route("/control/config/validate", post(post_config_validate))
        .route("/control/config/apply", post(post_config_apply))
        .route("/control/management", get(get_management))
        .route(
            "/control/management/{id}/approve",
            post(post_management_approve),
        )
        .route(
            "/control/management/{id}/apply",
            post(post_management_apply),
        )
        .route(
            "/control/management/{id}/rollback",
            post(post_management_rollback),
        )
        .route("/control/onboarding/defaults", get(get_onboarding_defaults))
        .route(
            "/control/onboarding/test-llm",
            post(post_onboarding_test_llm),
        )
        .route("/control/models", get(get_models))
        .route("/control/models/{id}", delete(delete_model))
        .route("/control/models/{id}/download", post(post_model_download))
        .route("/control/models/{id}/cancel", post(post_model_cancel))
        .route("/control/models/{id}/activate", post(post_model_activate))
        .route("/control/nemo/services", get(get_nemo_services))
        .route(
            "/control/nemo/services/{id}/start",
            post(post_nemo_service_start),
        )
        .route(
            "/control/nemo/services/{id}/stop",
            post(post_nemo_service_stop),
        )
        .route(
            "/control/nemo/services/{id}/download-weights",
            post(post_nemo_weights),
        )
        .route("/control/audio/devices", get(get_audio_devices))
        .route("/control/audio/status", get(get_audio_status))
        .route("/control/audio/permission", post(post_audio_permission))
        .route("/control/audio/preview-tts", post(post_audio_preview_tts))
        .route("/control/audio/speaker-test", post(post_audio_speaker_test))
        .route("/control/audio/mic-test", post(post_audio_mic_test))
        .route("/control/audio/loopback", post(post_audio_loopback))
        .with_state(state)
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&security),
            security_middleware,
        ))
}

async fn security_middleware(
    State(security): State<Arc<ControlSecurity>>,
    mut request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    if let Err(message) = security
        .policy()
        .check_request_headers(Some(&method), request.headers())
    {
        return error_json(StatusCode::FORBIDDEN, message);
    }
    if query_has_credentials(request.uri()) {
        return error_json(
            StatusCode::UNAUTHORIZED,
            "credentials must not be sent in query strings",
        );
    }
    if let Err(retry_after) = security.limiter().check_request() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(
                header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after.to_string())
                    .unwrap_or(HeaderValue::from_static("60")),
            )],
            Json(serde_json::json!({ "error": "rate limit exceeded; try again later" })),
        )
            .into_response();
    }
    request.extensions_mut().insert(Arc::clone(&security));
    let path = request.uri().path().to_string();
    let pairing_exchange = path == "/control/pair" && method == axum::http::Method::POST;
    if !pairing_exchange && let Err(failure) = security.authenticate_headers(request.headers()) {
        return auth_failure_http(failure);
    }
    next.run(request).await
}

fn error_json(status: StatusCode, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

fn auth_failure_http(failure: AuthFailure) -> Response {
    let (status, message) = auth_failure_response(failure);
    let mut response = error_json(status, message);
    if status == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    }
    response
}

#[derive(Deserialize)]
struct PairBody {
    code: String,
}

async fn post_pair(
    Extension(security): Extension<Arc<ControlSecurity>>,
    Json(body): Json<PairBody>,
) -> Response {
    match security.redeem_pairing_code(&body.code) {
        Ok((token, expires_in_secs)) => Json(serde_json::json!({
            "token": token,
            "token_type": "Bearer",
            "expires_in_secs": expires_in_secs,
        }))
        .into_response(),
        Err(failure) => auth_failure_http(failure),
    }
}

async fn get_pairing(Extension(security): Extension<Arc<ControlSecurity>>) -> Response {
    let view = security.pairing_view();
    Json(serde_json::json!({
        "code": view.code,
        "expires_in_secs": view.expires_in_secs,
        "qr_uri": view.qr_uri,
    }))
    .into_response()
}

pub async fn start_control_server(port: u16, state: Arc<ControlState>) -> anyhow::Result<()> {
    let security = Arc::new(ControlSecurity::from_env(port));
    start_control_server_with_security(port, state, security).await
}

pub async fn start_control_server_with_security(
    port: u16,
    state: Arc<ControlState>,
    security: Arc<ControlSecurity>,
) -> anyhow::Result<()> {
    let app = router_with_security(state, Arc::clone(&security));
    let host = security.bind_host();
    let addr = SocketAddr::new(host, port);
    tracing::info!(
        target: "control",
        "Control API listening on {addr} (authentication required)"
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

/// SSE event stream from a control broadcast subscription.
///
/// No cumulative byte cap: long sessions stay open. Lagging subscribers get an
/// `Error { Missed N events }` event and should resync via `GET /control/state`.
pub(crate) fn control_event_sse_stream(
    rx: tokio::sync::broadcast::Receiver<ControlEvent>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Ok(event) => {
                let json = serde_json::to_string(&event).unwrap_or_default();
                Some((Ok(Event::default().data(json)), rx))
            }
            Err(RecvError::Lagged(n)) => {
                let err = ControlEvent::Error {
                    message: format!("Missed {n} events (subscriber lagged)"),
                };
                let json = serde_json::to_string(&err).unwrap_or_default();
                Some((Ok(Event::default().data(json)), rx))
            }
            Err(RecvError::Closed) => None,
        }
    })
}

async fn sse_events(
    State(state): State<Arc<ControlState>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.broadcast.subscribe();
    Sse::new(control_event_sse_stream(rx)).keep_alive(KeepAlive::default())
}

async fn get_state(State(state): State<Arc<ControlState>>) -> impl IntoResponse {
    let ps = state.pipeline_state_rx.borrow().clone();
    let muted = state.tts_muted.load(Ordering::SeqCst);
    let mut body = serde_json::json!({
        "state": ps.control_wire_state(),
        "utterance_id": ps.utterance_id(),
        "tts_muted": muted,
        "conversation_mode": state.conv_mode.get().wire_token(),
    });
    if let Some(reason) = ps.control_pause_reason() {
        body["pause_reason"] = serde_json::json!(reason);
    }
    Json(body)
}

async fn get_history(State(state): State<Arc<ControlState>>) -> impl IntoResponse {
    let messages = state.llm_session.lock().unwrap().messages.clone();
    Json(messages)
}

async fn get_health() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "healthy",
        "service": "seneschal-control",
    }))
}

#[derive(Deserialize)]
struct MuteBody {
    muted: bool,
}

async fn post_mute(
    State(state): State<Arc<ControlState>>,
    Json(body): Json<MuteBody>,
) -> StatusCode {
    state.tts_muted.store(body.muted, Ordering::SeqCst);
    state
        .broadcast
        .send(ControlEvent::MuteChanged { muted: body.muted });
    StatusCode::NO_CONTENT
}

async fn post_barge_in(State(state): State<Arc<ControlState>>) -> StatusCode {
    let _ = state.barge_in_tx.send(0);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct InputBody {
    text: String,
}

async fn post_input(
    State(state): State<Arc<ControlState>>,
    Json(body): Json<InputBody>,
) -> StatusCode {
    if state.permission_gate.has_pending_or_resolving() {
        state.broadcast.send(ControlEvent::Error {
            message: "permission pending — use POST /control/permission".into(),
        });
        return StatusCode::CONFLICT;
    }
    if state
        .transcript_tx
        .send(PipelineFrame::TextInput { text: body.text })
        .await
        .is_err()
    {
        error!(target: "control", "transcript_tx closed");
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    StatusCode::NO_CONTENT
}

async fn get_permissions(State(state): State<Arc<ControlState>>) -> impl IntoResponse {
    Json(state.permission_gate.list())
}

async fn get_config(State(state): State<Arc<ControlState>>) -> impl IntoResponse {
    Json(state.settings.snapshot().await)
}

async fn post_config_validate(
    State(state): State<Arc<ControlState>>,
    Json(patch): Json<SettingsPatch>,
) -> impl IntoResponse {
    Json(state.settings.validate(&patch).await)
}

async fn post_config_apply(
    State(state): State<Arc<ControlState>>,
    Json(patch): Json<SettingsPatch>,
) -> impl IntoResponse {
    match state.settings.apply(&patch).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(errors) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "ok": false, "errors": errors })),
        )
            .into_response(),
    }
}

#[allow(clippy::result_large_err)]
fn management_control(
    state: &ControlState,
) -> Result<Arc<seneschal_settings::ManagementService>, Response> {
    state.management.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "code": "management_unavailable",
                    "message": "Transactional settings management is not wired in this daemon",
                }
            })),
        )
            .into_response()
    })
}

async fn get_management(State(state): State<Arc<ControlState>>) -> Response {
    match management_control(&state) {
        Ok(management) => match management.list() {
            Ok(records) => Json(records).into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": error })),
            )
                .into_response(),
        },
        Err(response) => response,
    }
}

async fn post_management_approve(
    State(state): State<Arc<ControlState>>,
    Path(id): Path<String>,
) -> Response {
    match management_control(&state) {
        Ok(management) => match management.approve(&id) {
            Ok(record) => Json(record).into_response(),
            Err(error) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "ok": false, "error": error })),
            )
                .into_response(),
        },
        Err(response) => response,
    }
}

async fn post_management_apply(
    State(state): State<Arc<ControlState>>,
    Path(id): Path<String>,
) -> Response {
    match management_control(&state) {
        Ok(management) => match management.apply(&id).await {
            Ok(outcome) => Json(outcome).into_response(),
            Err(error) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "ok": false, "error": error })),
            )
                .into_response(),
        },
        Err(response) => response,
    }
}

async fn post_management_rollback(
    State(state): State<Arc<ControlState>>,
    Path(id): Path<String>,
) -> Response {
    match management_control(&state) {
        Ok(management) => match management.rollback(&id).await {
            Ok(outcome) => Json(outcome).into_response(),
            Err(error) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "ok": false, "error": error })),
            )
                .into_response(),
        },
        Err(response) => response,
    }
}

/// Per-OS recommendation for the first-run wizard (issue #36).
async fn get_onboarding_defaults(State(state): State<Arc<ControlState>>) -> impl IntoResponse {
    Json(onboarding::defaults(state.gpu_available))
}

/// BYO endpoint connection + tool-call probe (issue #54).
async fn post_onboarding_test_llm(
    Json(request): Json<onboarding::EndpointTestRequest>,
) -> impl IntoResponse {
    let result = onboarding::test_llm_endpoint(&request).await;
    if result.ok {
        Json(result).into_response()
    } else {
        (StatusCode::UNPROCESSABLE_ENTITY, Json(result)).into_response()
    }
}

#[allow(clippy::result_large_err)]
fn audio_control(state: &ControlState) -> Result<Arc<AudioControl>, Response> {
    state.audio.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "code": "audio_unavailable",
                    "message": "Audio diagnostics are not wired in this daemon",
                }
            })),
        )
            .into_response()
    })
}

#[allow(clippy::result_large_err)]
fn models_control(state: &ControlState) -> Result<Arc<ModelControl>, Response> {
    state.models.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "code": "models_unavailable",
                    "message": "The model manager is not wired in this daemon",
                }
            })),
        )
            .into_response()
    })
}

fn model_error_response(error: ModelError) -> Response {
    match error {
        ModelError::Validation(errors) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "ok": false, "errors": errors })),
        )
            .into_response(),
        other => {
            let status = StatusCode::from_u16(other.status_code())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (
                status,
                Json(serde_json::json!({
                    "error": {
                        "code": other.code(),
                        "message": other.to_string(),
                        "hint": other.hint(),
                    }
                })),
            )
                .into_response()
        }
    }
}

async fn get_models(State(state): State<Arc<ControlState>>) -> Response {
    match models_control(&state) {
        Ok(models) => Json(models.catalog().await).into_response(),
        Err(response) => response,
    }
}

async fn post_model_download(
    State(state): State<Arc<ControlState>>,
    Path(model_id): Path<String>,
) -> Response {
    let models = match models_control(&state) {
        Ok(models) => models,
        Err(response) => return response,
    };
    match models.start_download(&model_id).await {
        Ok(snapshot) => (StatusCode::ACCEPTED, Json(snapshot)).into_response(),
        Err(error) => model_error_response(error),
    }
}

async fn post_model_cancel(
    State(state): State<Arc<ControlState>>,
    Path(model_id): Path<String>,
) -> Response {
    let models = match models_control(&state) {
        Ok(models) => models,
        Err(response) => return response,
    };
    match models.cancel_download(&model_id) {
        Ok(()) => Json(serde_json::json!({ "cancelled": true })).into_response(),
        Err(error) => model_error_response(error),
    }
}

async fn post_model_activate(
    State(state): State<Arc<ControlState>>,
    Path(model_id): Path<String>,
) -> Response {
    let models = match models_control(&state) {
        Ok(models) => models,
        Err(response) => return response,
    };
    match models.activate(&model_id).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => model_error_response(error),
    }
}

async fn delete_model(
    State(state): State<Arc<ControlState>>,
    Path(model_id): Path<String>,
) -> Response {
    let models = match models_control(&state) {
        Ok(models) => models,
        Err(response) => return response,
    };
    match models.delete(&model_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => model_error_response(error),
    }
}

async fn get_nemo_services(State(state): State<Arc<ControlState>>) -> Response {
    match models_control(&state) {
        Ok(models) => Json(models.nemo_services().await).into_response(),
        Err(response) => response,
    }
}

async fn post_nemo_service(
    state: Arc<ControlState>,
    service_id: String,
    action: seneschal_models::nemo::ComposeAction,
) -> Response {
    let models = match models_control(&state) {
        Ok(models) => models,
        Err(response) => return response,
    };
    match models.nemo_action(&service_id, action).await {
        Ok(status) => Json(status).into_response(),
        Err(error) => model_error_response(error),
    }
}

async fn post_nemo_service_start(
    State(state): State<Arc<ControlState>>,
    Path(service_id): Path<String>,
) -> Response {
    post_nemo_service(state, service_id, seneschal_models::nemo::ComposeAction::Up).await
}

async fn post_nemo_service_stop(
    State(state): State<Arc<ControlState>>,
    Path(service_id): Path<String>,
) -> Response {
    post_nemo_service(
        state,
        service_id,
        seneschal_models::nemo::ComposeAction::Stop,
    )
    .await
}

async fn post_nemo_weights(
    State(state): State<Arc<ControlState>>,
    Path(service_id): Path<String>,
) -> Response {
    let models = match models_control(&state) {
        Ok(models) => models,
        Err(response) => return response,
    };
    match models.download_nemo_weights(&service_id).await {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "started": true })),
        )
            .into_response(),
        Err(error) => model_error_response(error),
    }
}

fn audio_error_response(error: AudioTestError) -> Response {
    let status = match error.code {
        AudioTestErrorCode::InvalidDuration => StatusCode::BAD_REQUEST,
        AudioTestErrorCode::AudioBusy | AudioTestErrorCode::Cancelled => StatusCode::CONFLICT,
        AudioTestErrorCode::ProviderError => StatusCode::BAD_GATEWAY,
        AudioTestErrorCode::TestTimedOut => StatusCode::GATEWAY_TIMEOUT,
        AudioTestErrorCode::TestAssetError => StatusCode::INTERNAL_SERVER_ERROR,
        AudioTestErrorCode::CaptureUnavailable
        | AudioTestErrorCode::OutputUnavailable
        | AudioTestErrorCode::ChannelClosed => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, Json(serde_json::json!({ "error": error }))).into_response()
}

#[allow(clippy::result_large_err)]
async fn get_audio_devices(State(state): State<Arc<ControlState>>) -> Response {
    match audio_control(&state).and_then(|audio| {
        audio.devices().map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": {
                        "code": "device_enumeration_failed",
                        "message": format!("{error:#}"),
                    }
                })),
            )
                .into_response()
        })
    }) {
        Ok(inventory) => Json(inventory).into_response(),
        Err(response) => response,
    }
}

async fn get_audio_status(State(state): State<Arc<ControlState>>) -> Response {
    let audio = match audio_control(&state) {
        Ok(audio) => audio,
        Err(response) => return response,
    };
    let snapshot = state.settings.snapshot().await;
    let status = audio
        .status(
            setting_string(&snapshot, "audio_input_device"),
            setting_string(&snapshot, "audio_output_device"),
            setting_string(&snapshot, "stt_provider").unwrap_or_else(|| "unknown".to_string()),
            setting_string(&snapshot, "tts_provider").unwrap_or_else(|| "unknown".to_string()),
        )
        .await;
    Json(status).into_response()
}

async fn post_audio_permission(State(state): State<Arc<ControlState>>) -> Response {
    let audio = match audio_control(&state) {
        Ok(audio) => audio,
        Err(response) => return response,
    };
    Json(audio.request_microphone_permission().await).into_response()
}

async fn post_audio_preview_tts(State(state): State<Arc<ControlState>>) -> Response {
    let audio = match audio_control(&state) {
        Ok(audio) => audio,
        Err(response) => return response,
    };
    match audio.preview_tts().await {
        Ok(result) => Json(result).into_response(),
        Err(error) => audio_error_response(error),
    }
}

async fn post_audio_speaker_test(State(state): State<Arc<ControlState>>) -> Response {
    let audio = match audio_control(&state) {
        Ok(audio) => audio,
        Err(response) => return response,
    };
    match audio.speaker_test().await {
        Ok(result) => Json(result).into_response(),
        Err(error) => audio_error_response(error),
    }
}

async fn post_audio_mic_test(
    State(state): State<Arc<ControlState>>,
    Json(body): Json<TestDurationBody>,
) -> Response {
    capture_test_response(state, AudioTestKind::Mic, body.duration_secs).await
}

async fn post_audio_loopback(
    State(state): State<Arc<ControlState>>,
    Json(body): Json<TestDurationBody>,
) -> Response {
    capture_test_response(state, AudioTestKind::Loopback, body.duration_secs).await
}

async fn capture_test_response(
    state: Arc<ControlState>,
    kind: AudioTestKind,
    duration_secs: Option<u64>,
) -> Response {
    let audio = match audio_control(&state) {
        Ok(audio) => audio,
        Err(response) => return response,
    };
    match audio.capture_test(kind, duration_secs).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => audio_error_response(error),
    }
}

#[derive(Deserialize)]
struct PermissionBody {
    task_id: String,
    option_id: String,
}

#[allow(clippy::result_large_err)]
fn action_policy_control(
    state: &ControlState,
) -> Result<Arc<seneschal_common::action_policy::ActionPolicyService>, Response> {
    state.action_policy.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "code": "action_policy_unavailable",
                    "message": "The external-action policy service is not wired in this daemon",
                }
            })),
        )
            .into_response()
    })
}

#[allow(clippy::result_large_err)]
fn context_files_control(state: &ControlState) -> Result<seneschal_common::ContextFiles, Response> {
    state.context_files.clone().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "code": "context_files_unavailable",
                    "message": "Personal context files are not wired in this daemon",
                }
            })),
        )
            .into_response()
    })
}

async fn get_memory_review(State(state): State<Arc<ControlState>>) -> Response {
    let context = match context_files_control(&state) {
        Ok(context) => context,
        Err(response) => return response,
    };
    let profile = match context.load_profile_records().await {
        Ok(records) => records,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": format!("{error:#}") })),
            )
                .into_response();
        }
    };
    let rules = match context.load_rule_records().await {
        Ok(records) => records,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": format!("{error:#}") })),
            )
                .into_response();
        }
    };
    let memories = match context.load_memory_records().await {
        Ok(records) => records,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": format!("{error:#}") })),
            )
                .into_response();
        }
    };
    let actions = match action_policy_control(&state) {
        Ok(policy) => policy.list_audit(200).await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    Json(serde_json::json!({
        "profile": profile,
        "rules": rules,
        "memories": memories,
        "actions": actions,
    }))
    .into_response()
}

async fn get_action_audit(State(state): State<Arc<ControlState>>) -> Response {
    let policy = match action_policy_control(&state) {
        Ok(policy) => policy,
        Err(response) => return response,
    };
    match policy.list_audit(200).await {
        Ok(records) => Json(records).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "ok": false, "error": format!("{error:#}") })),
        )
            .into_response(),
    }
}

async fn post_action_revert(
    State(state): State<Arc<ControlState>>,
    Path(id): Path<String>,
) -> Response {
    let policy = match action_policy_control(&state) {
        Ok(policy) => policy,
        Err(response) => return response,
    };
    let context = match context_files_control(&state) {
        Ok(context) => context,
        Err(response) => return response,
    };
    match policy.revert(&id, &context).await {
        Ok(record) => Json(record).into_response(),
        Err(error) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "ok": false, "error": error })),
        )
            .into_response(),
    }
}

async fn get_approvals(State(state): State<Arc<ControlState>>) -> Response {
    let policy = match action_policy_control(&state) {
        Ok(policy) => policy,
        Err(response) => return response,
    };
    let actions = match policy.pending_approvals().await {
        Ok(actions) => actions,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": format!("{error:#}") })),
            )
                .into_response();
        }
    };
    Json(serde_json::json!({
        "permissions": state.permission_gate.list(),
        "actions": actions,
    }))
    .into_response()
}

async fn post_approval_approve(
    State(state): State<Arc<ControlState>>,
    Path(id): Path<String>,
) -> Response {
    resolve_action_approval(state, id, true).await
}

async fn post_approval_deny(
    State(state): State<Arc<ControlState>>,
    Path(id): Path<String>,
) -> Response {
    resolve_action_approval(state, id, false).await
}

async fn resolve_action_approval(state: Arc<ControlState>, id: String, allow: bool) -> Response {
    use seneschal_common::HttpPermissionResult;

    let option_id = if allow { "allow" } else { "deny" };
    let result = state.permission_gate.try_resolve_http(&id, option_id);
    let was_conflict = result == HttpPermissionResult::Conflict;
    match result {
        HttpPermissionResult::Ok => {
            state.broadcast.send(ControlEvent::AgentPermissionResolved {
                task_id: id,
                option_id: option_id.to_string(),
            });
            StatusCode::NO_CONTENT.into_response()
        }
        HttpPermissionResult::BadOption => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "invalid option" })),
        )
            .into_response(),
        HttpPermissionResult::ClosedCancelled => {
            state.broadcast.send(ControlEvent::AgentPermissionResolved {
                task_id: id,
                option_id: "cancelled".into(),
            });
            StatusCode::CONFLICT.into_response()
        }
        HttpPermissionResult::NotFound | HttpPermissionResult::Conflict => {
            // Also allow resolving by authorization id (used by voice/tools).
            let decision = if allow {
                seneschal_common::PermissionDecision::Always
            } else {
                seneschal_common::PermissionDecision::Reject
            };
            match state
                .permission_gate
                .resolve_by_authorization_id(&id, decision)
            {
                seneschal_common::ResolveOutcome::Sent => {
                    state.broadcast.send(ControlEvent::AgentPermissionResolved {
                        task_id: id,
                        option_id: option_id.to_string(),
                    });
                    StatusCode::NO_CONTENT.into_response()
                }
                seneschal_common::ResolveOutcome::ReceiverDropped => {
                    StatusCode::CONFLICT.into_response()
                }
                seneschal_common::ResolveOutcome::Unknown => {
                    if was_conflict {
                        StatusCode::CONFLICT.into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                }
            }
        }
    }
}

fn delegation_wire(record: &seneschal_common::db::DelegationRecord) -> serde_json::Value {
    let result_preview = record.result.as_deref().map(|text| {
        if text.chars().count() <= 500 {
            text.to_string()
        } else {
            let mut preview: String = text.chars().take(500).collect();
            preview.push('…');
            preview
        }
    });
    serde_json::json!({
        "delegation_id": record.delegation_id,
        "backend": record.backend,
        "kind": record.kind.as_str(),
        "execution_kind": record.execution_kind.as_str(),
        "status": record.status.as_str(),
        "delivery_status": record.delivery_status.as_str(),
        "objective": record.objective,
        "objective_preview": record.objective_preview(160),
        "result_preview": result_preview,
        "last_error": record.last_error,
        "recovery_attempts": record.recovery_attempts,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "completed_at": record.completed_at,
        "delivered_at": record.delivered_at,
        "terminal_event_claimed": record.terminal_event_claimed,
    })
}

async fn get_tasks(State(state): State<Arc<ControlState>>) -> Response {
    let delegations = match state.db.list_delegations(100).await {
        Ok(rows) => rows,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "ok": false, "error": format!("{error:#}") })),
            )
                .into_response();
        }
    };
    let pending = match &state.action_policy {
        Some(policy) => policy.pending_approvals().await.unwrap_or_default(),
        None => Vec::new(),
    };
    let by_id: std::collections::HashMap<&str, &seneschal_common::db::DelegationRecord> =
        delegations
            .iter()
            .map(|record| (record.delegation_id.as_str(), record))
            .collect();
    let tasks: Vec<serde_json::Value> = delegations
        .iter()
        .map(|record| {
            let mut value = delegation_wire(record);
            let task_approvals: Vec<&seneschal_common::action_policy::ActionAuditRecord> = pending
                .iter()
                .filter(|approval| {
                    approval.delegation_id.as_deref() == Some(record.delegation_id.as_str())
                        || approval.task_id.as_deref() == Some(record.delegation_id.as_str())
                })
                .collect();
            value["pending_approvals"] = serde_json::json!(task_approvals);
            value
        })
        .collect();
    let pending_approvals: Vec<serde_json::Value> = pending
        .iter()
        .map(|approval| {
            let mut value =
                serde_json::to_value(approval).unwrap_or_else(|_| serde_json::json!({}));
            if let Some(delegation_id) = approval
                .delegation_id
                .as_deref()
                .or(approval.task_id.as_deref())
                && let Some(task) = by_id.get(delegation_id)
            {
                value["task_objective"] = serde_json::json!(task.objective);
                value["task_status"] = serde_json::json!(task.status.as_str());
                value["task_kind"] = serde_json::json!(task.kind.as_str());
            }
            value
        })
        .collect();
    Json(serde_json::json!({
        "tasks": tasks,
        "pending_approvals": pending_approvals,
    }))
    .into_response()
}

async fn post_permission(
    State(state): State<Arc<ControlState>>,
    Json(body): Json<PermissionBody>,
) -> StatusCode {
    use seneschal_common::HttpPermissionResult;

    match state
        .permission_gate
        .try_resolve_http(&body.task_id, &body.option_id)
    {
        HttpPermissionResult::Ok => {
            state.broadcast.send(ControlEvent::AgentPermissionResolved {
                task_id: body.task_id,
                option_id: body.option_id,
            });
            StatusCode::NO_CONTENT
        }
        HttpPermissionResult::ClosedCancelled => {
            state.broadcast.send(ControlEvent::AgentPermissionResolved {
                task_id: body.task_id,
                option_id: "cancelled".into(),
            });
            StatusCode::CONFLICT
        }
        HttpPermissionResult::NotFound => StatusCode::NOT_FOUND,
        HttpPermissionResult::Conflict => StatusCode::CONFLICT,
        HttpPermissionResult::BadOption => StatusCode::BAD_REQUEST,
    }
}

// ── History API responses ────────────────────────────────────────────────────

#[derive(Serialize)]
struct SessionListEntry {
    id: String,
    created_at: String,
    is_active: bool,
}

#[derive(Serialize)]
struct MessageListEntry {
    id: i64,
    role: String,
    content: String,
    timestamp: String,
}

async fn get_sessions(State(state): State<Arc<ControlState>>) -> impl IntoResponse {
    match state.db.list_sessions_with_active().await {
        Ok(sessions) => {
            let entries: Vec<SessionListEntry> = sessions
                .into_iter()
                .map(|(id, created_at, is_active)| SessionListEntry {
                    id,
                    created_at,
                    is_active,
                })
                .collect();
            Json(entries)
        }
        Err(e) => {
            tracing::error!(target: "control", "Failed to list sessions: {e}");
            Json(Vec::<SessionListEntry>::new())
        }
    }
}

async fn get_session_messages(
    State(state): State<Arc<ControlState>>,
    Path(session_id_str): Path<String>,
) -> impl IntoResponse {
    let session_id = match Uuid::parse_str(&session_id_str) {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(target: "control", "Invalid session ID '{session_id_str}': {e}");
            return Json(Vec::<MessageListEntry>::new());
        }
    };

    match state
        .db
        .get_messages_with_timestamp_after_id(session_id, 0)
        .await
    {
        Ok(messages) => {
            let entries: Vec<MessageListEntry> = messages
                .into_iter()
                .map(|(id, role, content, timestamp)| MessageListEntry {
                    id,
                    role,
                    content,
                    timestamp,
                })
                .collect();
            Json(entries)
        }
        Err(e) => {
            tracing::error!(target: "control", "Failed to get messages for session {session_id_str}: {e}");
            Json(Vec::<MessageListEntry>::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::broadcast::ControlBroadcast;
    use futures_util::StreamExt;
    use seneschal_models::ModelManager;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::{broadcast, mpsc, watch};
    use tower::ServiceExt;

    use seneschal_core::pipeline::{PauseReason, PipelineState};

    const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn test_router(state: Arc<ControlState>) -> Router {
        router_with_security(state, Arc::new(ControlSecurity::new(TEST_TOKEN))).layer(
            middleware::from_fn(|mut req: Request, next: Next| async move {
                req.headers_mut().insert(
                    header::AUTHORIZATION,
                    HeaderValue::from_static("Bearer 0123456789abcdef0123456789abcdef"),
                );
                next.run(req).await
            }),
        )
    }

    /// Build a `ControlState` with the given pipeline state. The `/control/state`
    /// handler only reads the watch channel, so the DB is never queried.
    ///
    /// The returned `TempDir` must be kept alive for the duration of the test.
    async fn build_state(state: PipelineState) -> (Arc<ControlState>, tempfile::TempDir) {
        build_state_with_audio(state, false).await
    }

    async fn build_state_with_audio(
        state: PipelineState,
        with_audio: bool,
    ) -> (Arc<ControlState>, tempfile::TempDir) {
        let db_dir = tempfile::TempDir::new().unwrap();
        let db =
            seneschal_common::db::Database::new(db_dir.path().join("control.db").to_str().unwrap())
                .await
                .unwrap();
        let (barge_in_tx, _) = broadcast::channel::<u64>(8);
        let (transcript_tx, _) = mpsc::channel::<PipelineFrame>(8);
        let (_state_tx, pipeline_state_rx) = watch::channel(state);
        let (hot_tx, _hot_rx) = mpsc::channel::<seneschal_common::settings::HotSettings>(8);
        let tts = Arc::new(tokio::sync::RwLock::new(
            seneschal_core::tts::TtsEngine::Mock(seneschal_core::tts::mock_tts::MockTts::new().0),
        ));
        let settings = crate::control::settings::SettingsService::new(
            seneschal_common::config::Config::embedded_defaults(),
            Arc::clone(&tts),
            Arc::new(seneschal_core::audio::output::AudioOutput::null()),
            Arc::new(std::sync::Mutex::new(
                seneschal_common::settings::HotSettings {
                    language: "es".to_string(),
                    wake_word: "seneschal".to_string(),
                },
            )),
            hot_tx,
        )
        .unwrap();

        let audio = if with_audio {
            let (mic_tx, _mic_rx) = mpsc::channel(1);
            Some(Arc::new(AudioControl::new(
                tts,
                Arc::new(seneschal_core::audio::output::AudioOutput::null()),
                mic_tx,
                barge_in_tx.clone(),
                pipeline_state_rx.clone(),
                Arc::new(AtomicBool::new(false)),
                Arc::new(std::sync::Mutex::new(None)),
            )))
        } else {
            None
        };

        let permission_gate = Arc::new(seneschal_common::PermissionGate::new());
        let action_policy = Arc::new(seneschal_common::action_policy::ActionPolicyService::new(
            db.clone(),
            Arc::clone(&permission_gate),
        ));
        let context_files = seneschal_common::ContextFiles::new(db_dir.path());
        let control = Arc::new(ControlState {
            broadcast: ControlBroadcast::new(16),
            pipeline_state_rx,
            conv_mode: Arc::new(seneschal_common::tools::ConversationModeHandle::new(
                seneschal_common::tools::ConversationMode::Active,
            )),
            tts_muted: Arc::new(AtomicBool::new(false)),
            play_cancel: Arc::new(AtomicBool::new(false)),
            barge_in_tx,
            transcript_tx,
            llm_session: Arc::new(std::sync::Mutex::new(seneschal_core::llm::LlmSession::new(
                "sys",
            ))),
            db,
            permission_gate,
            settings: Arc::new(settings),
            management: None,
            action_policy: Some(action_policy),
            context_files: Some(context_files),
            audio,
            models: None,
            gpu_available: false,
        });
        (control, db_dir)
    }

    async fn get_state_json(state: Arc<ControlState>) -> (StatusCode, serde_json::Value) {
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/control/state")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    // ── Model manager (issue #35) ────────────────────────────────────────────

    const MODEL_PAYLOAD: &[u8] = b"api test model payload";

    fn test_spec(id: &str, rel_path: &str, url: &str) -> seneschal_models::ModelSpec {
        use sha2::{Digest, Sha256};
        seneschal_models::ModelSpec {
            id: id.to_string(),
            label: "Test model".to_string(),
            purpose: seneschal_models::ModelPurpose::Stt,
            backend: seneschal_models::ModelBackend::Whisper,
            files: vec![seneschal_models::ModelFile {
                rel_path: rel_path.to_string(),
                url: url.to_string(),
                size_bytes: MODEL_PAYLOAD.len() as u64,
                sha256: Some(hex::encode(Sha256::digest(MODEL_PAYLOAD))),
            }],
            requires: Vec::new(),
        }
    }

    async fn build_state_with_models(
        state: PipelineState,
        manager: ModelManager,
    ) -> (Arc<ControlState>, tempfile::TempDir) {
        let db_dir = tempfile::TempDir::new().unwrap();
        let db =
            seneschal_common::db::Database::new(db_dir.path().join("control.db").to_str().unwrap())
                .await
                .unwrap();
        let (barge_in_tx, _) = broadcast::channel::<u64>(8);
        let (transcript_tx, _) = mpsc::channel::<PipelineFrame>(8);
        let (_state_tx, pipeline_state_rx) = watch::channel(state);
        let (hot_tx, _hot_rx) = mpsc::channel::<seneschal_common::settings::HotSettings>(8);
        let tts = Arc::new(tokio::sync::RwLock::new(
            seneschal_core::tts::TtsEngine::Mock(seneschal_core::tts::mock_tts::MockTts::new().0),
        ));
        let settings = Arc::new(
            crate::control::settings::SettingsService::new(
                seneschal_common::config::Config::embedded_defaults(),
                Arc::clone(&tts),
                Arc::new(seneschal_core::audio::output::AudioOutput::null()),
                Arc::new(std::sync::Mutex::new(
                    seneschal_common::settings::HotSettings {
                        language: "es".to_string(),
                        wake_word: "seneschal".to_string(),
                    },
                )),
                hot_tx,
            )
            .unwrap(),
        );
        let workdir = std::env::current_dir().unwrap();
        let models = Arc::new(crate::control::models::ModelControl::with_manager(
            ControlBroadcast::new(16),
            Arc::clone(&settings),
            manager,
            &workdir,
        ));
        let control = Arc::new(ControlState {
            broadcast: ControlBroadcast::new(16),
            pipeline_state_rx,
            conv_mode: Arc::new(seneschal_common::tools::ConversationModeHandle::new(
                seneschal_common::tools::ConversationMode::Active,
            )),
            tts_muted: Arc::new(AtomicBool::new(false)),
            play_cancel: Arc::new(AtomicBool::new(false)),
            barge_in_tx,
            transcript_tx,
            llm_session: Arc::new(std::sync::Mutex::new(seneschal_core::llm::LlmSession::new(
                "sys",
            ))),
            db,
            permission_gate: Arc::new(seneschal_common::PermissionGate::new()),
            settings,
            management: None,
            action_policy: None,
            context_files: None,
            audio: None,
            models: Some(models),
            gpu_available: false,
        });
        (control, db_dir)
    }

    /// `/control/models` exposes the catalog with per-file states and the root.
    #[tokio::test]
    async fn models_endpoint_lists_catalog_with_states() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = ModelManager::with_catalog(
            dir.path().join("root"),
            dir.path(),
            vec![test_spec(
                "test-model",
                "test-model.bin",
                "https://example.invalid/m.bin",
            )],
        );
        let (state, _db_dir) = build_state_with_models(PipelineState::Idle, manager).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/control/models")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["root"].is_string());
        let models = json["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "test-model");
        assert_eq!(models[0]["state"], "missing");
        assert_eq!(models[0]["files"][0]["present"], false);
        assert!(models[0]["active"].is_boolean());
    }

    /// Download → completed → installed, through the REST endpoint.
    #[tokio::test]
    async fn model_download_completes_and_becomes_installed() {
        let dir = tempfile::TempDir::new().unwrap();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/model.bin"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(MODEL_PAYLOAD))
            .mount(&server)
            .await;
        let url = format!("{}/model.bin", server.uri());
        let root = dir.path().join("root");
        let manager = ModelManager::with_catalog(
            root.clone(),
            dir.path(),
            vec![test_spec("test-model", "test-model.bin", &url)],
        );
        let (state, _db_dir) = build_state_with_models(PipelineState::Idle, manager).await;
        let app = test_router(state);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/models/test-model/download")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        // Poll until the background task finishes.
        let mut installed = false;
        for _ in 0..100 {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/control/models")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if json["models"][0]["state"] == "installed" {
                installed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(installed, "download never reached installed state");
        assert!(root.join("test-model.bin").is_file());
    }

    /// Activate requires an installed model; unknown ids are 404.
    #[tokio::test]
    async fn activate_rejects_unknown_and_missing_models() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = ModelManager::with_catalog(
            dir.path().join("root"),
            dir.path(),
            vec![test_spec(
                "test-model",
                "test-model.bin",
                "https://example.invalid/m.bin",
            )],
        );
        let (state, _db_dir) = build_state_with_models(PipelineState::Idle, manager).await;
        let app = test_router(state);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/models/nope/activate")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/models/test-model/activate")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"]["code"], "model_not_installed");
    }

    /// Activating an installed model applies the restart-tier settings patch
    /// and writes absolute paths into the config file.
    #[test]
    fn activate_installed_model_applies_settings_patch() {
        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("settings.toml");
        std::fs::write(&config_path, "# config\n").unwrap();
        let config_str = config_path.to_string_lossy().into_owned();
        let root = dir.path().join("root");

        let _guard = crate::control::settings::tests::config_env_lock()
            .lock()
            .unwrap();
        temp_env::with_vars(
            [("SENECHAL_CONFIG_FILE", Some(config_str.as_str()))],
            || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let manager = ModelManager::with_catalog(
                        root.clone(),
                        dir.path(),
                        vec![test_spec(
                            "test-model",
                            "test-model.bin",
                            "https://example.invalid/m.bin",
                        )],
                    );
                    std::fs::create_dir_all(&root).unwrap();
                    std::fs::write(root.join("test-model.bin"), MODEL_PAYLOAD).unwrap();
                    let (state, _db_dir) =
                        build_state_with_models(PipelineState::Idle, manager).await;
                    let response = test_router(state)
                        .oneshot(
                            axum::http::Request::builder()
                                .method("POST")
                                .uri("/control/models/test-model/activate")
                                .body(axum::body::Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), StatusCode::OK);
                    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(json["tier"], "restart");

                    let persisted = std::fs::read_to_string(&config_path).unwrap();
                    let expected = root.join("test-model.bin").display().to_string();
                    assert!(
                        persisted.contains(&format!("whisper_model = \"{expected}\"")),
                        "persisted TOML was:\n{persisted}"
                    );
                });
            },
        );
    }

    /// Deleting a model that the active configuration points at is refused.
    #[test]
    fn delete_refuses_in_use_models() {
        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("settings.toml");
        std::fs::write(&config_path, "# config\n").unwrap();
        let config_str = config_path.to_string_lossy().into_owned();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("test-model.bin"), MODEL_PAYLOAD).unwrap();
        let manager = ModelManager::with_catalog(
            root.clone(),
            dir.path(),
            vec![test_spec(
                "test-model",
                "test-model.bin",
                "https://example.invalid/m.bin",
            )],
        );

        // The apply below writes the active TOML: pin it to a private file and
        // serialize with the other config-file tests.
        let _guard = crate::control::settings::tests::config_env_lock()
            .lock()
            .unwrap();
        temp_env::with_vars(
            [("SENECHAL_CONFIG_FILE", Some(config_str.as_str()))],
            || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let (state, _db_dir) =
                        build_state_with_models(PipelineState::Idle, manager).await;
                    // Point the active config at the managed file.
                    let patch: seneschal_common::settings::SettingsPatch =
                        serde_json::from_value(serde_json::json!({
                            "stt_provider": "whisper",
                            "whisper_model": root.join("test-model.bin").display().to_string(),
                        }))
                        .unwrap();
                    state.settings.apply(&patch).await.unwrap();
                    let response = test_router(state)
                        .oneshot(
                            axum::http::Request::builder()
                                .method("DELETE")
                                .uri("/control/models/test-model")
                                .body(axum::body::Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(response.status(), StatusCode::CONFLICT);
                    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(json["error"]["code"], "model_in_use");
                });
            },
        );
    }

    /// The NeMo card endpoint answers (docker may be unavailable in tests).
    #[tokio::test]
    async fn nemo_services_endpoint_returns_card_shape() {
        let dir = tempfile::TempDir::new().unwrap();
        let manager = ModelManager::with_catalog(dir.path().join("root"), dir.path(), Vec::new());
        let (state, _db_dir) = build_state_with_models(PipelineState::Idle, manager).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/control/nemo/services")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let services = json.as_array().unwrap();
        assert_eq!(services.len(), 2);
        for service in services {
            assert!(service["id"].is_string());
            assert!(service["container_state"].is_string());
            assert!(service["weights_state"].is_string());
        }
    }

    /// `/control/state` must expose the stable wire token plus the utterance id
    /// of the active speech state.
    #[tokio::test]
    async fn get_config_exposes_fields_origins_and_providers() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/control/config")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let fields = json["fields"].as_array().unwrap();
        let wake_word = fields
            .iter()
            .find(|field| field["key"] == "wake_word")
            .unwrap();
        assert_eq!(wake_word["tier"], "hot");
        assert!(wake_word["editable"].is_boolean());
        assert!(json["providers"]["stt"].is_array());
        assert!(json["providers"]["tts"].is_array());
        assert!(!json.to_string().contains("api_key"));
    }

    /// The onboarding defaults endpoint reports a platform-aware backend pair.
    #[tokio::test]
    async fn onboarding_defaults_endpoint_returns_recommendation() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/control/onboarding/defaults")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["platform"], std::env::consts::OS);
        assert_eq!(json["gpu_available"], false);
        assert!(json["recommended_stt"].is_string());
        assert!(json["recommended_tts"].is_string());
        let presets = json["presets"].as_array().unwrap();
        assert!(!presets.is_empty());
        assert!(presets.iter().any(|preset| preset["id"] == "byo-endpoint"));
        for preset in presets {
            assert!(json["recommended_stt"].is_string());
            assert!(preset["recommended_stt"].is_string());
            assert!(preset["recommended_tts"].is_string());
        }
    }

    /// The BYO endpoint probe is exposed through Control and reports a failed
    /// probe with HTTP 422 plus guided checks.
    #[tokio::test]
    async fn onboarding_test_llm_reports_unreachable_endpoint() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/onboarding/test-llm")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "url": "http://127.0.0.1:1",
                            "model": "missing",
                            "api_key": ""
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["ok"], false);
        assert!(json["checks"][0]["hint"].is_string());
    }

    /// Invalid settings are rejected before applying, with a field name and a
    /// human-readable message.
    #[tokio::test]
    async fn apply_invalid_settings_returns_field_errors() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/config/apply")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "output_volume": 2.0 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["ok"], false);
        assert_eq!(json["errors"][0]["field"], "output_volume");
    }

    #[tokio::test]
    async fn audio_devices_endpoint_returns_inventory_shape() {
        let (state, _db_dir) = build_state_with_audio(PipelineState::Idle, true).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/control/audio/devices")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["inputs"].is_array());
        assert!(json["outputs"].is_array());
        for direction in ["inputs", "outputs"] {
            for device in json[direction].as_array().unwrap() {
                assert!(device["name"].is_string());
                assert!(device["selector"].is_string());
                assert!(device["is_default"].is_boolean());
            }
        }
    }

    #[tokio::test]
    async fn audio_status_exposes_capture_output_permission_and_providers() {
        let (state, _db_dir) = build_state_with_audio(PipelineState::Idle, true).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/control/audio/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["capture_active"], false);
        assert_eq!(json["output_available"], false);
        assert!(json["microphone_permission"].is_string());
        assert!(json["stt_provider"].is_string());
        assert!(json["tts_provider"].is_string());
        assert!(json["test_in_progress"].is_null());
    }

    #[tokio::test]
    async fn mic_test_requires_active_capture_and_valid_duration() {
        let (state, _db_dir) = build_state_with_audio(PipelineState::Idle, true).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/audio/mic-test")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"duration_secs":5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"]["code"], "capture_unavailable");

        let (state, _db_dir) = build_state_with_audio(PipelineState::Idle, true).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/audio/mic-test")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"duration_secs":0}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn audio_playback_tests_reject_busy_pipeline_or_null_output() {
        let (state, _db_dir) =
            build_state_with_audio(PipelineState::Speaking { utterance_id: 1 }, true).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/audio/speaker-test")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let (state, _db_dir) = build_state_with_audio(PipelineState::Idle, true).await;
        let response = test_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/control/audio/preview-tts")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"]["code"], "output_unavailable");
    }

    #[tokio::test]
    async fn get_state_reports_active_state_and_utterance_id() {
        let (state, _db_dir) = build_state(PipelineState::Thinking { utterance_id: 42 }).await;
        let (status, json) = get_state_json(state).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["state"], "thinking");
        assert_eq!(json["utterance_id"], 42);
        assert_eq!(json["tts_muted"], false);
        assert_eq!(json["conversation_mode"], "active");
        assert!(json.get("pause_reason").is_none());
    }

    /// `/control/state` reports the conversation mode as an independent axis for
    /// every stable token, alongside the unchanged pipeline fields.
    #[tokio::test]
    async fn get_state_reports_every_conversation_mode() {
        use seneschal_common::tools::ConversationMode;
        let (state, _db_dir) = build_state(PipelineState::Listening { utterance_id: 3 }).await;
        for (mode, wire) in [
            (ConversationMode::Active, "active"),
            (ConversationMode::Ambient, "ambient"),
            (ConversationMode::AmbientLocked, "ambient_locked"),
        ] {
            state.conv_mode.set(mode);
            let (status, json) = get_state_json(Arc::clone(&state)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(json["conversation_mode"], wire);
            assert_eq!(json["state"], "listening");
            assert_eq!(json["utterance_id"], 3);
        }
    }

    /// A paused pipeline reports `paused` + the reason and no utterance id.
    #[tokio::test]
    async fn get_state_reports_paused_reason() {
        let (state, _db_dir) = build_state(PipelineState::Paused {
            reason: PauseReason::Consolidation,
        })
        .await;
        let (status, json) = get_state_json(state).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["state"], "paused");
        assert_eq!(json["utterance_id"], serde_json::Value::Null);
        assert_eq!(json["pause_reason"], "consolidation");
    }

    /// The generic SSE stream forwards the new diagnostics-only STT events
    /// without any model/service dependency.
    #[tokio::test]
    async fn sse_stream_forwards_stt_diagnostics() {
        let broadcast = ControlBroadcast::new(16);
        let mut stream = std::pin::pin!(control_event_sse_stream(broadcast.subscribe()));

        broadcast.send(ControlEvent::SttPartial {
            segment_seq: 4,
            revision: 2,
            text: "Hola, señor.".into(),
            legacy_delta: false,
        });
        broadcast.send(ControlEvent::SttShadowReport {
            report: seneschal_common::PartialShadowReport {
                segment_seq: 4,
                last_revision: 2,
                partial_count: 2,
                ..Default::default()
            },
        });

        let mut types = Vec::new();
        for _ in 0..2 {
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
                .await
                .expect("SSE event")
                .expect("stream open")
                .expect("infallible");
            let sse = axum::response::Sse::new(futures_util::stream::once(async move {
                Ok::<_, std::convert::Infallible>(event)
            }));
            let bytes = axum::body::to_bytes(
                axum::response::IntoResponse::into_response(sse).into_body(),
                usize::MAX,
            )
            .await
            .unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            let data = text
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .expect("SSE data line");
            let json: serde_json::Value = serde_json::from_str(data).unwrap();
            types.push(json["type"].as_str().unwrap().to_string());
            if json["type"] == "stt_shadow_report" {
                assert_eq!(json["report"]["segment_seq"], 4);
            }
        }
        assert_eq!(types, vec!["stt_partial", "stt_shadow_report"]);
    }

    /// Regression: former `MAX_SSE_BUFFER_SIZE = 1 MiB` closed the stream mid-session.
    #[tokio::test]
    async fn sse_stream_survives_over_1_mib() {
        let broadcast = ControlBroadcast::new(4096);
        let mut stream = std::pin::pin!(control_event_sse_stream(broadcast.subscribe()));

        // ~2 KiB token × 600 events > 1 MiB of payload alone (plus JSON framing).
        let payload = "x".repeat(2048);
        const N: usize = 600;
        assert!(N * payload.len() > 1024 * 1024);

        for i in 0..N {
            broadcast.send(ControlEvent::LlmToken {
                utterance_id: i as u64,
                token: payload.clone(),
            });
        }

        let mut received = 0usize;
        while received < N {
            let _item = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
                .await
                .expect("SSE stream stalled")
                .expect("SSE stream closed early before delivering all events")
                .expect("infallible");
            received += 1;
        }

        assert_eq!(received, N);
    }

    // ── Security (issue #52) ─────────────────────────────────────────────────

    fn raw_router(state: Arc<ControlState>) -> Router {
        router_with_security(state, Arc::new(ControlSecurity::new(TEST_TOKEN)))
    }

    async fn request(
        app: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: axum::body::Body,
    ) -> Response {
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        app.clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn unauthenticated_sensitive_routes_return_401() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let app = raw_router(state);
        let auth = ("authorization", "Bearer some-token-without-valid-value");
        let _ = auth;
        for (method, uri) in [
            ("GET", "/control/health"),
            ("GET", "/control/state"),
            ("GET", "/control/events"),
            ("GET", "/control/history"),
            ("GET", "/control/sessions"),
            ("GET", "/control/permissions"),
            ("GET", "/control/memory"),
            ("GET", "/control/actions"),
            ("POST", "/control/actions/act_1/revert"),
            ("GET", "/control/approvals"),
            ("POST", "/control/approvals/act_1/approve"),
            ("POST", "/control/approvals/act_1/deny"),
            ("GET", "/control/tasks"),
            ("POST", "/control/input"),
            ("POST", "/control/permission"),
            ("POST", "/control/management/task-1/approve"),
            ("POST", "/control/management/task-1/apply"),
            ("GET", "/control/config"),
            ("POST", "/control/config/validate"),
            ("POST", "/control/config/apply"),
            ("GET", "/control/models"),
            ("GET", "/control/nemo/services"),
            ("POST", "/control/nemo/services/stt/start"),
        ] {
            let response = request(&app, method, uri, &[], axum::body::Body::empty()).await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri} must require authentication"
            );
        }
    }

    #[tokio::test]
    async fn query_string_tokens_are_rejected_even_with_a_header() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let app = raw_router(state);
        let token_header = format!("Bearer {TEST_TOKEN}");
        for uri in [
            format!("/control/history?token={TEST_TOKEN}"),
            format!("/control/config?access_token={TEST_TOKEN}"),
        ] {
            let response = request(
                &app,
                "GET",
                &uri,
                &[("authorization", &token_header)],
                axum::body::Body::empty(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
            assert!(
                !String::from_utf8_lossy(
                    &axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .unwrap()
                )
                .contains(TEST_TOKEN)
            );
        }
    }

    #[tokio::test]
    async fn foreign_host_and_origin_are_rejected_even_with_valid_token() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let app = raw_router(state);
        let auth = format!("Bearer {TEST_TOKEN}");
        let response = request(
            &app,
            "GET",
            "/control/state",
            &[
                ("authorization", auth.as_str()),
                ("host", "evil.example:9001"),
            ],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = request(
            &app,
            "GET",
            "/control/state",
            &[
                ("authorization", auth.as_str()),
                ("origin", "https://evil.example"),
            ],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = request(
            &app,
            "GET",
            "/control/state",
            &[
                ("authorization", auth.as_str()),
                ("sec-fetch-site", "cross-site"),
            ],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = request(
            &app,
            "GET",
            "/control/state",
            &[
                ("authorization", auth.as_str()),
                ("host", "127.0.0.1:9001"),
                ("origin", "http://127.0.0.1:9001"),
            ],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn failed_auth_attempts_are_rate_limited() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let app = raw_router(state);
        for _ in 0..super::super::security::MAX_AUTH_FAILURES {
            let response = request(
                &app,
                "GET",
                "/control/state",
                &[("authorization", "Bearer definitely-wrong")],
                axum::body::Body::empty(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let blocked = request(
            &app,
            "GET",
            "/control/state",
            &[("authorization", "Bearer definitely-wrong")],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(blocked.headers().get(header::RETRY_AFTER).is_some());

        let valid = request(
            &app,
            "GET",
            "/control/state",
            &[("authorization", &format!("Bearer {TEST_TOKEN}"))],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(valid.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn pairing_exchanges_one_time_code_for_session_token() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let security = Arc::new(ControlSecurity::new(TEST_TOKEN).with_pairing_code("ABCD1234"));
        let app = router_with_security(state, Arc::clone(&security));
        let auth = format!("Bearer {TEST_TOKEN}");

        let pairings = request(
            &app,
            "GET",
            "/control/pairing",
            &[("authorization", auth.as_str())],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(pairings.status(), StatusCode::OK);
        let body = axum::body::to_bytes(pairings.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "ABCD1234");
        assert!(
            json["qr_uri"]
                .as_str()
                .unwrap()
                .contains("seneschal://pair")
        );
        assert!(!json["qr_uri"].as_str().unwrap().contains(TEST_TOKEN));

        let exchange = request(
            &app,
            "POST",
            "/control/pair",
            &[("content-type", "application/json")],
            axum::body::Body::from(r#"{"code":"ABCD1234"}"#),
        )
        .await;
        assert_eq!(exchange.status(), StatusCode::OK);
        let body = axum::body::to_bytes(exchange.into_body(), 4096)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let session = json["token"].as_str().unwrap().to_string();
        assert_ne!(session, TEST_TOKEN);

        let history = request(
            &app,
            "GET",
            "/control/history",
            &[("authorization", &format!("Bearer {session}"))],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(history.status(), StatusCode::OK);

        let reuse = request(
            &app,
            "POST",
            "/control/pair",
            &[("content-type", "application/json")],
            axum::body::Body::from(r#"{"code":"ABCD1234"}"#),
        )
        .await;
        assert_eq!(reuse.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn memory_review_approval_and_revert_routes_work() {
        use seneschal_common::action_policy::{ActionClass, ActionRequest, scope_provenance};
        use seneschal_common::db::{DelegationContext, DelegationKind, NewDelegation};
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let app = test_router(Arc::clone(&state));
        let auth = format!("Bearer {TEST_TOKEN}");
        let context = state.context_files.clone().unwrap();
        let policy = state.action_policy.clone().unwrap();

        // Durable ledger row (issue #8) used for the task review surface.
        let delegation_context = DelegationContext::new(state.db.clone(), "session", "/tmp");
        let delegation_id = "delegation-review-1";
        let mut new = NewDelegation::voice(
            delegation_id,
            "deep_worker",
            DelegationKind::DeepWorker,
            &delegation_context,
            "Revisar el calendario y actualizar el perfil",
        );
        new.delivery_required = false;
        state.db.start_delegation(&new).await.unwrap();

        // Apply one reversible memory mutation after approval.
        let undo = context
            .upsert_profile_fact_with_origin("city", "Madrid", 0.9, "user")
            .await
            .unwrap();
        let policy_for_task = Arc::clone(&policy);
        let task = tokio::spawn(async move {
            scope_provenance(Some(delegation_id.to_string()), None, async move {
                policy_for_task
                    .authorize(ActionRequest::new(
                        "personal_context",
                        "profile",
                        ActionClass::ReversibleWrite,
                        "personal_context profile city = Madrid",
                    ))
                    .await
            })
            .await
        });
        let pending = loop {
            if let Some(row) = policy.pending_approvals().await.unwrap().into_iter().next() {
                break row;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(pending.delegation_id.as_deref(), Some(delegation_id));

        // Pending approval is visible through the review routes.
        let response = request(
            &app,
            "GET",
            "/control/approvals",
            &[("authorization", auth.as_str())],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["actions"].as_array().unwrap().len(), 1);
        assert_eq!(json["permissions"].as_array().unwrap().len(), 1);

        let approve = request(
            &app,
            "POST",
            &format!("/control/approvals/{}/approve", pending.id),
            &[("authorization", auth.as_str())],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(approve.status(), StatusCode::NO_CONTENT);
        let authorization = task.await.unwrap();
        let audit_id = authorization.audit_id().unwrap().to_string();
        policy
            .record_result(
                &audit_id,
                true,
                "Perfil actualizado",
                Some(&serde_json::to_value(&undo).unwrap()),
            )
            .await;

        // Task review joins pending approvals with the durable delegation ledger.
        let pending_again = {
            let policy = Arc::clone(&policy);
            let policy_for_task = Arc::clone(&policy);
            let task = tokio::spawn(async move {
                scope_provenance(Some(delegation_id.to_string()), None, async move {
                    policy_for_task
                        .authorize(ActionRequest::new(
                            "personal_context",
                            "rule",
                            ActionClass::ReversibleWrite,
                            "personal_context rule units",
                        ))
                        .await
                })
                .await
            });
            loop {
                if !policy.pending_approvals().await.unwrap().is_empty() {
                    break Some(task);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let response = request(
            &app,
            "GET",
            "/control/tasks",
            &[("authorization", auth.as_str())],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let tasks = json["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["delegation_id"], delegation_id);
        assert_eq!(tasks[0]["status"], "running");
        assert_eq!(tasks[0]["pending_approvals"].as_array().unwrap().len(), 1);
        assert_eq!(json["pending_approvals"].as_array().unwrap().len(), 1);
        assert_eq!(
            json["pending_approvals"][0]["task_objective"],
            "Revisar el calendario y actualizar el perfil"
        );
        if let Some(task) = pending_again {
            // Deny the pending action so the spawned task completes cleanly.
            let deny_id = json["pending_approvals"][0]["id"].as_str().unwrap();
            let deny = request(
                &app,
                "POST",
                &format!("/control/approvals/{deny_id}/deny"),
                &[("authorization", auth.as_str())],
                axum::body::Body::empty(),
            )
            .await;
            assert_eq!(deny.status(), StatusCode::NO_CONTENT);
            let _ = task.await;
        }

        // Memory review shows provenance/confidence and actions.
        let response = request(
            &app,
            "GET",
            "/control/memory",
            &[("authorization", auth.as_str())],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["profile"][0]["key"], "city");
        assert_eq!(json["profile"][0]["origin"], "user");
        assert_eq!(json["profile"][0]["confidence"], 0.9);
        assert!(
            json["actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|action| { action["id"] == audit_id && action["undo_available"] == true })
        );

        // Revert the applied memory mutation through the authenticated route.
        let revert = request(
            &app,
            "POST",
            &format!("/control/actions/{audit_id}/revert"),
            &[("authorization", auth.as_str())],
            axum::body::Body::empty(),
        )
        .await;
        assert_eq!(revert.status(), StatusCode::OK);
        let body = axum::body::to_bytes(revert.into_body(), 65536)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "reverted");
        assert!(context.load_profile_records().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn control_rejects_oversized_json_payloads() {
        let (state, _db_dir) = build_state(PipelineState::Idle).await;
        let app = raw_router(state);
        let auth = format!("Bearer {TEST_TOKEN}");
        let huge = vec![b' '; 1024 * 1024 + 64];
        let response = request(
            &app,
            "POST",
            "/control/config/apply",
            &[
                ("authorization", auth.as_str()),
                ("content-type", "application/json"),
            ],
            axum::body::Body::from(huge),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
