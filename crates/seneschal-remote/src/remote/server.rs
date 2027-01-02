use axum::Router;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade as WsUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::SinkExt;
use futures_util::stream::StreamExt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, mpsc};
use tracing::{error, info, trace, warn};

use seneschal_control::control::broadcast::ControlEvent;
use seneschal_control::control::security::{
    AuthFailure, ControlSecurity, HostOriginPolicy, RateLimits, auth_failure_response, env_first,
    parse_csv_env, query_has_credentials,
};

use seneschal_core::audio::audio_capture::AudioChunk;

use super::protocol::{ClientMessage, ServerMessage, TtsAudioPacket};

/// Shared state for the WebSocket server.
pub struct RemoteState {
    /// Pipeline audio input channel (same one AudioCapture writes to).
    pub audio_tx: async_channel::Sender<AudioChunk>,
    /// Samples per audio chunk (matches pipeline expectation).
    pub samples_per_chunk: usize,
    /// Barge-in: broadcast cancel signal (payload = utterance_id).
    pub barge_in_tx: broadcast::Sender<u64>,
    /// Barge-in: atomic flag for play_blocking.
    pub play_cancel: Arc<AtomicBool>,
    /// TTS audio routing: when Some, TTS sends audio here instead of CPAL.
    pub tts_audio_tx: Arc<Mutex<Option<mpsc::Sender<TtsAudioPacket>>>>,
    /// True when an authenticated remote client is connected.
    pub connected: AtomicBool,
    /// Control event broadcast (transcript, LLM tokens, etc).
    pub control_broadcast_tx: broadcast::Sender<ControlEvent>,
}

/// Security and protocol limits for the remote WebSocket server (issue #52).
#[derive(Clone)]
pub struct RemoteSecurity {
    bind_host: IpAddr,
    access_token: Option<String>,
    policy: HostOriginPolicy,
    limiter: Arc<RateLimits>,
    max_frame_bytes: usize,
    max_message_bytes: usize,
    preauth_timeout: Duration,
}

impl std::fmt::Debug for RemoteSecurity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSecurity")
            .field("authentication_enabled", &self.access_token.is_some())
            .field("bind_host", &self.bind_host)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .field("max_message_bytes", &self.max_message_bytes)
            .field("preauth_timeout", &self.preauth_timeout)
            .finish()
    }
}

impl RemoteSecurity {
    pub fn new(access_token: impl Into<String>) -> Self {
        let token = access_token.into();
        let access_token = if token.is_empty() { None } else { Some(token) };
        Self {
            bind_host: IpAddr::from(Ipv4Addr::LOCALHOST),
            access_token,
            policy: HostOriginPolicy::new(IpAddr::from(Ipv4Addr::LOCALHOST)),
            limiter: Arc::new(RateLimits::new()),
            max_frame_bytes: 64 * 1024,
            max_message_bytes: 64 * 1024,
            preauth_timeout: Duration::from_secs(5),
        }
    }

