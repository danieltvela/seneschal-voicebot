//! End-to-end transport test against an in-process fake
//! NeMo-Speech.cpp realtime server. It verifies the wire order (config, stream
//! reset, PCM), PCM16LE encoding and the event mapping without loading the real
//! model.
//!
//! The client resets the stream for every utterance (`input_audio_buffer.clear`)
//! because the service keeps its encoder/predictor state across turns; see
//! `crates/asr/src/gate.rs`. Acoustic onset is local: `SpeechStart` is emitted
//! before the reset and before the first transcription delta.

use std::collections::VecDeque;
use std::time::Duration;

use asr::config::{AsrConfig, SAMPLE_RATE};
use asr::provider::NemotronAsrProvider;
use futures_util::{SinkExt, StreamExt};
use seneschal_core::stt::{
    PartialShadowReport, PartialTranscript, SpeechDetector, SpeechEvent, SttProvider,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::protocol::Message;

const CHUNK: usize = SAMPLE_RATE / 10; // 100 ms

fn cfg(port: u16) -> AsrConfig {
    AsrConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        api_key: String::new(),
        model: "nemotron-3.5".to_string(),
        language: "es-ES".to_string(),
        endpointing_ms: 300,
        connect_timeout: Duration::from_secs(2),
        http_timeout: Duration::from_secs(2),
        preroll_ms: 300,
        hold_ms: 800,
        onset_peak: 0.02,
        onset_end_peak: 0.01,
        // No model in deterministic tests: the explicit amplitude fallback is
        // used unless a detector is injected with `with_detector`.
        vad_model: String::new(),
        probe_ms: 200,
        vad_start_threshold: 0.65,
        vad_end_threshold: 0.45,
        final_timeout_ms: 2_500,
        keepalive_secs: 60,
        gate_enabled: true,
        eot_shadow_enabled: false,
        eot_shadow_path: String::new(),
        eot_model_path: String::new(),
        eot_model_sha256: String::new(),
        eot_shadow_cadence_ms: 100,
        eot_shadow_context_ms: 8_000,
        eot_shadow_queue: 16,
        eot_trace_path: String::new(),
    }
}

/// Scripted speech probabilities, one per probe window.
struct ScriptedDetector {
    probs: VecDeque<f32>,
}

impl ScriptedDetector {
    fn new(probs: impl IntoIterator<Item = f32>) -> Self {
        Self {
            probs: probs.into_iter().collect(),
        }
    }
}

impl SpeechDetector for ScriptedDetector {
    fn probe(&mut self, _chunk: &[f32]) -> f32 {
        self.probs.pop_front().unwrap_or(0.0)
    }
}

async fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn next_frame(ws: &mut WebSocketStream<TcpStream>, timeout: Duration) -> Option<Message> {
    match tokio::time::timeout(timeout, ws.next()).await {
        Ok(Some(Ok(message))) => Some(message),
        Ok(Some(Err(error))) => panic!("fake server received an error: {error}"),
        Ok(None) => None,
        Err(_) => None,
    }
}

async fn expect_session_update(ws: &mut WebSocketStream<TcpStream>) {
    let text = match next_frame(ws, Duration::from_secs(2)).await {
        Some(Message::Text(text)) => text.to_string(),
        other => panic!("expected session.update text, got {other:?}"),
    };
    let update: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(update["type"], "session.update");
    assert_eq!(update["session"]["sample_rate"], SAMPLE_RATE);
    assert_eq!(update["session"]["automatic_punctuation"], true);
    assert_eq!(update["session"]["language"], "es-ES");
    // Production commits each utterance explicitly; server-side endpointing is
    // pushed far away so it can never cut a sentence mid-thought.
    assert_eq!(update["session"]["endpointing_ms"], 60_000);
}

async fn expect_clear(ws: &mut WebSocketStream<TcpStream>) {
    let text = match next_frame(ws, Duration::from_secs(2)).await {
        Some(Message::Text(text)) => text.to_string(),
        other => panic!("expected input_audio_buffer.clear, got {other:?}"),
    };
    assert!(
        text.contains("input_audio_buffer.clear"),
        "expected the stream reset, got {text}"
    );
}

