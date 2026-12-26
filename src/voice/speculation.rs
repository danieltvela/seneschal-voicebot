//! Private speculative preparation for the streaming cascade.
//!
//! When the controller has a stable partial prefix and a likely end of turn,
//! this worker may ask the LLM for a response with the same tools/context as a
//! normal turn, plus optionally pre-synthesize its first TTS clause. The work
//! is strictly private:
//!
//! - it never mutates `LlmSession`, SQLite, TUI, Control events or playback;
//! - it never executes a tool; a stream that emits a tool call is discarded;
//! - the result is published only to `SpeculationStore`/`PreSynthCache`;
//! - the LLM actor promotes it only after the authoritative final has exactly
//!   the same lexical words (case/punctuation/whitespace ignored).
//!
//! A new cue supersedes the previous in-flight request for the same segment,
//! so continuous speech does not pile up stale LLM work.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use seneschal_common::config::Config;
use seneschal_common::tools::ToolRegistry;
use seneschal_core::llm::{LlmProvider, LlmSession, RequestOptions, StreamToken};
use seneschal_core::pipeline::{PipelineEvents, SpeculationCue, lexical_key, lexical_tokens};
use seneschal_core::tts::{StreamingTextChunker, TtsEngine};

/// Spawnable worker consuming controller speculation cues.
///
/// The task is intentionally detached from playback/history; dropping the
/// receiver aborts the current in-flight request and invalidates its store
/// entry.
#[allow(clippy::too_many_arguments)]
pub async fn speculation_task(
    events: Arc<PipelineEvents>,
    mut cues: mpsc::Receiver<SpeculationCue>,
    llm_client: Arc<dyn LlmProvider>,
    llm_session: Arc<Mutex<LlmSession>>,
    tools: Arc<Mutex<ToolRegistry>>,
    tts: Arc<RwLock<TtsEngine>>,
    config: Config,
    llm_temperature: f32,
    llm_thinking: bool,
) {
    let mut generation = 0u64;
    let mut current: Option<(String, u64, JoinHandle<()>)> = None;

    while let Some(cue) = cues.recv().await {
        if !config.speculation_enabled {
            continue;
        }
        // A newer stable-prefix cue supersedes the previous speculative work.
        if let Some((old_key, old_gen, handle)) = current.take() {
            handle.abort();
            events.speculation.fail(&old_key, old_gen);
        }

        let key = lexical_key(&cue.text);
        if key.is_empty() || lexical_tokens(&cue.text).len() < config.speculation_min_words {
            continue;
        }

        generation = generation.wrapping_add(1).max(1);
        events.speculation.begin(&key, generation);
        info!(
            target: "performance",
            seq = cue.segment_seq,
            words = lexical_tokens(&cue.text).len(),
            "Speculative preparation started"
        );

        let events_c = Arc::clone(&events);
        let llm_c = Arc::clone(&llm_client);
        let session_c = Arc::clone(&llm_session);
        let tools_c = Arc::clone(&tools);
        let tts_c = Arc::clone(&tts);
        let text = cue.text.clone();
        let key_c = key.clone();
        let timeout_ms = config.speculation_timeout_ms.max(1);
        let pre_synth = config.speculation_pre_synth;
        let temperature = llm_temperature;
        let thinking = llm_thinking;
        let handle = tokio::spawn(async move {
            let outcome = speculative_request(
                llm_c,
                session_c,
                tools_c,
                text,
                temperature,
                thinking,
                Duration::from_millis(timeout_ms),
            )
            .await;
            match outcome {
                Ok(Some(answer)) => {
                    if pre_synth
                        && let Some(first_clause) = first_clause_of(&answer)
                        && let Ok((samples, sample_rate)) =
                            synthesize_first_clause(&tts_c, &first_clause).await
                    {
                        events_c.pre_synth.put(&first_clause, samples, sample_rate);
                    }
                    let completed =
                        events_c
                            .speculation
                            .complete(&key_c, generation, answer.clone());
                    info!(
                        target: "performance",
                        completed,
                        chars = answer.len(),
                        "Speculative preparation ready"
                    );
                }
                Ok(None) => {
                    events_c.speculation.fail(&key_c, generation);
                    debug!(target: "voice", "Speculative preparation discarded (tool call/empty)");
                }
                Err(error) => {
                    events_c.speculation.fail(&key_c, generation);
                    debug!(target: "voice", %error, "Speculative preparation failed");
                }
            }
        });
        current = Some((key, generation, handle));
    }

    if let Some((key, generation, handle)) = current.take() {
        handle.abort();
        events.speculation.fail(&key, generation);
    }
}