    /// Build from `WS_ACCESS_TOKEN` (or aliases) and related env vars.
    pub fn from_env() -> Self {
        let token = env_first(&[
            "WS_ACCESS_TOKEN",
            "WS_API_TOKEN",
            "WS_AUTH_TOKEN",
            "WS_API_KEY",
            "REMOTE_ACCESS_TOKEN",
            "REMOTE_WS_TOKEN",
            "REMOTE_TOKEN",
            "WS_TOKEN",
        ])
        .unwrap_or_default();
        let bind_host = std::env::var("WS_HOST")
            .ok()
            .and_then(|value| value.parse::<IpAddr>().ok())
            .unwrap_or(IpAddr::from(Ipv4Addr::LOCALHOST));
        let allowed_hosts = std::env::var("WS_ALLOWED_HOSTS")
            .map(|value| parse_csv_env(&value))
            .unwrap_or_default();
        let allowed_origins = std::env::var("WS_ALLOWED_ORIGINS")
            .map(|value| parse_csv_env(&value))
            .unwrap_or_default();
        let max_frame_bytes = std::env::var("WS_MAX_FRAME_BYTES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(64 * 1024);
        let max_message_bytes = std::env::var("WS_MAX_MESSAGE_BYTES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(64 * 1024);
        let preauth_timeout_secs = std::env::var("WS_PREAUTH_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(5u64);
        Self::new(token)
            .with_bind_host(bind_host)
            .with_allowed_hosts(allowed_hosts)
            .with_allowed_origins(allowed_origins)
            .with_max_message_bytes(max_message_bytes)
            .with_max_frame_bytes(max_frame_bytes)
            .with_preauth_timeout(Duration::from_secs(preauth_timeout_secs))
    }

    pub fn with_bind_host(mut self, bind_host: IpAddr) -> Self {
        self.bind_host = bind_host;
        self.policy = HostOriginPolicy::new(bind_host);
        self
    }

    pub fn with_allowed_hosts(mut self, hosts: impl IntoIterator<Item = String>) -> Self {
        let all_hosts = self
            .policy
            .host_allowlist()
            .iter()
            .cloned()
            .chain(hosts)
            .collect::<Vec<_>>();
        let origins = self.policy.origin_allowlist().to_vec();
        self.policy = HostOriginPolicy::new(self.bind_host)
            .allowed_hosts(all_hosts)
            .allowed_origins(origins);
        self
    }

    pub fn with_allowed_origins(mut self, origins: impl IntoIterator<Item = String>) -> Self {
        let hosts = self.policy.host_allowlist().to_vec();
        let all_origins = self
            .policy
            .origin_allowlist()
            .iter()
            .cloned()
            .chain(origins)
            .collect::<Vec<_>>();
        self.policy = HostOriginPolicy::new(self.bind_host)
            .allowed_hosts(hosts)
            .allowed_origins(all_origins);
        self
    }

    pub fn with_max_frame_bytes(mut self, bytes: usize) -> Self {
        self.max_frame_bytes = bytes.max(1);
        self
    }

    pub fn with_max_message_bytes(mut self, bytes: usize) -> Self {
        self.max_message_bytes = bytes.max(1);
        self
    }

    pub fn with_preauth_timeout(mut self, timeout: Duration) -> Self {
        self.preauth_timeout = timeout;
        self
    }

    pub fn with_rate_limits(mut self, max_failures: usize, max_requests: usize) -> Self {
        self.limiter = Arc::new(RateLimits::with_limits(max_failures, max_requests));
        self
    }

    pub fn bind_host(&self) -> IpAddr {
        self.bind_host
    }

    pub fn policy(&self) -> &HostOriginPolicy {
        &self.policy
    }

    pub fn authentication_enabled(&self) -> bool {
        self.access_token.is_some()
    }

    fn verify_token(&self, provided: &str) -> bool {
        let Some(expected) = &self.access_token else {
            return false;
        };
        use subtle::ConstantTimeEq;
        let a = provided.as_bytes();
        let b = expected.as_bytes();
        a.len() == b.len() && bool::from(a.ct_eq(b))
    }

    fn authenticate_token(&self, token: &str) -> Result<(), AuthFailure> {
        if self.limiter.auth_blocked() {
            return Err(AuthFailure::RateLimited);
        }
        if self.verify_token(token) {
            self.limiter.reset_failures();
            Ok(())
        } else {
            self.limiter.record_failure();
            Err(AuthFailure::Invalid)
        }
    }
}

struct WsState {
    remote: Arc<RemoteState>,
    security: RemoteSecurity,
}

/// Build the WebSocket router using environment-configured security.
pub fn router(state: Arc<RemoteState>) -> Router {
    router_with_security(state, RemoteSecurity::from_env())
}

/// Build the WebSocket router with explicit security state.
pub fn router_with_security(state: Arc<RemoteState>, security: RemoteSecurity) -> Router {
    Router::new()
        .route("/ws", get(ws_upgrade))
        .with_state(Arc::new(WsState {
            remote: state,
            security,
        }))
}

/// Start the WebSocket server using environment configuration.
pub async fn start_server(port: u16, state: Arc<RemoteState>) -> anyhow::Result<()> {
    start_server_with_security(port, state, RemoteSecurity::from_env()).await
}

/// Start the WebSocket server bound to the configured address (default
/// loopback) with mandatory token authentication.
pub async fn start_server_with_security(
    port: u16,
    state: Arc<RemoteState>,
    security: RemoteSecurity,
) -> anyhow::Result<()> {
    let app = router_with_security(state, security.clone());

    let addr = SocketAddr::new(security.bind_host(), port);
    info!(
        target: "remote",
        "WebSocket server listening on {addr} (authentication required)"
    );

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

async fn ws_upgrade(
    ws: WsUpgrade,
    State(ws_state): State<Arc<WsState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let security = &ws_state.security;
    if let Err(message) = security.policy().check_request_headers(None, &headers) {
        return (StatusCode::FORBIDDEN, message).into_response();
    }
    if query_has_credentials(&uri) {
        return (
            StatusCode::BAD_REQUEST,
            "credentials must not be sent in query strings",
        )
            .into_response();
    }
    if let Err(retry_after) = security.limiter.check_request() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_after.to_string())],
            "rate limit exceeded; try again later",
        )
            .into_response();
    }