async fn expect_commit(ws: &mut WebSocketStream<TcpStream>) {
    // A 200 ms probe can consume one extra 100 ms chunk after the last
    // complete probe, so trailing silence may produce a binary frame before
    // the commit. Skip those; the first text frame must be the commit.
    loop {
        match next_frame(ws, Duration::from_secs(2)).await {
            Some(Message::Binary(_)) => continue,
            Some(Message::Text(text)) => {
                let text = text.to_string();
                assert!(
                    text.contains("input_audio_buffer.commit"),
                    "expected the utterance commit, got {text}"
                );
                return;
            }
            other => panic!("expected input_audio_buffer.commit, got {other:?}"),
        }
    }
}

async fn expect_binary(ws: &mut WebSocketStream<TcpStream>) -> Vec<u8> {
    match next_frame(ws, Duration::from_secs(2)).await {
        Some(Message::Binary(bytes)) => bytes.to_vec(),
        other => panic!("expected binary PCM, got {other:?}"),
    }
}

/// Read until the client closes the connection (the test drops the provider).
async fn drain(ws: &mut WebSocketStream<TcpStream>) {
    while let Ok(Some(Ok(_))) = tokio::time::timeout(Duration::from_secs(1), ws.next()).await {}
}

fn pcm16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect()
}

async fn send_event(ws: &mut WebSocketStream<TcpStream>, event: serde_json::Value) {
    ws.send(Message::text(event.to_string())).await.unwrap();
}

async fn event(rx: &mut mpsc::Receiver<SpeechEvent>) -> SpeechEvent {
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("event must arrive")
        .expect("event channel stays open");
    event
}

async fn expect_speech(rx: &mut mpsc::Receiver<SpeechEvent>) -> PartialTranscript {
    match event(rx).await {
        SpeechEvent::Speech(partial) => partial,
        other => panic!("expected Speech, got {other:?}"),
    }
}

async fn expect_shadow(rx: &mut mpsc::Receiver<SpeechEvent>) -> PartialShadowReport {
    match event(rx).await {
        SpeechEvent::Shadow(report) => report,
        other => panic!("expected Shadow, got {other:?}"),
    }
}

async fn expect_start(rx: &mut mpsc::Receiver<SpeechEvent>, seq: u64) {
    match event(rx).await {
        SpeechEvent::SpeechStart { segment_seq } => assert_eq!(segment_seq, seq),
        other => panic!("expected SpeechStart({seq}), got {other:?}"),
    }
}

async fn expect_end(rx: &mut mpsc::Receiver<SpeechEvent>, seq: u64, text: &str) {
    match event(rx).await {
        SpeechEvent::SpeechEnd {
            segment_seq,
            quality,
        } => {
            assert_eq!(segment_seq, seq);
            assert_eq!(quality.text, text);
        }
        other => panic!("expected SpeechEnd({seq}), got {other:?}"),
    }
}

async fn expect_abort(
    rx: &mut mpsc::Receiver<SpeechEvent>,
    seq: u64,
    reason: seneschal_core::stt::SpeechAbortReason,
) {
    match event(rx).await {
        SpeechEvent::SpeechAborted {
            segment_seq,
            reason: actual,
        } => {
            assert_eq!(segment_seq, seq);
            assert_eq!(actual, reason);
        }
        other => panic!("expected SpeechAborted({seq}), got {other:?}"),
    }
}

