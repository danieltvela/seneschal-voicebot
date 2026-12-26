//! Best-effort live partials from the Nemotron service's realtime WebSocket.
//!
//! The authoritative transcript remains the one-shot REST final in `client.rs`.
//! This side channel mirrors the microphone PCM to
//! `{base}/v1/audio/transcriptions/realtime` and turns the server's delta
//! snapshots into `SpeechEvent::Speech` partials for the active local VAD
//! segment. It never produces finals, never cancels local VAD/ASR, and degrades
//! silently to "no partials" when the service does not support streaming (SALM
//! or an older server) or is temporarily unavailable.
//!
//! The server's delta event has two wire shapes:
//! - current NeMo-Speech.cpp images (with the project patch) include
//!   `transcript`, the complete current hypothesis;
//! - older images only send `delta`: a suffix when the hypothesis extended,
//!   or a complete replacement otherwise. That ambiguous shape is marked
//!   `legacy_delta=true` and reconstructed heuristically.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use seneschal_common::PartialTranscript;
use seneschal_core::stt::SpeechEvent;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::config::AsrConfig;

/// Control messages from the local VAD loop. They only delimit which partials
/// belong to the open segment; they do not gate the authoritative final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PartialControl {
    SegmentStart(u64),
    SegmentClosed(u64),
}

/// One parsed server message relevant to live partials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedRealtimeEvent {
    Partial { text: String, legacy_delta: bool },
    Final,
    Cleared,
    StreamingUnsupported,
    Error(String),
    Ignore,
}

/// Parse one JSON text frame from the realtime transcription socket.
/// `current_hypothesis` is updated for legacy delta frames that lack the
/// complete `transcript` snapshot.
pub(crate) fn parse_realtime_event(
    text: &str,
    current_hypothesis: &mut String,
) -> ParsedRealtimeEvent {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return ParsedRealtimeEvent::Ignore;
    };
    let ty = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    match ty {
        "conversation.item.input_audio_transcription.delta" => {
            if let Some(transcript) = value.get("transcript").and_then(serde_json::Value::as_str) {
                *current_hypothesis = transcript.to_string();
                return ParsedRealtimeEvent::Partial {
                    text: transcript.to_string(),
                    legacy_delta: false,
                };
            }
            let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str) else {
                return ParsedRealtimeEvent::Ignore;
            };
            if current_hypothesis.is_empty() {
                *current_hypothesis = delta.to_string();
            } else if delta.starts_with(current_hypothesis.as_str())
                || current_hypothesis.starts_with(delta)
            {
                // A full replacement that starts with the previous hypothesis
                // or is a shorter prefix correction.
                *current_hypothesis = delta.to_string();
            } else {
                current_hypothesis.push_str(delta);
            }
            ParsedRealtimeEvent::Partial {
                text: current_hypothesis.clone(),
                legacy_delta: true,
            }
        }
        "conversation.item.input_audio_transcription.completed" => ParsedRealtimeEvent::Final,
        "input_audio_buffer.cleared" => ParsedRealtimeEvent::Cleared,
        "error" => {
            let code = value
                .get("code")
                .or_else(|| value.get("error").and_then(|e| e.get("code")))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let message = value
                .get("message")
                .or_else(|| value.get("error").and_then(|e| e.get("message")))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("realtime transcription error")
                .to_string();
            if code == "streaming_unsupported" {
                ParsedRealtimeEvent::StreamingUnsupported
            } else {
                ParsedRealtimeEvent::Error(message)
            }
        }
        _ => ParsedRealtimeEvent::Ignore,
    }
}

fn realtime_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    let ws = if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        format!("ws://{trimmed}")
    };
    format!("{ws}/v1/audio/transcriptions/realtime")
}

/// Spawn the best-effort realtime partial side channel.
pub(crate) fn spawn_realtime_partials(
    cfg: AsrConfig,
    audio_rx: mpsc::Receiver<Vec<f32>>,
    ctl_rx: mpsc::UnboundedReceiver<PartialControl>,
    event_tx: mpsc::Sender<SpeechEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        run_realtime_partials(cfg, audio_rx, ctl_rx, event_tx).await;
    })
}