    // If an Authorization/token header is present it must be valid before the
    // upgrade. Without one, the client must authenticate as its first message
    // within `preauth_timeout`.
    let preauthenticated = if let Some(token) = ControlSecurity::token_from_headers(&headers) {
        if security.limiter.auth_blocked() {
            return auth_http_response(AuthFailure::RateLimited);
        }
        if !security.verify_token(&token) {
            security.limiter.record_failure();
            return auth_http_response(AuthFailure::Invalid);
        }
        security.limiter.reset_failures();
        true
    } else {
        if security.limiter.auth_blocked() {
            return auth_http_response(AuthFailure::RateLimited);
        }
        false
    };

    // Explicit single-client policy: a second authenticated client gets 409.
    if ws_state.remote.connected.load(Ordering::SeqCst) {
        return (
            StatusCode::CONFLICT,
            "Another remote client is already connected",
        )
            .into_response();
    }

    let state = Arc::clone(&ws_state);
    ws.max_frame_size(security.max_frame_bytes)
        .max_message_size(security.max_message_bytes)
        .on_upgrade(move |socket| handle_connection(socket, state, preauthenticated))
        .into_response()
}

fn auth_http_response(failure: AuthFailure) -> Response {
    let (status, message) = auth_failure_response(failure);
    let mut response = (status, message).into_response();
    if status == StatusCode::TOO_MANY_REQUESTS {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static("60"));
    }
    response
}