/// P1/P2: the acoustic onset opens the turn and emits `SpeechStart` *before*
/// the stream reset and before the first delta. The channel is pre-filled so
/// `emit` blocks: the server cannot observe the clear until the start was
/// handed to the pipeline.
#[tokio::test]
async fn idle_acoustic_onset_emits_start_before_clear_and_first_delta() {
    let (listener, port) = listener().await;
    let (blocked_tx, blocked_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;

        // `emit` is blocked on the full event channel: no reset may race it.
        let unexpected = next_frame(&mut ws, Duration::from_millis(250)).await;
        assert!(
            unexpected.is_none(),
            "the stream must not be reset before SpeechStart was emitted: {unexpected:?}"
        );
        blocked_tx.send(()).unwrap();

        expect_clear(&mut ws).await;
        let audio = expect_binary(&mut ws).await;
        assert_eq!(
            audio.len(),
            CHUNK * 2,
            "an onset on the first chunk has no pre-roll to replay"
        );
        assert_eq!(
            i16::from_le_bytes([audio[0], audio[1]]),
            (0.5 * i16::MAX as f32).round() as i16
        );

        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.delta",
                "delta": "Hola",
                "audio_processed": 0.32,
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let (event_tx, mut event_rx) = mpsc::channel(1);
    // Pre-fill the channel so the provider's SpeechStart send blocks.
    event_tx
        .send(SpeechEvent::Speech(PartialTranscript {
            segment_seq: 0,
            revision: 0,
            text: "warmup".into(),
            legacy_delta: false,
        }))
        .await
        .unwrap();

    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();

    // Wait until the server confirmed that no reset raced the blocked start.
    blocked_rx
        .await
        .expect("the server checked the blocked start");

    assert!(
        matches!(event(&mut event_rx).await, SpeechEvent::Speech(p) if p.text == "warmup"),
        "the warmup event unblocks the start emission"
    );
    expect_start(&mut event_rx, 1).await;
    // The delta sent by the server has not been received yet; the start above
    // was acoustic. The partial arrives after it.
    assert_eq!(expect_speech(&mut event_rx).await.text, "Hola");

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();
}

/// A delta after the acoustic onset must not emit a second `SpeechStart`; the
/// turn keeps the sequence assigned at onset.
#[tokio::test]
async fn delta_after_acoustic_onset_does_not_duplicate_start() {
    let (listener, port) = listener().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;

        for delta in ["Hola", " señor."] {
            send_event(
                &mut ws,
                serde_json::json!({
                    "type": "conversation.item.input_audio_transcription.delta",
                    "delta": delta,
                    "audio_processed": 0.32,
                }),
            )
            .await;
        }
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "Hola señor.",
                "audio_processed": 1.2,
                "event_id": "event_42",
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let (event_tx, mut event_rx) = mpsc::channel(8);
    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();

    expect_start(&mut event_rx, 1).await;
    assert_eq!(expect_speech(&mut event_rx).await.text, "Hola");
    assert_eq!(expect_speech(&mut event_rx).await.text, "Hola señor.");
    let report = expect_shadow(&mut event_rx).await;
    assert_eq!(report.segment_seq, 1);
    assert_eq!(report.partial_count, 2);
    assert_eq!(report.last_revision, 2);
    expect_end(&mut event_rx, 1, "Hola señor.").await;
    assert!(
        event_rx.try_recv().is_err(),
        "exactly one start is emitted per acoustic segment"
    );

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();
}

/// The updated local NeMo image adds a complete `transcript` snapshot to each
/// non-final delta. Seneschal must prefer it so punctuation/capitalization
/// rewrites replace earlier text instead of being appended.
#[tokio::test]
async fn snapshot_deltas_rewrite_earlier_text() {
    let (listener, port) = listener().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;

        for (delta, snapshot) in [
            ("hola", "hola"),
            (" que tal", "hola que tal"),
            // Upstream sends the complete replacement in `delta` when the
            // hypothesis no longer extends the previous one.
            ("Hola, ¿qué tal?", "Hola, ¿qué tal?"),
        ] {
            send_event(
                &mut ws,
                serde_json::json!({
                    "type": "conversation.item.input_audio_transcription.delta",
                    "delta": delta,
                    "transcript": snapshot,
                    "audio_processed": 0.32,
                }),
            )
            .await;
        }
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "Hola, ¿qué tal?.",
                "audio_processed": 1.2,
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let (event_tx, mut event_rx) = mpsc::channel(8);
    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();

    expect_start(&mut event_rx, 1).await;
    for (revision, text) in [(1, "hola"), (2, "hola que tal"), (3, "Hola, ¿qué tal?")] {
        let partial = expect_speech(&mut event_rx).await;
        assert_eq!(partial.segment_seq, 1);
        assert_eq!(partial.revision, revision);
        assert_eq!(partial.text, text);
        assert!(!partial.legacy_delta);
    }
    let report = expect_shadow(&mut event_rx).await;
    assert_eq!(report.partial_count, 3);
    assert_eq!(report.last_revision, 3);
    assert_eq!(report.legacy_delta_count, 0);
    assert!(report.changed_partial_count >= 1);
    expect_end(&mut event_rx, 1, "Hola, ¿qué tal?.").await;

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();
}

/// The server may skip partials: the final reuses the acoustic onset sequence.
#[tokio::test]
async fn completed_without_delta_reuses_the_onset_segment_seq() {
    let (listener, port) = listener().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "Directo.",
                "audio_processed": 0.8,
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let (event_tx, mut event_rx) = mpsc::channel(8);
    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();

    expect_start(&mut event_rx, 1).await;
    let report = expect_shadow(&mut event_rx).await;
    assert_eq!(report.segment_seq, 1);
    assert_eq!(report.partial_count, 0);
    expect_end(&mut event_rx, 1, "Directo.").await;

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();
}

/// An onset that produces no text is closed with an empty final: the pipeline
/// rejects it and no transcript ever reaches the LLM.
#[tokio::test]
async fn unconfirmed_onset_aborts_with_empty_end() {
    let (listener, port) = listener().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "",
                "audio_processed": 0.4,
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let (event_tx, mut event_rx) = mpsc::channel(8);
    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();

    expect_start(&mut event_rx, 1).await;
    let report = expect_shadow(&mut event_rx).await;
    assert_eq!(report.segment_seq, 1);
    assert_eq!(report.partial_count, 0);
    expect_end(&mut event_rx, 1, "").await;

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();
}

/// Trailing silence past the hold window must stop the client from streaming:
/// the service endpoints on the audio it already has, and the next utterance
/// starts on a fresh stream (another `clear`).
#[tokio::test]
async fn trailing_silence_is_held_and_the_next_turn_resets_again() {
    let (listener, port) = listener().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;

        // First onset: clear + one binary frame.
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;

        // The 800 ms hold window is still fed (8 × 100 ms) so the service's
        // endpointing can fire on audio it actually received; the 9th silence
        // frame crosses the window and is withheld.
        for _ in 0..8 {
            expect_binary(&mut ws).await;
        }

        // The 9th silence probe crosses the hold window: the client commits the
        // streamed utterance instead of trusting the server VAD to endpoint.
        expect_commit(&mut ws).await;
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "uno.",
                "audio_processed": 0.9,
            }),
        )
        .await;

        // Then the next frame must be the clear of the *next* utterance, not
        // more silence. The resumed onset is still streaming (only one speech
        // chunk), so its commit comes later when it actually falls silent.
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;
    });

    let (event_tx, mut event_rx) = mpsc::channel(8);
    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();

    // Utterance 1: speech then long silence.
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    for _ in 0..30 {
        provider
            .process_audio(&[0.0; CHUNK], &event_tx)
            .await
            .unwrap();
    }

    // Utterance 2: a new onset after the silence.
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();

    // Both acoustic onsets emitted their start before any final arrived.
    expect_start(&mut event_rx, 1).await;
    expect_start(&mut event_rx, 2).await;

    // The provider must stay alive until the fake server observed the replay.
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must observe both turns")
        .unwrap();
    drop(provider);
}