/// Run one speculative LLM request. Returns `Ok(Some(text))` only for a
/// complete content-only answer; a tool call, timeout, cancellation or empty
/// output becomes `Ok(None)`/`Err` and is discarded.
async fn speculative_request(
    llm_client: Arc<dyn LlmProvider>,
    llm_session: Arc<Mutex<LlmSession>>,
    tools: Arc<Mutex<ToolRegistry>>,
    text: String,
    temperature: f32,
    thinking: bool,
    timeout: Duration,
) -> anyhow::Result<Option<String>> {
    let messages = {
        let session = llm_session.lock().unwrap();
        let mut messages = session.all_messages_api();
        messages.push(serde_json::json!({
            "role": "user",
            "content": text.trim(),
        }));
        messages
    };
    let tool_defs = tools.lock().unwrap().tool_definitions();
    let options = RequestOptions::new()
        .with_temperature(temperature)
        .with_thinking(thinking);

    let deadline = tokio::time::Instant::now() + timeout;
    let stream_result =
        tokio::time::timeout_at(deadline, llm_client.stream(&messages, &tool_defs, options))
            .await
            .map_err(|_| anyhow::anyhow!("speculative LLM request timed out"))?;
    let (mut rx, handle) = stream_result?;

    let mut answer = String::new();
    let mut tool_call = false;
    let collect = async {
        while let Some(token) = rx.recv().await {
            match token {
                StreamToken::Content(piece) => answer.push_str(&piece),
                StreamToken::ToolCall { .. } => {
                    tool_call = true;
                    break;
                }
                StreamToken::Reasoning(_) => {}
            }
        }
    };
    let collected = tokio::time::timeout_at(deadline, collect).await;
    if collected.is_err() || tool_call {
        handle.abort();
        return Ok(None);
    }
    if answer.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(answer))
}

/// First TTS chunk of a candidate answer, using the exact same chunker as
/// `sen_task` so the pre-synthesized PCM key matches at playback time.
fn first_clause_of(answer: &str) -> Option<String> {
    let mut chunker = StreamingTextChunker::new();
    let chunks = chunker.push_all(answer);
    if let Some(first) = chunks.first() {
        return Some(first.clone());
    }
    if let Some(rest) = chunker.flush() {
        return Some(rest);
    }
    let text = answer.trim();
    (!text.is_empty()).then(|| text.to_string())
}

async fn synthesize_first_clause(
    tts: &Arc<RwLock<TtsEngine>>,
    clause: &str,
) -> anyhow::Result<(Vec<f32>, u32)> {
    let stream = {
        let engine = tts.read().await;
        engine.synthesize_stream(clause).await?
    };
    let sample_rate = stream.sample_rate;
    let mut rx = stream.rx;
    let mut samples = Vec::new();
    let collect = async {
        while let Some(chunk) = rx.recv().await {
            samples.extend_from_slice(&chunk);
        }
    };
    match tokio::time::timeout(Duration::from_millis(2_000), collect).await {
        Ok(()) if !samples.is_empty() => Ok((samples, sample_rate)),
        Ok(()) => Err(anyhow::anyhow!("pre-synthesis produced no PCM")),
        Err(_) => Err(anyhow::anyhow!("pre-synthesis timed out")),
    }
}