async fn handle_connection(socket: WebSocket, state: Arc<WsState>, preauthenticated: bool) {
    let mut socket = socket;
    let security = &state.security;
    let remote = &state.remote;

    let mut authenticated = preauthenticated;
    let mut send_auth_ok = false;

    // Pre-authentication phase: accept only a single `auth` text message
    // within the configured timeout. Binary audio is rejected immediately and
    // no audio/TTS routing is installed until authentication succeeds.
    if !authenticated {
        let deadline = tokio::time::Instant::now() + security.preauth_timeout;
        loop {
            let msg = match tokio::time::timeout_at(deadline, socket.recv()).await {
                Err(_) => {
                    let _ = send_ws_error(&mut socket, "authentication timeout").await;
                    let _ = socket.close().await;
                    warn!(target: "remote", "Closing unauthenticated client after pre-auth timeout");
                    return;
                }
                Ok(None) => return,
                Ok(Some(Err(e))) => {
                    warn!(target: "remote", "WS pre-auth read error: {e}");
                    return;
                }
                Ok(Some(Ok(msg))) => msg,
            };
            match msg {
                Message::Text(text) => {
                    let parsed = serde_json::from_str::<ClientMessage>(&text);
                    match parsed {
                        Ok(ClientMessage::Auth { token }) => {
                            match security.authenticate_token(&token) {
                                Ok(()) => {
                                    authenticated = true;
                                    send_auth_ok = true;
                                    break;
                                }
                                Err(failure) => {
                                    let message = match failure {
                                        AuthFailure::RateLimited => {
                                            "too many failed authentication attempts"
                                        }
                                        _ => "invalid access token",
                                    };
                                    let _ = send_ws_error(&mut socket, message).await;
                                    let _ = socket.close().await;
                                    return;
                                }
                            }
                        }
                        _ => {
                            let _ = send_ws_error(&mut socket, "authentication required").await;
                            let _ = socket.close().await;
                            return;
                        }
                    }
                }
                Message::Binary(_) => {
                    let _ = send_ws_error(&mut socket, "authentication required").await;
                    let _ = socket.close().await;
                    return;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                Message::Close(_) => return,
            }
        }
    }

    if !authenticated {
        return;
    }

    // Claim the single-client slot only after authentication; simultaneous
    // authenticated connections are rejected with an error + close.
    if remote
        .connected
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let _ = send_ws_error(&mut socket, "Another client connected simultaneously").await;
        let _ = socket.close().await;
        return;
    }

    if send_auth_ok {
        let ok = serde_json::to_string(&ServerMessage::AuthOk).unwrap();
        if socket.send(Message::Text(ok.into())).await.is_err() {
            remote.connected.store(false, Ordering::SeqCst);
            return;
        }
    }

    info!(target: "remote", "Remote client authenticated and connected");

    let (ws_write, ws_read) = socket.split();

    // Channel for TTS audio → WS sink.
    let (tts_tx, tts_rx) = mpsc::channel::<TtsAudioPacket>(32);

    // Install TTS routing only for authenticated clients.
    {
        let mut guard = remote.tts_audio_tx.lock().await;
        *guard = Some(tts_tx);
        info!(target: "remote", "Remote TTS sink installed — host speakers muted for this client");
    }

    // We need to split ws_read into two paths:
    // 1. Binary frames → ws_audio_source (audio pipeline)
    // 2. Text frames → control message handler
    //
    // Since axum gives us a single stream, we use a fan-out channel.
    let (binary_tx, binary_rx) = async_channel::bounded::<Vec<u8>>(200);

    let audio_tx = remote.audio_tx.clone();
    let samples_per_chunk = remote.samples_per_chunk;
    let max_message_bytes = security.max_message_bytes;

    let remote_sample_rate = Arc::new(AtomicU32::new(16_000));
    let audio_sample_rate = Arc::clone(&remote_sample_rate);

    // Task: read WS messages, fan out binary vs text.
    let barge_in_tx = remote.barge_in_tx.clone();
    let ws_write = Arc::new(tokio::sync::Mutex::new(ws_write));
    let ws_write_ctrl = Arc::clone(&ws_write);

    let reader_handle = tokio::spawn(async move {
        let mut ws_read = ws_read;
        while let Some(msg) = ws_read.next().await {
            let msg = match msg {
                Ok(m) => m,
                Err(e) => {
                    warn!(target: "remote", "WS read error: {e}");
                    break;
                }
            };

            match msg {
                Message::Binary(data) => {
                    if data.len() > max_message_bytes {
                        warn!(target: "remote", "Rejected oversized binary frame ({} bytes)", data.len());
                        let mut tx = ws_write_ctrl.lock().await;
                        let _ =
                            send_message_error(&mut tx, "message exceeds configured limit").await;
                        break;
                    }
                    trace!(target: "remote", "WS recv binary: {} bytes {}", data.len(), format_buffer(&data));
                    if binary_tx.try_send(data.to_vec()).is_err() {
                        warn!(target: "remote", "Binary channel full, dropping frame");
                    }
                }
                Message::Text(text) => {
                    if text.len() > max_message_bytes {
                        warn!(target: "remote", "Rejected oversized text frame ({} bytes)", text.len());
                        let mut tx = ws_write_ctrl.lock().await;
                        let _ =
                            send_message_error(&mut tx, "message exceeds configured limit").await;
                        break;
                    }
                    match serde_json::from_str::<ClientMessage>(&text) {
                        Ok(ClientMessage::SessionStart { sample_rate }) => {
                            remote_sample_rate.store(sample_rate, Ordering::Relaxed);
                            info!(target: "remote", "Session started (sample_rate={sample_rate} Hz)");
                            let ready =
                                serde_json::to_string(&ServerMessage::SessionReady).unwrap();
                            let mut tx = ws_write_ctrl.lock().await;
                            let _ = tx.send(Message::Text(ready.into())).await;
                        }
                        Ok(ClientMessage::BargeIn) => {
                            info!(target: "remote", "Barge-in from remote client");
                            let _ = barge_in_tx.send(0);
                        }
                        Ok(ClientMessage::Auth { .. }) => {
                            warn!(target: "remote", "Ignoring duplicate auth message after authentication");
                        }
                        Err(_) => {
                            warn!(target: "remote", "Unknown or malformed control message");
                        }
                    }
                }
                Message::Close(_) => {
                    info!(target: "remote", "WS close frame received");
                    break;
                }
                _ => {}
            }
        }
        // Signal binary channel closed.
        binary_tx.close();
    });

    // Task: read binary audio data → AudioChunk → pipeline.
    let audio_handle = tokio::spawn(async move {
        let mut buffer: Vec<f32> = Vec::with_capacity(samples_per_chunk * 2);

        while let Ok(data) = binary_rx.recv().await {
            for pair in data.as_chunks::<2>().0 {
                let sample = i16::from_le_bytes([pair[0], pair[1]]);
                buffer.push(sample as f32 / i16::MAX as f32);
            }

            while buffer.len() >= samples_per_chunk {
                let chunk_samples: Vec<f32> = buffer.drain(..samples_per_chunk).collect();
                let _ = audio_tx.try_send(AudioChunk {
                    samples: chunk_samples,
                    sample_rate: audio_sample_rate.load(Ordering::Relaxed),
                    channels: 1,
                });
            }
        }
    });

    // Task: TTS audio → WS binary frames.
    let play_cancel_sink = Arc::clone(&remote.play_cancel);
    #[cfg(feature = "control")]
    let ws_write_events = Arc::clone(&ws_write);
    #[cfg(not(feature = "control"))]
    let _ws_write_events = Arc::clone(&ws_write);
    let ws_write_sink = ws_write;
    let sink_handle = tokio::spawn(async move {
        let mut tts_rx = tts_rx;

        while let Some(packet) = tts_rx.recv().await {
            if play_cancel_sink.load(Ordering::Relaxed) {
                warn!(target: "remote", "Dropping remote TTS packet (play_cancel set)");
                continue;
            }

            let mono = if packet.sample_rate != 16_000 {
                match resample_mono_simple(&packet.samples, packet.sample_rate, 16_000) {
                    Ok(r) => r,
                    Err(e) => {
                        error!(target: "remote", "Resample error: {e}");
                        continue;
                    }
                }
            } else {
                packet.samples
            };

            info!(
                target: "remote",
                "Sending TTS to remote client: {} samples ({} ms @ 16 kHz)",
                mono.len(),
                mono.len() / 16
            );

            let mut tx = ws_write_sink.lock().await;

            // audio.start
            let start_json = serde_json::to_string(&ServerMessage::AudioStart).unwrap();
            if tx.send(Message::Text(start_json.into())).await.is_err() {
                break;
            }

            // Send audio in 20ms frames (320 samples @ 16kHz = 640 bytes).
            let mut frames = 0usize;
            for chunk in mono.chunks(320) {
                if play_cancel_sink.load(Ordering::Relaxed) {
                    break;
                }
                let bytes = f32_to_i16le(chunk);
                trace!(target: "remote", "WS send binary: {} bytes {}", bytes.len(), format_buffer(&bytes));
                if tx
                    .send(Message::Binary(bytes.into_iter().collect()))
                    .await
                    .is_err()
                {
                    return;
                }
                frames += 1;
            }

            // audio.end
            let end_json = serde_json::to_string(&ServerMessage::AudioEnd).unwrap();
            if tx.send(Message::Text(end_json.into())).await.is_err() {
                break;
            }
            info!(target: "remote", "Remote TTS packet sent ({frames} binary frames)");
        }
    });

    // ── Task: forward control events (transcript, LLM tokens) to WS ──────
    #[cfg(feature = "control")]
    let events_handle = {
        let mut control_rx = remote.control_broadcast_tx.subscribe();
        tokio::spawn(async move {
            while let Ok(event) = control_rx.recv().await {
                let msg: Option<ServerMessage> = match event {
                    ControlEvent::Transcript { text, .. } => {
                        Some(ServerMessage::Transcript { text })
                    }
                    ControlEvent::LlmToken { token, .. } => {
                        Some(ServerMessage::ResponseText { text: token })
                    }
                    ControlEvent::LlmDone { .. } => Some(ServerMessage::ResponseEnd),
                    ControlEvent::Error { message } => Some(ServerMessage::Error { message }),
                    _ => None,
                };
                if let Some(server_msg) = msg {
                    let json = serde_json::to_string(&server_msg).unwrap();
                    let mut tx = ws_write_events.lock().await;
                    if tx.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
            }
        })
    };

    // Wait for reader to finish (client disconnected).
    let _ = reader_handle.await;

    // Clean up.
    audio_handle.abort();
    sink_handle.abort();
    #[cfg(feature = "control")]
    events_handle.abort();

    // Remove TTS routing — audio goes back to local speakers.
    {
        let mut guard = remote.tts_audio_tx.lock().await;
        *guard = None;
    }

    remote.connected.store(false, Ordering::SeqCst);
    info!(target: "remote", "Remote client disconnected, restored local audio");
}

async fn send_ws_error(socket: &mut WebSocket, message: &str) -> Result<(), axum::Error> {
    let json = serde_json::to_string(&ServerMessage::Error {
        message: message.to_string(),
    })
    .unwrap();
    socket.send(Message::Text(json.into())).await
}

async fn send_message_error(
    tx: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &str,
) -> Result<(), axum::Error> {
    let json = serde_json::to_string(&ServerMessage::Error {
        message: message.to_string(),
    })
    .unwrap();
    tx.send(Message::Text(json.into())).await
}

fn format_buffer(data: &[u8]) -> String {
    const PREVIEW: usize = 10;
    if data.len() <= PREVIEW * 2 {
        format!("[{}]", hex_preview(data))
    } else {
        let head = &data[..PREVIEW];
        let tail = &data[data.len() - PREVIEW..];
        format!("[{} ... {}]", hex_preview(head), hex_preview(tail))
    }
}

fn hex_preview(data: &[u8]) -> String {
    data.iter()
        .map(|b| format!("{:02x}", b))
        .collect::<Vec<_>>()
        .join("")
}

fn f32_to_i16le(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let i = (clamped * i16::MAX as f32) as i16;
        bytes.extend_from_slice(&i.to_le_bytes());
    }
    bytes
}

fn resample_mono_simple(samples: &[f32], from_rate: u32, to_rate: u32) -> anyhow::Result<Vec<f32>> {
    use rubato::{FftFixedIn, Resampler};

    let chunk_size = 1024usize;
    let mut resampler =
        FftFixedIn::<f32>::new(from_rate as usize, to_rate as usize, chunk_size, 2, 1)?;

    let mut output = Vec::new();
    let mut pos = 0;

    while pos + chunk_size <= samples.len() {
        let input = vec![samples[pos..pos + chunk_size].to_vec()];
        let result = resampler.process(&input, None)?;
        output.extend_from_slice(&result[0]);
        pos += chunk_size;
    }

    if pos < samples.len() {
        let mut tail = samples[pos..].to_vec();
        tail.resize(chunk_size, 0.0);
        let input = vec![tail];
        let result = resampler.process(&input, None)?;
        let remaining = samples.len() - pos;
        let expected = (remaining as f64 * to_rate as f64 / from_rate as f64).ceil() as usize;
        let take = expected.min(result[0].len());
        output.extend_from_slice(&result[0][..take]);
    }

    Ok(output)
}