/// A new acoustic onset while the previous final is in flight must not reset
/// the old transport: the final can still arrive and must keep its own seq.
#[tokio::test]
async fn resume_during_hold_does_not_clear_before_previous_final() {
    let (listener, port) = listener().await;
    let (resume_seen_tx, resume_seen_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;

        // Turn 1: onset + one fed speech probe.
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;
        expect_binary(&mut ws).await;
        // Probes 3–5 are inside the 300 ms hold window; probe 6 crosses it.
        for _ in 0..3 {
            expect_binary(&mut ws).await;
        }
        // The hold window commits the streamed audio.
        expect_commit(&mut ws).await;
        resume_seen_rx
            .await
            .expect("the test observed the new onset");

        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "uno.",
                "audio_processed": 0.9,
            }),
        )
        .await;

        // Only now may the old stream be reset and the pending onset replayed.
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;
        // The resumed onset had already reached its hold window before the old
        // final arrived: the promoted transport is committed after the replay.
        expect_commit(&mut ws).await;
        // The pending final arms the clear acknowledgement guard; new-transport
        // deltas only become valid after the server confirms the reset.
        send_event(
            &mut ws,
            serde_json::json!({ "type": "input_audio_buffer.cleared" }),
        )
        .await;

        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.delta",
                "delta": "dos",
                "audio_processed": 0.2,
            }),
        )
        .await;
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "dos.",
                "audio_processed": 0.5,
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let mut config = cfg(port);
    config.probe_ms = 100;
    config.hold_ms = 300;
    config.vad_start_threshold = 0.6;
    config.vad_end_threshold = 0.4;
    let detector = ScriptedDetector::new([0.9, 0.9, 0.1, 0.1, 0.1, 0.1, 0.9, 0.9]);
    let mut provider = NemotronAsrProvider::with_detector(config, Box::new(detector)).unwrap();
    let (event_tx, mut event_rx) = mpsc::channel(8);

    // Turn 1: two speech probes, then four silent ones (hold at the 4th).
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    for _ in 0..4 {
        provider
            .process_audio(&[0.0; CHUNK], &event_tx)
            .await
            .unwrap();
    }
    expect_start(&mut event_rx, 1).await;

    // Speech resumes while the previous final is still pending, then falls
    // silent again: the pending segment is commit-ready when promoted.
    provider
        .process_audio(&[0.3; CHUNK], &event_tx)
        .await
        .unwrap();
    expect_start(&mut event_rx, 2).await;
    for _ in 0..5 {
        provider
            .process_audio(&[0.0; CHUNK], &event_tx)
            .await
            .unwrap();
    }
    // Let the ASR worker consume the queued silence and reach its hold window
    // before the fake server releases the old final.
    tokio::time::sleep(Duration::from_millis(150)).await;
    resume_seen_tx.send(()).unwrap();

    // The old final keeps its own sequence; it is still user speech and must
    // not publish a shadow report for the active segment.
    expect_end(&mut event_rx, 1, "uno.").await;

    let partial = expect_speech(&mut event_rx).await;
    assert_eq!(partial.text, "dos");
    assert_eq!(partial.segment_seq, 2);
    assert_eq!(
        partial.revision, 1,
        "revision resets for the promoted transport"
    );
    let report = expect_shadow(&mut event_rx).await;
    assert_eq!(report.segment_seq, 2);
    assert_eq!(report.partial_count, 1);
    expect_end(&mut event_rx, 2, "dos.").await;

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();
}