enum ConnectionOutcome {
    Closed,
    Disabled,
    Reconnect,
}

struct RealtimeState {
    active_seq: u64,
    revision: u64,
    current_hypothesis: String,
    last_emitted: String,
    ignore_until_cleared: bool,
}

impl RealtimeState {
    fn new() -> Self {
        Self {
            active_seq: 0,
            revision: 0,
            current_hypothesis: String::new(),
            last_emitted: String::new(),
            ignore_until_cleared: false,
        }
    }
}

async fn run_realtime_partials(
    cfg: AsrConfig,
    mut audio_rx: mpsc::Receiver<Vec<f32>>,
    mut ctl_rx: mpsc::UnboundedReceiver<PartialControl>,
    event_tx: mpsc::Sender<SpeechEvent>,
) {
    let mut warned = false;
    loop {
        let mut state = RealtimeState::new();
        match run_connection(&cfg, &mut audio_rx, &mut ctl_rx, &event_tx, &mut state).await {
            ConnectionOutcome::Closed | ConnectionOutcome::Disabled => return,
            ConnectionOutcome::Reconnect => {
                if !warned {
                    warn!(
                        target: "asr",
                        url = %realtime_url(&cfg.base_url),
                        "Realtime STT partials unavailable; continuing with authoritative REST finals only"
                    );
                    warned = true;
                } else {
                    debug!(target: "asr", "Realtime STT partials reconnecting");
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

async fn run_connection(
    cfg: &AsrConfig,
    audio_rx: &mut mpsc::Receiver<Vec<f32>>,
    ctl_rx: &mut mpsc::UnboundedReceiver<PartialControl>,
    event_tx: &mpsc::Sender<SpeechEvent>,
    state: &mut RealtimeState,
) -> ConnectionOutcome {
    let url = realtime_url(&cfg.base_url);
    let mut request = match url.as_str().into_client_request() {
        Ok(request) => request,
        Err(error) => {
            debug!(target: "asr", %error, "invalid realtime URL");
            return ConnectionOutcome::Reconnect;
        }
    };
    if !cfg.api_key.trim().is_empty()
        && let Ok(value) = format!("Bearer {}", cfg.api_key.trim()).parse()
    {
        request.headers_mut().insert("authorization", value);
    }
    let connect = tokio::time::timeout(
        cfg.connect_timeout,
        tokio_tungstenite::connect_async(request),
    );
    let mut ws = match connect.await {
        Ok(Ok((ws, _response))) => ws,
        Ok(Err(error)) => {
            debug!(target: "asr", %error, "realtime STT connect failed");
            return ConnectionOutcome::Reconnect;
        }
        Err(_) => {
            debug!(target: "asr", "realtime STT connect timed out");
            return ConnectionOutcome::Reconnect;
        }
    };

    let mut session = serde_json::json!({
        "sample_rate": 16_000,
        "automatic_punctuation": true,
        "word_timestamps": false,
    });
    if !cfg.language.trim().is_empty() && !cfg.language.eq_ignore_ascii_case("auto") {
        session["language"] = serde_json::json!(cfg.language.trim());
    }
    let update = serde_json::json!({
        "type": "session.update",
        "session": session,
    });
    if ws.send(Message::text(update.to_string())).await.is_err() {
        return ConnectionOutcome::Reconnect;
    }
    info!(target: "asr", url = %url, "Realtime STT partials connected");

    loop {
        tokio::select! {
            biased;
            ctl = ctl_rx.recv() => {
                let Some(ctl) = ctl else {
                    return ConnectionOutcome::Closed;
                };
                match ctl {
                    PartialControl::SegmentStart(seq) => {
                        state.active_seq = seq;
                        state.revision = 0;
                        state.current_hypothesis.clear();
                        state.last_emitted.clear();
                    }
                    PartialControl::SegmentClosed(seq) => {
                        if state.active_seq == seq {
                            state.active_seq = 0;
                            state.revision = 0;
                            state.current_hypothesis.clear();
                            state.last_emitted.clear();
                            state.ignore_until_cleared = true;
                            let clear = serde_json::json!({"type": "input_audio_buffer.clear"});
                            if let Err(error) = ws.send(Message::text(clear.to_string())).await {
                                debug!(target: "asr", %error, "realtime STT clear send failed");
                                return ConnectionOutcome::Reconnect;
                            }
                        }
                    }
                }
            }
            audio = audio_rx.recv() => {
                let Some(audio) = audio else {
                    return ConnectionOutcome::Closed;
                };
                let mut bytes = Vec::with_capacity(audio.len() * 2);
                for sample in audio {
                    let scaled = sample.clamp(-1.0, 1.0) * i16::MAX as f32;
                    bytes.extend_from_slice(&(scaled as i16).to_le_bytes());
                }
                if let Err(error) = ws.send(Message::binary(bytes)).await {
                    debug!(target: "asr", %error, "realtime STT audio send failed");
                    return ConnectionOutcome::Reconnect;
                }
            }
            message = ws.next() => {
                let Some(message) = message else {
                    return ConnectionOutcome::Reconnect;
                };
                match message {
                    Ok(Message::Text(text)) => {
                        match parse_realtime_event(text.as_str(), &mut state.current_hypothesis) {
                            ParsedRealtimeEvent::Partial { text, legacy_delta } => {
                                if state.active_seq == 0
                                    || state.ignore_until_cleared
                                    || text.trim().is_empty()
                                    || text == state.last_emitted
                                {
                                    continue;
                                }
                                state.revision = state.revision.saturating_add(1);
                                state.last_emitted = text.clone();
                                let event = SpeechEvent::Speech(PartialTranscript {
                                    segment_seq: state.active_seq,
                                    revision: state.revision,
                                    text,
                                    legacy_delta,
                                });
                                if event_tx.send(event).await.is_err() {
                                    return ConnectionOutcome::Closed;
                                }
                            }
                            ParsedRealtimeEvent::Cleared => {
                                state.ignore_until_cleared = false;
                            }
                            ParsedRealtimeEvent::StreamingUnsupported => {
                                warn!(
                                    target: "asr",
                                    "STT service reports streaming_unsupported; disabling realtime partials"
                                );
                                return ConnectionOutcome::Disabled;
                            }
                            ParsedRealtimeEvent::Error(message) => {
                                warn!(target: "asr", %message, "Realtime STT error");
                            }
                            ParsedRealtimeEvent::Final | ParsedRealtimeEvent::Ignore => {}
                        }
                    }
                    Ok(Message::Binary(_)) => {}
                    Ok(Message::Ping(payload)) => {
                        if let Err(error) = ws.send(Message::Pong(payload)).await {
                            debug!(target: "asr", %error, "realtime STT pong failed");
                            return ConnectionOutcome::Reconnect;
                        }
                    }
                    Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                    Ok(Message::Close(_)) => return ConnectionOutcome::Reconnect,
                    Err(error) => {
                        debug!(target: "asr", %error, "realtime STT socket error");
                        return ConnectionOutcome::Reconnect;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patched_delta_uses_complete_transcript_snapshot() {
        let mut current = String::new();
        let event = parse_realtime_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","transcript":"hola que"}"#,
            &mut current,
        );
        assert_eq!(
            event,
            ParsedRealtimeEvent::Partial {
                text: "hola que".into(),
                legacy_delta: false
            }
        );
        assert_eq!(current, "hola que");
    }

    #[test]
    fn legacy_delta_reconstructs_suffix_and_replacement() {
        let mut current = String::new();
        let first = parse_realtime_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"hola"}"#,
            &mut current,
        );
        assert_eq!(
            first,
            ParsedRealtimeEvent::Partial {
                text: "hola".into(),
                legacy_delta: true
            }
        );
        let second = parse_realtime_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":" que"}"#,
            &mut current,
        );
        assert_eq!(
            second,
            ParsedRealtimeEvent::Partial {
                text: "hola que".into(),
                legacy_delta: true
            }
        );
        let replacement = parse_realtime_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"hola"}"#,
            &mut current,
        );
        assert_eq!(
            replacement,
            ParsedRealtimeEvent::Partial {
                text: "hola".into(),
                legacy_delta: true
            }
        );
    }

    #[test]
    fn parses_terminal_and_error_events() {
        let mut current = String::new();
        assert_eq!(
            parse_realtime_event(r#"{"type":"input_audio_buffer.cleared"}"#, &mut current),
            ParsedRealtimeEvent::Cleared
        );
        assert_eq!(
            parse_realtime_event(
                r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"hola."}"#,
                &mut current
            ),
            ParsedRealtimeEvent::Final
        );
        assert_eq!(
            parse_realtime_event(
                r#"{"type":"error","code":"streaming_unsupported","message":"nope"}"#,
                &mut current
            ),
            ParsedRealtimeEvent::StreamingUnsupported
        );
        assert_eq!(
            parse_realtime_event("not json", &mut current),
            ParsedRealtimeEvent::Ignore
        );
    }

    #[test]
    fn realtime_url_maps_http_to_ws() {
        assert_eq!(
            realtime_url("http://localhost:8026/"),
            "ws://localhost:8026/v1/audio/transcriptions/realtime"
        );
        assert_eq!(
            realtime_url("https://stt.example"),
            "wss://stt.example/v1/audio/transcriptions/realtime"
        );
    }

    #[tokio::test]
    async fn websocket_partials_are_tagged_with_the_active_segment() {
        use tokio_tungstenite::accept_async;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            // session.update is sent immediately after the handshake.
            let first = ws.next().await.unwrap().unwrap();
            assert!(first.into_text().unwrap().contains("session.update"));
            // Wait for the first audio frame; it proves the client is live.
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Binary(_) => break,
                    Message::Text(_) => {}
                    _ => {}
                }
            }
            ws.send(Message::text(
                r#"{"type":"conversation.item.input_audio_transcription.delta","transcript":"hola que"}"#,
            ))
            .await
            .unwrap();
            // Keep the socket alive until the client drops it.
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        });

        let mut cfg = AsrConfig {
            base_url: format!("http://{addr}"),
            api_key: String::new(),
            model: "nemotron-3.5".into(),
            language: "es".into(),
            connect_timeout: Duration::from_secs(2),
            http_timeout: Duration::from_secs(2),
            realtime_partials: true,
            preroll_ms: 300,
            hold_ms: 800,
            onset_peak: 0.02,
            onset_end_peak: 0.01,
            vad_model: String::new(),
            probe_ms: 200,
            vad_start_threshold: 0.65,
            vad_end_threshold: 0.45,
            vad_confirm_probes: 2,
            normalize_input: true,
            input_target_peak: 0.5,
            input_normalize_below: 0.1,
            input_max_gain: 500.0,
            leading_silence_ms: 200,
            upload_max_tail_ms: None,
            dump_dir: None,
        };
        let _ = &mut cfg;
        let (audio_tx, audio_rx) = mpsc::channel(8);
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::channel(8);
        spawn_realtime_partials(cfg, audio_rx, ctl_rx, event_tx);
        ctl_tx.send(PartialControl::SegmentStart(7)).unwrap();
        audio_tx.send(vec![0.1; 320]).await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let event = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "no partial event arrived");
            match tokio::time::timeout(remaining, event_rx.recv()).await {
                Ok(Some(SpeechEvent::Speech(partial))) => break partial,
                Ok(Some(_)) => continue,
                _ => panic!("event channel closed"),
            }
        };
        assert_eq!(event.segment_seq, 7);
        assert_eq!(event.revision, 1);
        assert_eq!(event.text, "hola que");
        server.abort();
    }
}
