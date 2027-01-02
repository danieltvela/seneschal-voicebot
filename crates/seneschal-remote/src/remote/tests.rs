use super::protocol::{ClientMessage, ServerMessage, TtsAudioPacket};

#[test]
fn deserialize_session_start_uses_default_sample_rate() {
    let raw = r#"{"type":"session.start"}"#;
    let m: ClientMessage = serde_json::from_str(raw).unwrap();
    match m {
        ClientMessage::SessionStart { sample_rate } => assert_eq!(sample_rate, 16000),
        _ => panic!("Wrong variant"),
    }
}

#[test]
fn deserialize_session_start_respects_explicit_sample_rate() {
    let raw = r#"{"type":"session.start","sample_rate":48000}"#;
    let m: ClientMessage = serde_json::from_str(raw).unwrap();
    match m {
        ClientMessage::SessionStart { sample_rate } => assert_eq!(sample_rate, 48000),
        _ => panic!("Wrong variant"),
    }
}

#[test]
fn deserialize_barge_in() {
    let raw = r#"{"type":"barge_in"}"#;
    let m: ClientMessage = serde_json::from_str(raw).unwrap();
    assert!(matches!(m, ClientMessage::BargeIn));
}

#[test]
fn deserialize_unknown_type_errors() {
    let raw = r#"{"type":"nope"}"#;
    let result: Result<ClientMessage, _> = serde_json::from_str(raw);
    assert!(result.is_err());
}

#[test]
fn serialize_session_ready_uses_tag() {
    let s = serde_json::to_string(&ServerMessage::SessionReady).unwrap();
    assert_eq!(s, r#"{"type":"session.ready"}"#);
}

#[test]
fn serialize_transcript_includes_text() {
    let s = serde_json::to_string(&ServerMessage::Transcript {
        text: "hola".to_string(),
    })
    .unwrap();
    assert_eq!(s, r#"{"type":"transcript","text":"hola"}"#);
}

#[test]
fn round_trip_response_end_and_error() {
    let end = ServerMessage::ResponseEnd;
    let s = serde_json::to_string(&end).unwrap();
    assert_eq!(s, r#"{"type":"response.end"}"#);

    let err = ServerMessage::Error {
        message: "boom".to_string(),
    };
    let s = serde_json::to_string(&err).unwrap();
    assert_eq!(s, r#"{"type":"error","message":"boom"}"#);
}

#[test]
fn tts_audio_packet_holds_samples() {
    let p = TtsAudioPacket {
        samples: vec![0.0, 0.5, -0.5],
        sample_rate: 22050,
    };
    assert_eq!(p.samples.len(), 3);
    assert_eq!(p.sample_rate, 22050);
}

// ── WebSocket security and protocol tests (issue #52) ─────────────────────

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::server::{RemoteSecurity, RemoteState, router_with_security};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct TestServer {
    addr: std::net::SocketAddr,
    state: Arc<RemoteState>,
    _audio_rx: async_channel::Receiver<seneschal_core::audio::audio_capture::AudioChunk>,
    _barge_rx: broadcast::Receiver<u64>,
    _control_rx: broadcast::Receiver<seneschal_control::control::broadcast::ControlEvent>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(security: RemoteSecurity) -> Self {
        let (audio_tx, audio_rx) = async_channel::bounded(16);
        let (barge_in_tx, barge_rx) = broadcast::channel(16);
        let (control_tx, control_rx) = broadcast::channel(16);
        let (tts_tx, _tts_rx) = mpsc::channel(4);
        let state = Arc::new(RemoteState {
            audio_tx,
            samples_per_chunk: 320,
            barge_in_tx,
            play_cancel: Arc::new(AtomicBool::new(false)),
            tts_audio_tx: Arc::new(tokio::sync::Mutex::new(Some(tts_tx))),
            connected: AtomicBool::new(false),
            control_broadcast_tx: control_tx,
        });
        let app = router_with_security(Arc::clone(&state), security);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            addr,
            state,
            _audio_rx: audio_rx,
            _barge_rx: barge_rx,
            _control_rx: control_rx,
            handle,
        }
    }

    fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn base_security() -> RemoteSecurity {
    RemoteSecurity::new(TOKEN)
}

async fn next_text<S>(ws: &mut S) -> Option<String>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => return Some(text.to_string()),
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) | Ok(None) | Err(_) => return None,
        }
    }
}

fn auth_request(url: &str, token: &str) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

async fn connect_authenticated(
    server: &TestServer,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let (mut ws, _) = tokio_tungstenite::connect_async(auth_request(&server.ws_url(), TOKEN))
        .await
        .unwrap();
    ws.send(Message::Text(
        serde_json::to_string(&ClientMessage::SessionStart {
            sample_rate: 16_000,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let ready = next_text(&mut ws).await.expect("session.ready");
    assert!(ready.contains("session.ready"), "{ready}");
    ws
}

#[tokio::test]
async fn ws_rejects_query_string_tokens_and_missing_auth() {
    let server = TestServer::start(base_security()).await;

    // Query-string credentials are rejected during the HTTP upgrade.
    let err = tokio_tungstenite::connect_async(format!("{}?token={TOKEN}", server.ws_url()))
        .await
        .unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 400);
        }
        other => panic!("expected HTTP 400, got {other:?}"),
    }

    // Missing header: upgrade succeeds only for the pre-auth handshake, and
    // sending audio/session before auth is rejected without touching audio.
    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url())
        .await
        .unwrap();
    ws.send(Message::Binary(vec![0u8; 640].into()))
        .await
        .unwrap();
    let msg = next_text(&mut ws).await.expect("auth error");
    assert!(msg.contains("authentication required"), "{msg}");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .is_none_or(|item| matches!(item, Ok(Message::Close(_))) || item.is_err())
    );
    assert!(!server.state.connected.load(Ordering::SeqCst));
    assert!(server._audio_rx.is_empty());
}