/// The pending onset's real audio is replayed after the previous final, with
/// the resumed speech chunk intact (first words are not lost).
#[tokio::test]
async fn pending_onset_is_replayed_after_previous_final() {
    let (listener, port) = listener().await;
    let (resume_seen_tx, resume_seen_rx) = oneshot::channel();
    let replay = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let replay_sink = std::sync::Arc::clone(&replay);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;
        expect_binary(&mut ws).await;
        for _ in 0..3 {
            expect_binary(&mut ws).await;
        }
        expect_commit(&mut ws).await;
        resume_seen_rx
            .await
            .expect("the test observed the new onset");
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "uno.",
                "audio_processed": 0.9,
            }),
        )
        .await;
        expect_clear(&mut ws).await;
        *replay_sink.lock().unwrap() = expect_binary(&mut ws).await;
        expect_commit(&mut ws).await;
        drain(&mut ws).await;
    });

    let mut config = cfg(port);
    config.probe_ms = 100;
    config.hold_ms = 300;
    config.vad_start_threshold = 0.6;
    config.vad_end_threshold = 0.4;
    let detector = ScriptedDetector::new([0.9, 0.9, 0.1, 0.1, 0.1, 0.1, 0.9]);
    let mut provider = NemotronAsrProvider::with_detector(config, Box::new(detector)).unwrap();
    let (event_tx, mut event_rx) = mpsc::channel(8);

    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    for _ in 0..4 {
        provider
            .process_audio(&[0.0; CHUNK], &event_tx)
            .await
            .unwrap();
    }
    expect_start(&mut event_rx, 1).await;

    // The resumed onset chunk carries a distinct amplitude (0.3), followed by
    // enough silence to make the pending segment commit-ready.
    provider
        .process_audio(&[0.3; CHUNK], &event_tx)
        .await
        .unwrap();
    expect_start(&mut event_rx, 2).await;
    for _ in 0..5 {
        provider
            .process_audio(&[0.0; CHUNK], &event_tx)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    resume_seen_tx.send(()).unwrap();
    expect_end(&mut event_rx, 1, "uno.").await;

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();

    let bytes = replay.lock().unwrap().clone();
    let samples = pcm16(&bytes);
    assert!(
        samples.len() >= 4 * CHUNK,
        "replay must contain the pre-roll + the resumed onset ({} samples)",
        samples.len()
    );
    let expected = (0.3 * i16::MAX as f32).round() as i16;
    // The replay is pre-roll + resumed onset + the silence that made the
    // pending segment commit-ready. The 0.3 chunk is unique in the replay.
    assert!(
        samples.iter().any(|sample| (*sample - expected).abs() <= 2),
        "the resumed onset chunk must be inside the replay"
    );
}

