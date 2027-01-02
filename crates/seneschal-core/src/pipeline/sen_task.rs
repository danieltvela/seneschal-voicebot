use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{broadcast, mpsc};
use tracing::info;

use super::state::PipelineEvents;
use crate::pipeline::frames::PipelineFrame;
use crate::tts::StreamingTextChunker;

/// SEN task: receives LLM tokens via typed channel, splits them into streamable
/// clauses/sentences, and forwards them to tts_task via a second typed channel.
pub async fn sen_task(
    events: Arc<PipelineEvents>,
    mut llm_rx: mpsc::Receiver<PipelineFrame>,
    sentences_tx: mpsc::Sender<PipelineFrame>,
    t_vad_end: Arc<Mutex<Option<Instant>>>,
    t_llm_post_send: Arc<Mutex<Option<Instant>>>,
) {
    let mut cancel_rx = events.barge_in_tx.subscribe();
    let mut splitter = StreamingTextChunker::new();
    let mut first_sentence_logged = false;
    // Turn currently buffered in the splitter. A stale onset broadcast (its id
    // no longer matches) must not clear the new turn's buffered tokens.
    let mut current_utterance: Option<u64> = None;
    // Tokens preserved from a cancelled turn's queue (a newer turn may already
    // have started when the cancel broadcast is observed).
    let mut deferred_frames: VecDeque<PipelineFrame> = VecDeque::new();

    loop {
        // Cancellation is polled before deferred work so a delayed cancel for
        // the old turn cannot let a newer token inherit its buffer.
        match cancel_rx.try_recv() {
            Ok(cancel) => {
                if apply_cancel_for_turn(
                    Ok(cancel),
                    &mut current_utterance,
                    &mut splitter,
                    &mut first_sentence_logged,
                    &mut llm_rx,
                    &mut deferred_frames,
                ) {
                    continue;
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                apply_cancel_for_turn(
                    Err(broadcast::error::RecvError::Lagged(1)),
                    &mut current_utterance,
                    &mut splitter,
                    &mut first_sentence_logged,
                    &mut llm_rx,
                    &mut deferred_frames,
                );
                continue;
            }
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => {}
        }

        let frame = if let Some(frame) = deferred_frames.pop_front() {
            Some(frame)
        } else {
            tokio::select! {
                cancel = cancel_rx.recv() => {
                    if apply_cancel_for_turn(
                        cancel,
                        &mut current_utterance,
                        &mut splitter,
                        &mut first_sentence_logged,
                        &mut llm_rx,
                        &mut deferred_frames,
                    ) {
                        continue;
                    }
                    continue;
                }
                frame = llm_rx.recv() => frame,
            }
        };

        match frame {
            Some(PipelineFrame::LLMToken {
                utterance_id,
                token,
            }) => {
                if current_utterance != Some(utterance_id) {
                    // The previous turn's splitter remainder belongs to a
                    // cancelled/ended turn; never concatenate it with a new one.
                    splitter = StreamingTextChunker::new();
                    first_sentence_logged = false;
                    current_utterance = Some(utterance_id);
                }
                if !first_sentence_logged {
                    // Log latency on first token reaching sen_task.
                    if let Some(t0) = t_vad_end.lock().unwrap().as_ref() {
                        let ms = t0.elapsed().as_millis();
                        info!(target: "performance", "[+{}ms] first token → sentence splitter", ms);
                    }
                }
                for sentence in splitter.push_all(&token) {
                    if !first_sentence_logged {
                        first_sentence_logged = true;
                        events.emit_latency(utterance_id, super::LatencyStage::FirstSentence);
                        if let Some(t0) = t_vad_end.lock().unwrap().as_ref() {
                            let tts_queue_ms = t0.elapsed().as_millis();
                            info!(target: "performance", "[+{}ms] first sentence → TTS queue", tts_queue_ms);
                            if let Some(t_llm_sent) = t_llm_post_send.lock().unwrap().as_ref() {
                                info!(target: "performance", "  └─ LLM processing: {}ms", t_llm_sent.elapsed().as_millis());
                            }
                        }
                    }
                    let _ = sentences_tx
                        .send(PipelineFrame::SentenceReady {
                            utterance_id,
                            sentence,
                        })
                        .await;
                }
            }
            Some(PipelineFrame::LLMResponseDone {
                utterance_id,
                end_of_turn,
                ..
            }) => {
                if current_utterance != Some(utterance_id) {
                    splitter = StreamingTextChunker::new();
                    current_utterance = Some(utterance_id);
                }
                if let Some(sentence) = splitter.flush() {
                    if !first_sentence_logged {
                        events.emit_latency(utterance_id, super::LatencyStage::FirstSentence);
                    }
                    let _ = sentences_tx
                        .send(PipelineFrame::SentenceReady {
                            utterance_id,
                            sentence,
                        })
                        .await;
                }
                // Forward LLMResponseDone to tts_task so it knows no more
                // sentences are coming for this utterance and can transition
                // the pipeline FSM back to PipelineState::Idle.
                let _ = sentences_tx
                    .send(PipelineFrame::LLMResponseDone {
                        utterance_id,
                        full_text: String::new(),
                        end_of_turn,
                    })
                    .await;
                if end_of_turn {
                    current_utterance = None;
                }
                first_sentence_logged = false;
            }
            Some(_) => {}
            None => break, // channel closed — exit
        }
    }
}

/// Turn id carried by a frame that flows through `sen_task`.
fn frame_turn_id(frame: &PipelineFrame) -> Option<u64> {
    match frame {
        PipelineFrame::LLMToken { utterance_id, .. }
        | PipelineFrame::LLMResponseDone { utterance_id, .. } => Some(*utterance_id),
        _ => None,
    }
}

/// Apply one barge-in if it refers to the current (or wildcard) turn. Drains
/// only the cancelled turn's queued frames and preserves newer turns.
fn apply_cancel_for_turn(
    cancel: Result<u64, broadcast::error::RecvError>,
    current: &mut Option<u64>,
    splitter: &mut StreamingTextChunker,
    first_sentence_logged: &mut bool,
    llm_rx: &mut mpsc::Receiver<PipelineFrame>,
    deferred_frames: &mut VecDeque<PipelineFrame>,
) -> bool {
    let cancel_id = match cancel {
        Ok(0) => None, // wildcard
        Ok(id) => Some(id),
        Err(_) => None, // lagged/closed: conservative wildcard
    };
    // A manual wildcard while nothing is buffered is a stale onset (the legacy
    // handler broadcasts one at every SpeechStart), not a cancellation of the
    // next turn. The controller sends a targeted id for a pending turn.
    if cancel_id.is_none() && current.is_none() {
        return true;
    }
    let matches_current = cancel_id.is_none() || *current == cancel_id;

    // Remove the cancelled turn's frames even when it has not produced its
    // first token yet: otherwise those queued tokens would be emitted later
    // and could contaminate the next turn's splitter.
    match cancel_id {
        None => deferred_frames.clear(),
        Some(id) => deferred_frames.retain(|frame| frame_turn_id(frame) != Some(id)),
    }
    while let Ok(frame) = llm_rx.try_recv() {
        let keep = match cancel_id {
            None => false,
            Some(id) => frame_turn_id(&frame) != Some(id),
        };
        if keep {
            deferred_frames.push_back(frame);
        }
    }

    if matches_current {
        *splitter = StreamingTextChunker::new();
        *first_sentence_logged = false;
        *current = None;
    }
    true
}

#[cfg(test)]
mod turn_filter_tests {
    use super::*;
    use crate::pipeline::state::PipelineEvents;
    use std::time::Duration;

    async fn recv_sentence(rx: &mut mpsc::Receiver<PipelineFrame>) -> Option<String> {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(PipelineFrame::SentenceReady { sentence, .. })) => Some(sentence),
            _ => None,
        }
    }

    #[tokio::test]
    async fn stale_cancel_does_not_reset_the_new_turn_buffer() {
        let events = Arc::new(PipelineEvents::new());
        let (llm_tx, llm_rx) = mpsc::channel(16);
        let (sentences_tx, mut sentences_rx) = mpsc::channel(16);
        let task = tokio::spawn(sen_task(
            events.clone(),
            llm_rx,
            sentences_tx,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        ));

        llm_tx
            .send(PipelineFrame::LLMToken {
                utterance_id: 2,
                token: "Hola".into(),
            })
            .await
            .unwrap();
        events.barge_in_tx.send(1).ok(); // stale: previous turn
        llm_tx
            .send(PipelineFrame::LLMToken {
                utterance_id: 2,
                token: " mundo. ".into(),
            })
            .await
            .unwrap();

        assert_eq!(
            recv_sentence(&mut sentences_rx).await.as_deref(),
            Some("Hola mundo."),
            "a stale cancel must not drop the new turn's buffered text"
        );

        task.abort();
    }

    #[tokio::test]
    async fn cancel_before_first_token_drops_queued_stale_frames() {
        let events = Arc::new(PipelineEvents::new());
        let (llm_tx, llm_rx) = mpsc::channel(16);
        let (sentences_tx, mut sentences_rx) = mpsc::channel(16);
        let task = tokio::spawn(sen_task(
            events.clone(),
            llm_rx,
            sentences_tx,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        ));

        // Queue turn 1's token, its cancellation, and turn 2's token without
        // yielding between them. Whichever order the actor observes, turn 1
        // must not contribute to turn 2's sentence.
        llm_tx
            .send(PipelineFrame::LLMToken {
                utterance_id: 1,
                token: "vieja".into(),
            })
            .await
            .unwrap();
        events.barge_in_tx.send(1).ok();
        llm_tx
            .send(PipelineFrame::LLMToken {
                utterance_id: 2,
                token: "nueva. ".into(),
            })
            .await
            .unwrap();

        assert_eq!(
            recv_sentence(&mut sentences_rx).await.as_deref(),
            Some("nueva."),
            "queued stale tokens must be dropped even before the first token"
        );

        task.abort();
    }

    #[tokio::test]
    async fn delayed_cancel_for_the_previous_turn_does_not_clear_the_next() {
        let events = Arc::new(PipelineEvents::new());
        let (llm_tx, llm_rx) = mpsc::channel(16);
        let (sentences_tx, mut sentences_rx) = mpsc::channel(16);
        let task = tokio::spawn(sen_task(
            events.clone(),
            llm_rx,
            sentences_tx,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        ));

        // Turn 1 left a partial fragment in the splitter without an end frame.
        llm_tx
            .send(PipelineFrame::LLMToken {
                utterance_id: 1,
                token: "vieja".into(),
            })
            .await
            .unwrap();
        // Turn 2 starts; the turn change must discard turn 1's fragment.
        llm_tx
            .send(PipelineFrame::LLMToken {
                utterance_id: 2,
                token: "nueva".into(),
            })
            .await
            .unwrap();
        // Turn 1's cancellation is observed late.
        events.barge_in_tx.send(1).ok();
        llm_tx
            .send(PipelineFrame::LLMToken {
                utterance_id: 2,
                token: " respuesta. ".into(),
            })
            .await
            .unwrap();

        assert_eq!(
            recv_sentence(&mut sentences_rx).await.as_deref(),
            Some("nueva respuesta."),
            "a delayed old cancel must not contaminate or drop turn 2"
        );

        task.abort();
    }
}

#[cfg(test)]
mod latency_tests {
    use std::time::Instant;

    /// Instant::now() overhead must stay below 1ms micro-benchmark.
    #[test]
    fn instant_overhead_baseline() {
        const ITERATIONS: usize = 100_000;
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            let _ = Instant::now();
        }
        let total_us = start.elapsed().as_micros();
        let avg_ns = total_us as f64 / ITERATIONS as f64;
        let avg_ms = avg_ns / 1_000.0;
        assert!(
            avg_ms < 1.0,
            "Instant::now() avg overhead {:.4}ms (avg {:.*}ns) — expected < 1ms",
            avg_ms,
            2,
            avg_ns
        );
    }

    /// Elapsed calculation correctly captures wall-clock duration.
    #[test]
    fn elapsed_logs_correctly() {
        let t0 = Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let elapsed_ms = t0.elapsed().as_millis();
        assert!(
            elapsed_ms >= 50,
            "logged latency {}ms should be ≥ 50ms",
            elapsed_ms
        );
    }
}