#[tokio::test]
async fn ws_handshake_authenticates_and_allows_reconnect() {
    let server = TestServer::start(base_security()).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url())
        .await
        .unwrap();
    ws.send(Message::Text(
        serde_json::to_string(&ClientMessage::Auth {
            token: TOKEN.to_string(),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let auth_ok = next_text(&mut ws).await.expect("auth.ok");
    assert!(auth_ok.contains("auth.ok"), "{auth_ok}");
    let parsed: ServerMessage = serde_json::from_str(&auth_ok).unwrap();
    assert!(matches!(parsed, ServerMessage::AuthOk));

    ws.send(Message::Text(
        serde_json::to_string(&ClientMessage::SessionStart {
            sample_rate: 16_000,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let ready = next_text(&mut ws).await.expect("session.ready");
    assert!(ready.contains("session.ready"), "{ready}");
    assert!(server.state.connected.load(Ordering::SeqCst));

    ws.close(None).await.ok();
    drop(ws);
    for _ in 0..100 {
        if !server.state.connected.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!server.state.connected.load(Ordering::SeqCst));

    // Reconnect using the Authorization header.
    let mut second = connect_authenticated(&server).await;
    assert!(server.state.connected.load(Ordering::SeqCst));
    second.close(None).await.ok();
}

#[tokio::test]
async fn ws_rejects_invalid_token_and_second_client_conflict() {
    let server = TestServer::start(base_security()).await;

    let err = tokio_tungstenite::connect_async(auth_request(&server.ws_url(), "wrong-token"))
        .await
        .unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }

    let _first = connect_authenticated(&server).await;
    let err = tokio_tungstenite::connect_async(auth_request(&server.ws_url(), TOKEN))
        .await
        .unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 409);
        }
        other => panic!("expected HTTP 409, got {other:?}"),
    }
}

#[tokio::test]
async fn ws_rejects_foreign_origin_and_host() {
    let server = TestServer::start(base_security()).await;

    let mut bad_origin = auth_request(&server.ws_url(), TOKEN);
    bad_origin
        .headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    let err = tokio_tungstenite::connect_async(bad_origin)
        .await
        .unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 403);
        }
        other => panic!("expected HTTP 403, got {other:?}"),
    }

    let mut bad_host = auth_request(&server.ws_url(), TOKEN);
    bad_host
        .headers_mut()
        .insert("host", "evil.example:9090".parse().unwrap());
    let err = tokio_tungstenite::connect_async(bad_host)
        .await
        .unwrap_err();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 403);
        }
        other => panic!("expected HTTP 403, got {other:?}"),
    }
}

#[tokio::test]
async fn ws_preauth_timeout_closes_unauthenticated_connection() {
    let security = base_security().with_preauth_timeout(Duration::from_millis(200));
    let server = TestServer::start(security).await;
    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url())
        .await
        .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(2), next_text(&mut ws))
        .await
        .expect("preauth timeout")
        .expect("error message");
    assert!(msg.contains("authentication timeout"), "{msg}");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .is_none_or(|item| matches!(item, Ok(Message::Close(_))) || item.is_err())
    );
    assert!(!server.state.connected.load(Ordering::SeqCst));
}

#[tokio::test]
async fn ws_enforces_payload_limits() {
    let security = base_security()
        .with_max_frame_bytes(512)
        .with_max_message_bytes(512);
    let server = TestServer::start(security).await;
    let mut ws = connect_authenticated(&server).await;
    let oversized = vec![0u8; 4096];
    let send_result = ws.send(Message::Binary(oversized.into())).await;
    if send_result.is_ok() {
        let closed = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap();
        assert!(
            matches!(closed, None | Some(Err(_)) | Some(Ok(Message::Close(_)))),
            "oversized payload should close the connection, got {closed:?}"
        );
    }
    assert!(server._audio_rx.is_empty());
}

#[tokio::test]
async fn ws_failed_auth_attempts_are_rate_limited() {
    let security = base_security().with_rate_limits(2, 100);
    let server = TestServer::start(security).await;
    for _ in 0..2 {
        let err = tokio_tungstenite::connect_async(auth_request(&server.ws_url(), "wrong"))
            .await
            .unwrap_err();
        match err {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                assert_eq!(response.status(), 401);
            }
            other => panic!("expected HTTP 401, got {other:?}"),
        }
    }
    let blocked = tokio_tungstenite::connect_async(auth_request(&server.ws_url(), TOKEN))
        .await
        .unwrap_err();
    match blocked {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), 429);
        }
        other => panic!("expected HTTP 429, got {other:?}"),
    }
}