/// If the previous final never arrives, the recovery timeout resets the
/// transport, promotes the pending onset and rejects the old epoch's late
/// transcripts (never attached to the new sequence).
#[tokio::test]
async fn final_timeout_recovers_without_late_final_contamination() {
    let (listener, port) = listener().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;
        expect_clear(&mut ws).await;
        expect_binary(&mut ws).await;
        expect_binary(&mut ws).await;
        for _ in 0..3 {
            expect_binary(&mut ws).await;
        }
        // The hold window commits; no final arrives, so the recovery timeout
        // resets the transport on its own.
        expect_commit(&mut ws).await;
        expect_clear(&mut ws).await;
        // A late final from the abandoned transport arrives before the clear
        // acknowledgement: it must be rejected.
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "viejo.",
                "audio_processed": 1.9,
            }),
        )
        .await;
        send_event(
            &mut ws,
            serde_json::json!({ "type": "input_audio_buffer.cleared" }),
        )
        .await;
        expect_binary(&mut ws).await;

        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.delta",
                "delta": "nuevo",
                "audio_processed": 0.2,
            }),
        )
        .await;
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "nuevo.",
                "audio_processed": 0.5,
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let mut config = cfg(port);
    config.probe_ms = 100;
    config.hold_ms = 300;
    config.final_timeout_ms = 400;
    config.vad_start_threshold = 0.6;
    config.vad_end_threshold = 0.4;
    let detector = ScriptedDetector::new([0.9, 0.9, 0.1, 0.1, 0.1, 0.1, 0.9]);
    let mut provider = NemotronAsrProvider::with_detector(config, Box::new(detector)).unwrap();
    let (event_tx, mut event_rx) = mpsc::channel(8);

    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    for _ in 0..4 {
        provider
            .process_audio(&[0.0; CHUNK], &event_tx)
            .await
            .unwrap();
    }
    expect_start(&mut event_rx, 1).await;

    provider
        .process_audio(&[0.3; CHUNK], &event_tx)
        .await
        .unwrap();
    expect_start(&mut event_rx, 2).await;

    // Recovery aborts the abandoned transport with typed provenance (the old
    // segment's content is unresolved, not an authoritative empty final).
    expect_abort(
        &mut event_rx,
        1,
        seneschal_core::stt::SpeechAbortReason::FinalTimeout,
    )
    .await;
    // A late final from the abandoned epoch that still arrives before the clear
    // acknowledgement is user speech: it is delivered under its own sequence.
    expect_end(&mut event_rx, 1, "viejo.").await;

    // The new transport is the pending one; its partial and final use seq 2.
    assert_eq!(expect_speech(&mut event_rx).await.text, "nuevo");
    let report = expect_shadow(&mut event_rx).await;
    assert_eq!(report.segment_seq, 2);
    expect_end(&mut event_rx, 2, "nuevo.").await;
    assert!(
        event_rx.try_recv().is_err(),
        "the late old-epoch final must never surface"
    );

    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must finish")
        .unwrap();
}

