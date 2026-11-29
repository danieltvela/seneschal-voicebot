//! End-to-end transport test against an in-process fake
//! NeMo-Speech.cpp realtime server. It verifies the wire order (config, stream
//! reset, PCM), PCM16LE encoding and the event mapping without loading the real
//! model.
//!
//! The client resets the stream for every utterance (`input_audio_buffer.clear`)
//! because the service keeps its encoder/predictor state across turns; see
//! `crates/asr/src/gate.rs`.

use std::time::Duration;

use asr::config::{AsrConfig, SAMPLE_RATE};
use asr::provider::NemotronAsrProvider;
use futures_util::{SinkExt, StreamExt};
use seneschal_core::stt::{SpeechEvent, SttProvider};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::protocol::Message;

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
        keepalive_secs: 60,
        gate_enabled: true,
    }
}

#[tokio::test]
async fn streams_pcm_and_maps_partials_and_finals() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();

        // The provider must configure punctuation before sending audio.
        let update = match ws.next().await {
            Some(Ok(Message::Text(text))) => text.to_string(),
            other => panic!("expected session.update text, got {other:?}"),
        };
        let update: serde_json::Value = serde_json::from_str(&update).unwrap();
        assert_eq!(update["type"], "session.update");
        assert_eq!(update["session"]["sample_rate"], SAMPLE_RATE);
        assert_eq!(update["session"]["automatic_punctuation"], true);
        assert_eq!(update["session"]["language"], "es-ES");
        assert_eq!(update["session"]["endpointing_ms"], 300);

        // Onset: the stream must be reset before the first audio frame so the
        // service starts the utterance on fresh encoder/predictor state.
        let clear = match ws.next().await {
            Some(Ok(Message::Text(text))) => text.to_string(),
            other => panic!("expected the stream reset before audio, got {other:?}"),
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&clear).unwrap()["type"],
            "input_audio_buffer.clear"
        );

        // One 100 ms chunk: 1600 f32 samples at 0.5 -> 1600 PCM16LE values.
        let audio = match ws.next().await {
            Some(Ok(Message::Binary(bytes))) => bytes,
            other => panic!("expected binary PCM, got {other:?}"),
        };
        assert_eq!(audio.len(), 3_200);
        assert_eq!(
            i16::from_le_bytes([audio[0], audio[1]]),
            (0.5 * i16::MAX as f32).round() as i16
        );

        for delta in ["Hola", " señor."] {
            ws.send(Message::text(
                serde_json::json!({
                    "type": "conversation.item.input_audio_transcription.delta",
                    "delta": delta,
                    "audio_processed": 0.32,
                })
                .to_string(),
            ))
            .await
            .unwrap();
        }
        ws.send(Message::text(
            serde_json::json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "Hola señor.",
                "audio_processed": 1.2,
                "event_id": "event_42",
            })
            .to_string(),
        ))
        .await
        .unwrap();

        while let Some(message) = ws.next().await {
            match message {
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    let (event_tx, mut event_rx) = mpsc::channel(8);
    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();
    provider
        .process_audio(&[0.5; 1_600], &event_tx)
        .await
        .unwrap();

    async fn event(rx: &mut mpsc::Receiver<SpeechEvent>) -> SpeechEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("event must arrive")
            .expect("event channel stays open")
    }

    assert!(matches!(
        event(&mut event_rx).await,
        SpeechEvent::SpeechStart { segment_seq: 1 }
    ));
    assert_eq!(
        match event(&mut event_rx).await {
            SpeechEvent::Speech(text) => text,
            other => panic!("expected Speech, got {other:?}"),
        },
        "Hola"
    );
    assert_eq!(
        match event(&mut event_rx).await {
            SpeechEvent::Speech(text) => text,
            other => panic!("expected Speech, got {other:?}"),
        },
        "Hola señor."
    );
    match event(&mut event_rx).await {
        SpeechEvent::SpeechEnd {
            segment_seq,
            quality,
        } => {
            assert_eq!(segment_seq, 1);
            assert_eq!(quality.text, "Hola señor.");
        }
        other => panic!("expected SpeechEnd, got {other:?}"),
    }

    // Normal shutdown closes the command channel; the fake server observes it.
    drop(provider);
    server.await.unwrap();
}

/// Trailing silence past the hold window must stop the client from streaming:
/// the service endpoints on the audio it already has, and the next utterance
/// starts on a fresh stream (another `clear`).
#[tokio::test]
async fn trailing_silence_is_held_and_the_next_turn_resets_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        assert!(matches!(ws.next().await, Some(Ok(Message::Text(_)))));

        // First onset: clear + one binary frame.
        let clear = match ws.next().await {
            Some(Ok(Message::Text(text))) => text.to_string(),
            other => panic!("expected clear, got {other:?}"),
        };
        assert!(clear.contains("input_audio_buffer.clear"));
        assert!(matches!(ws.next().await, Some(Ok(Message::Binary(_)))));

        // The 800 ms hold window is still fed (8 × 100 ms) so the service's
        // endpointing can fire on audio it actually received; the 9th silence
        // frame crosses the window and is withheld.
        for _ in 0..8 {
            assert!(
                matches!(ws.next().await, Some(Ok(Message::Binary(_)))),
                "silence inside the hold window is streamed so endpointing can fire"
            );
        }

        // Then the client goes quiet. The next frame must be the clear of the
        // *next* utterance, not more silence.
        let next = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("the client must not stay silent forever");
        match next {
            Some(Ok(Message::Text(text))) => {
                assert!(
                    text.contains("input_audio_buffer.clear"),
                    "the next utterance must reset the stream, got {text}"
                );
            }
            other => panic!("expected the next-turn clear, got {other:?}"),
        }
        assert!(matches!(ws.next().await, Some(Ok(Message::Binary(_)))));
    });

    let (event_tx, _event_rx) = mpsc::channel(8);
    let mut provider = NemotronAsrProvider::new(cfg(port)).unwrap();

    // Utterance 1: speech then long silence.
    provider
        .process_audio(&[0.5; 1_600], &event_tx)
        .await
        .unwrap();
    for _ in 0..30 {
        provider
            .process_audio(&[0.0; 1_600], &event_tx)
            .await
            .unwrap();
    }

    // Utterance 2: a new onset after the silence.
    provider
        .process_audio(&[0.5; 1_600], &event_tx)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("the fake server must observe both turns")
        .unwrap();
}