/// Shadow telemetry must be behaviorally invisible: the same fake-server
/// scenario and the same scripted detector produce the exact same ordered
/// SpeechEvent stream with shadow off and on.
#[tokio::test]
async fn shadow_observations_never_change_the_speech_event_stream() {
    async fn run(shadow: bool) -> Vec<String> {
        let (listener, port) = listener().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            expect_session_update(&mut ws).await;
            expect_clear(&mut ws).await;
            let _ = expect_binary(&mut ws).await;
            send_event(
                &mut ws,
                serde_json::json!({
                    "type": "conversation.item.input_audio_transcription.completed",
                    "transcript": "hola",
                    "audio_processed": 0.5,
                }),
            )
            .await;
            drain(&mut ws).await;
        });

        let temp = tempfile::TempDir::new().unwrap();
        let mut cfg = cfg(port);
        cfg.eot_shadow_enabled = shadow;
        if shadow {
            cfg.eot_shadow_path = temp.path().join("shadow.jsonl").display().to_string();
        }
        let (event_tx, mut event_rx) = mpsc::channel(32);
        let mut provider = if shadow {
            NemotronAsrProvider::with_shadow_detector(
                cfg,
                Box::new(seneschal_eot::replay::ScriptedDetector::constant(1.0, 0)),
            )
            .unwrap()
        } else {
            NemotronAsrProvider::new(cfg).unwrap()
        };
        provider
            .process_audio(&[0.5; CHUNK], &event_tx)
            .await
            .unwrap();

        let mut events = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(2), event_rx.recv()).await
        {
            let end = matches!(event, SpeechEvent::SpeechEnd { .. });
            events.push(format!("{event:?}"));
            if end {
                break;
            }
        }
        drop(provider);
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("fake server finishes")
            .unwrap();
        events
    }

    let without = run(false).await;
    let with = run(true).await;
    assert_eq!(without, with);
    assert!(
        without.iter().any(|event| event.contains("SpeechEnd")),
        "the scenario must reach a final"
    );
}

/// Passive capture tracing must persist the gate probes, the acoustic start and
/// the `.completed` receipt on the provider's sample clock. This is the source
/// the recorded-production baseline and ASR-final latency are derived from.
#[tokio::test]
async fn capture_trace_writes_probes_start_and_final_on_the_same_clock() {
    let (listener, port) = listener().await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        expect_session_update(&mut ws).await;
        expect_clear(&mut ws).await;
        let _ = expect_binary(&mut ws).await;
        send_event(
            &mut ws,
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "hola",
                "audio_processed": 0.5,
            }),
        )
        .await;
        drain(&mut ws).await;
    });

    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("capture.jsonl");
    let mut cfg = cfg(port);
    cfg.eot_trace_path = path.display().to_string();
    let (event_tx, mut event_rx) = mpsc::channel(32);
    let mut provider = NemotronAsrProvider::new(cfg).unwrap();
    provider
        .process_audio(&[0.5; CHUNK], &event_tx)
        .await
        .unwrap();
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(2), event_rx.recv()).await
    {
        if matches!(event, SpeechEvent::SpeechEnd { .. }) {
            break;
        }
    }
    drop(provider);
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("fake server finishes")
        .unwrap();

    let text = std::fs::read_to_string(&path).expect("trace file is written");
    let events: Vec<seneschal_eot::types::TraceEvent> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, seneschal_eot::types::TraceEvent::Probe { .. })),
        "gate probes must be traced: {text}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, seneschal_eot::types::TraceEvent::SpeechStart { .. })),
        "the acoustic start must be traced: {text}"
    );
    let final_event = events
        .iter()
        .find_map(|event| match event {
            seneschal_eot::types::TraceEvent::Final {
                receipt_sample,
                non_empty,
                active,
                ..
            } => Some((*receipt_sample, *non_empty, *active)),
            _ => None,
        })
        .expect("the .completed receipt must be traced");
    assert!(final_event.0 > 0, "receipt uses the fed-samples clock");
    assert!(final_event.1, "non-empty transcript");
    assert!(final_event.2, "the final belongs to the active segment");
}
