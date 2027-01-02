use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::frames::PipelineFrame;
use super::fsm::{PauseReason, PipelineState};
use super::state::PipelineEvents;
use crate::llm::{LlmProvider, LlmSession};
use crate::memory::{build_memory_context, extract_memories};
use crate::profile::{ProfileFact, build_profile_context, extract_facts};
use seneschal_common::ContextFiles;
use seneschal_common::db::{Database, Memory};
use seneschal_common::events::PluginPromptSections;
use seneschal_common::events::ProactiveEvent;
use seneschal_common::i18n;
use seneschal_common::tools::PromptBuildState;

/// Convert a token budget to the character estimate used by
/// [`crate::llm::LlmSession::needs_consolidation`] (3.5 chars/token).
fn token_budget_to_chars(tokens: usize) -> usize {
    tokens.saturating_mul(7) / 2
}

/// Character budget for `[USER PROFILE] + [MEMORIES]`, derived from the
/// configured context window and `MEMORY_BUDGET_PCT`.
///
/// `0` means the L1 saturation check is disabled. The returned value mirrors
/// the estimate used by `LlmSession::needs_consolidation` (10 tokens per
/// 35 characters).
fn memory_budget_chars(context_tokens: usize, memory_budget_pct: usize) -> Option<usize> {
    if memory_budget_pct == 0 {
        return None;
    }
    let budget_tokens = context_tokens.saturating_mul(memory_budget_pct) / 100;
    Some(token_budget_to_chars(budget_tokens))
}

/// Check whether the profile + memories context sections exceed the configured
/// memory budget and emit `ProactiveEvent::L1Saturated` if so.
///
/// The budget is `MEMORY_BUDGET_PCT` percent of the configured LLM context
/// window, not a fixed character count. This is a non-blocking check — it sends
/// the event via `try_send` so the pipeline is not delayed. The `already_notified`
/// flag ensures the event is emitted at most once per session (using
/// `compare_exchange` for thread safety).
pub fn check_system_prompt_saturation(
    profile_facts: &[ProfileFact],
    memories: &[Memory],
    context_tokens: usize,
    memory_budget_pct: usize,
    proactive_tx: &mpsc::Sender<ProactiveEvent>,
    already_notified: &AtomicBool,
) {
    let Some(threshold) = memory_budget_chars(context_tokens, memory_budget_pct) else {
        return;
    };

    let profile_len = build_profile_context(profile_facts).len();
    let memory_len = build_memory_context(memories).len();
    // corrections_len reserved for future use (T12 — immutable rules injection)
    let total_chars = profile_len + memory_len;

    if total_chars > threshold
        && already_notified
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        let event = ProactiveEvent::L1Saturated {
            total_chars,
            threshold,
        };
        if let Err(e) = proactive_tx.try_send(event) {
            warn!(target: "memory", "Failed to send L1Saturated event: {e}");
        } else {
            info!(
                target: "memory",
                "L1 saturation detected: {total_chars} chars > {threshold} chars \
                 ({memory_budget_pct}% of {context_tokens} tokens) — event emitted"
            );
        }
    }
}

/// Assemble the full system prompt from its components.
///
/// Order: base prompt → tool instructions → [IMMUTABLE RULES] → [USER PROFILE] → [MEMORIES] → [AGENTS].
/// Tool instructions are placed immediately after the base prompt so the model sees them
/// early and cannot ignore them, even when the rest of the prompt is very long.
///
/// Agent routing is handled by `AgentRegistry::system_prompt_section()` which only
/// includes routing information when agents are configured via `AGENT_{}_WHEN_TO_USE`.
#[allow(clippy::too_many_arguments)]
pub fn build_system_prompt(
    base_prompt: &str,
    wake_word: &str,
    profile_facts: &[ProfileFact],
    memories: &[Memory],
    agent_section: &str,
    tool_section: &str,
    corrections: &[crate::profile::Correction],
    plugin_sections: &PluginPromptSections,
) -> String {
    if !plugin_sections.replace.is_empty() {
        format!(
            "Your name is {}.\n\n{}{}{}{}{}{}",
            wake_word,
            plugin_sections.replace,
            tool_section,
            crate::profile::build_corrections_context(corrections),
            build_profile_context(profile_facts),
            build_memory_context(memories),
            agent_section,
        )
    } else {
        format!(
            "{}{}\nYour name is {}.\n\n{}{}{}{}{}{}",
            plugin_sections.prepend,
            base_prompt,
            wake_word,
            plugin_sections.append,
            tool_section,
            crate::profile::build_corrections_context(corrections),
            build_profile_context(profile_facts),
            build_memory_context(memories),
            agent_section,
        )
    }
}

/// Core consolidation work: extract profile facts + memories, summarize old
/// turns, rebuild the system prompt, and apply the compacted session.
///
/// Called both by `consolidation_task` (recurring) and at startup when the
/// context already exceeds `LLM_IDLE_MIN_CONTEXT_PCT`.
#[allow(clippy::too_many_arguments)]
pub async fn run_consolidation_cycle(
    background_client: &dyn LlmProvider,
    db: &Database,
    context: &ContextFiles,
    session_id: uuid::Uuid,
    llm_session: &Arc<Mutex<LlmSession>>,
    prompt_build_state: &Arc<Mutex<PromptBuildState>>,
    keep_turns: usize,
    context_tokens: usize,
    memory_budget_pct: usize,
    base_prompt: &str,
    wake_word: &str,
    agent_section: &str,
    tool_section: &str,
    proactive_tx: &mpsc::Sender<ProactiveEvent>,
    already_notified: &AtomicBool,
) {
    let (conversation_text, summary_prompt, turns_to_summarize) = {
        let s = llm_session.lock().unwrap();
        let count = s.summarizable_turn_count(keep_turns);
        let prompt = s.build_summary_prompt(keep_turns);
        let mut conv = String::new();
        for msg in &s.messages[..count.min(s.messages.len())] {
            if let (Some(role), Some(content)) = (msg["role"].as_str(), msg["content"].as_str())
                && (role == "user" || role == "assistant")
            {
                conv.push_str(role);
                conv.push_str(": ");
                conv.push_str(content);
                conv.push_str("\n\n");
            }
        }
        (conv, prompt, count)
    };

    // Profile facts.
    if !conversation_text.is_empty() {
        let facts = extract_facts(background_client, &conversation_text, "").await;
        for fact in facts {
            if let Err(e) = context
                .upsert_profile_fact(&fact.key, &fact.value, fact.confidence)
                .await
            {
                warn!(target: "profile", "Failed to save profile fact '{}': {}", fact.key, e);
            } else {
                debug!(target: "profile", "Profile: {} = {} ({:.0}%)", fact.key, fact.value, fact.confidence * 100.0);
            }
        }
    }

    // Persistent memories.
    let existing_memories = context.load_active_memories().await.unwrap_or_default();
    let mem_result =
        extract_memories(background_client, &conversation_text, &existing_memories).await;
    for id in &mem_result.archive_ids {
        if let Err(e) = context.deactivate_memory(*id).await {
            warn!(target: "memory", "Failed to archive memory id={}: {}", id, e);
        }
    }
    if !mem_result.new_memories.is_empty() {
        info!(target: "memory", "Extracted {} new memories", mem_result.new_memories.len());
        if let Err(e) = context
            .save_memories_batch(&mem_result.new_memories, session_id)
            .await
        {
            warn!(target: "memory", "Failed to save memories: {}", e);
        }
    }
    if !mem_result.archive_ids.is_empty() {
        info!(target: "memory", "Archived {} outdated memories", mem_result.archive_ids.len());
    }

    // Summarize.
    let summary = if let Some(prompt) = summary_prompt {
        match background_client.complete(&prompt).await {
            Ok(s) if !s.is_empty() => {
                info!(target: "memory", "Summary: {}", s);
                Some(s)
            }
            Ok(_) => {
                warn!(target: "memory", "Summarization returned empty result");
                None
            }
            Err(e) => {
                warn!(target: "memory", "Summarization failed: {}", e);
                None
            }
        }
    } else {
        None
    };

    // Persist summary and rebuild system prompt.
    if let Some(ref summary_text) = summary {
        let prev_through_id = db.get_summary_through_id(session_id).await.unwrap_or(0);
        let through_id = db
            .get_message_id_at_offset(
                session_id,
                prev_through_id,
                turns_to_summarize.saturating_sub(1),
            )
            .await
            .ok()
            .flatten()
            .unwrap_or(0);
        if through_id > 0
            && let Err(e) = db.save_summary(session_id, summary_text, through_id).await
        {
            warn!(target: "db", "Failed to persist summary: {}", e);
        }
    }

    let fresh_profile = context.load_user_profile().await.unwrap_or_default();
    let fresh_profile_facts: Vec<ProfileFact> = fresh_profile
        .into_iter()
        .map(|(key, value, confidence)| ProfileFact {
            key,
            value,
            confidence,
        })
        .collect();
    let fresh_memories = context.load_active_memories().await.unwrap_or_default();
    let fresh_rules: Vec<crate::profile::Correction> = context
        .load_immutable_rules()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(topic, text, confidence)| crate::profile::Correction {
            topic,
            correction_text: text,
            confidence,
        })
        .collect();
    let new_system_prompt = build_system_prompt(
        base_prompt,
        wake_word,
        &fresh_profile_facts,
        &fresh_memories,
        agent_section,
        tool_section,
        &fresh_rules,
        &PluginPromptSections::default(),
    );

    // Emit L1 saturation event if context exceeds the threshold (at most once
    // per session — the `already_notified` flag ensures this).
    check_system_prompt_saturation(
        &fresh_profile_facts,
        &fresh_memories,
        context_tokens,
        memory_budget_pct,
        proactive_tx,
        already_notified,
    );

    {
        let mut s = llm_session.lock().unwrap();
        if let Some(ref summary_text) = summary {
            s.apply_summary(summary_text, keep_turns);
        }
        s.set_system_prompt(new_system_prompt);
        // Re-inject prompt-build system message if mode is still active after consolidation.
        let pb_state = prompt_build_state.lock().unwrap();
        if pb_state.is_active() {
            let has_pb_msg = s.messages.iter().any(|m| {
                m.get("content")
                    .and_then(|c| c.as_str())
                    .map(|c| c.contains("[PROMPT-BUILD MODE ACTIVE]"))
                    .unwrap_or(false)
            });
            if !has_pb_msg {
                s.add_system_turn(
                    "[PROMPT-BUILD MODE ACTIVE] You are in prompt-build mode. \
                     User messages are instructions to modify the prompt. \
                     After changes, call set_prompt_build(action: \"update\"). \
                     After saving/copying/sending the prompt, call set_prompt_build(action: \"cancel\"). \
                     The current prompt text is in your tool call history."
                );
            }
        }
    }

    info!(
        target: "memory",
        "Consolidation complete — prompt rebuilt ({} profile facts, {} memories, {} recent turns kept)",
        fresh_profile_facts.len(), fresh_memories.len(), keep_turns,
    );
}

/// Context consolidation task: blocks on LLM_POST_FINISHED, runs a full
/// memory consolidation cycle when the context window approaches its limit.
#[allow(clippy::too_many_arguments)]
pub async fn consolidation_task(
    events: Arc<PipelineEvents>,
    pipeline_state_tx: Arc<watch::Sender<PipelineState>>,
    mut pipeline_state_rx: watch::Receiver<PipelineState>,
    transcript_tx: mpsc::Sender<PipelineFrame>,
    llm_session: Arc<Mutex<LlmSession>>,
    prompt_build_state: Arc<Mutex<PromptBuildState>>,
    background_client: Arc<dyn LlmProvider>,
    db: Database,
    context: ContextFiles,
    session_id: uuid::Uuid,
    context_tokens: usize,
    keep_turns: usize,
    threshold_pct: usize,
    memory_budget_pct: usize,
    idle_consolidation_secs: u64,
    idle_min_context_pct: usize,
    base_prompt: String,
    base_prompt_override: Option<String>,
    _wake_word: String,
    agent_section: String,
    tool_section: String,
    _language: String,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    already_notified: Arc<AtomicBool>,
    hot_settings: Arc<std::sync::Mutex<seneschal_common::settings::HotSettings>>,
) {
    let mut cancel_rx = events.barge_in_tx.subscribe();
    let mut last_turn_at = Instant::now();

    loop {
        let triggered_by_idle = loop {
            let idle_wait = if idle_consolidation_secs > 0 {
                let elapsed = last_turn_at.elapsed().as_secs();
                let remaining = idle_consolidation_secs.saturating_sub(elapsed);
                Duration::from_secs(remaining.clamp(1, 60))
            } else {
                Duration::from_secs(3600)
            };

            tokio::select! {
                _ = events.llm_post_finished.notified() => {
                    last_turn_at = Instant::now();
                    break false;
                }
                _ = tokio::time::sleep(idle_wait) => {
                    let elapsed = last_turn_at.elapsed().as_secs();
                    if idle_consolidation_secs > 0
                        && elapsed >= idle_consolidation_secs
                        && !pipeline_state_rx.borrow().is_busy()
                    {
                        break true;
                    }
                }
                _ = cancel_rx.recv() => {}
            }
        };

        // Hot settings (issue #33): reload wake word/language on every cycle.
        // `wake_word` may be a comma-separated alias list for gating, but the
        // rebuilt prompt renders a single identity (`Your name is {word}`), so
        // use the primary alias only (issue #5 review).
        let (wake_word, language) = {
            let hot = hot_settings.lock().unwrap();
            (hot.primary_wake_word().to_string(), hot.language.clone())
        };

        let (needs, approx_tokens, current_pct, msg_count, effective_threshold) = {
            let s = llm_session.lock().unwrap();
            let approx = s.approx_tokens();
            let pct = (approx * 100).checked_div(context_tokens).unwrap_or(0);
            let effective = if triggered_by_idle {
                idle_min_context_pct
            } else {
                threshold_pct
            };
            let needs = s.needs_consolidation(context_tokens, effective);
            (needs, approx, pct, s.messages.len(), effective)
        };
        info!(
            target: "memory",
            "Context check ({}): ~{} tokens / {} max ({}%) — threshold {}% — {} msgs — consolidation {}",
            if triggered_by_idle { "idle" } else { "post-turn" },
            approx_tokens, context_tokens, current_pct, effective_threshold,
            msg_count,
            if needs { "TRIGGERED" } else { "not needed" },
        );
        if !needs {
            while cancel_rx.try_recv().is_ok() {}
            if triggered_by_idle {
                last_turn_at = Instant::now();
            }
            continue;
        }

        if !triggered_by_idle {
            info!(target: "memory", "Context limit approaching — starting announced consolidation");

            // Wait for LLM to finish its current turn before interrupting.
            loop {
                if !pipeline_state_rx.borrow().is_busy() {
                    break;
                }
                pipeline_state_rx.changed().await.ok();
            }
            transcript_tx
                .send(PipelineFrame::SystemNotification {
                    text: i18n::get_notification("reorganize_memory", &language).to_string(),
                    delivery_id: None,
                })
                .await
                .ok();

            loop {
                tokio::select! {
                    _ = events.llm_post_finished.notified() => { break; }
                    _ = cancel_rx.recv() => {}
                }
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = pipeline_state_tx.send(PipelineState::Paused {
                reason: PauseReason::Consolidation,
            });
            info!(target: "memory", "Pipeline paused — running consolidation...");
        } else {
            info!(target: "memory", "Idle timer — running silent consolidation...");
        }

        // Re-read SENESCHAL.md on every cycle so edits are not stuck behind
        // the copy loaded at process start. An active plugin override, when
        // present, remains authoritative.
        let cycle_base_prompt = match base_prompt_override.as_deref() {
            Some(overridden) => overridden.to_string(),
            None => match context.load_system_prompt().await {
                Ok(Some(prompt)) => prompt,
                Ok(None) => base_prompt.clone(),
                Err(error) => {
                    warn!(target: "context", "Failed to reload SENESCHAL.md ({error:#}); keeping the previous prompt");
                    base_prompt.clone()
                }
            },
        };
        run_consolidation_cycle(
            background_client.as_ref(),
            &db,
            &context,
            session_id,
            &llm_session,
            &prompt_build_state,
            keep_turns,
            context_tokens,
            memory_budget_pct,
            &cycle_base_prompt,
            &wake_word,
            &agent_section,
            &tool_section,
            &proactive_tx,
            &already_notified,
        )
        .await;

        if !triggered_by_idle {
            let _ = pipeline_state_tx.send(PipelineState::Idle);
            let now = chrono::Local::now().format("%H:%M").to_string();
            transcript_tx
                .send(PipelineFrame::SystemNotification {
                    text: i18n::get_notification("memory_reorganized", &language)
                        .replace("{now}", &now)
                        .to_string(),
                    delivery_id: None,
                })
                .await
                .ok();
            info!(target: "memory", "Consolidation cycle finished — pipeline resumed");
        }

        last_turn_at = Instant::now();
        while cancel_rx.try_recv().is_ok() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;

    use crate::profile::ProfileFact;
    use seneschal_common::db::Memory;

    /// Helper: build a profile fact with a long value.
    fn long_fact(value: &str) -> ProfileFact {
        ProfileFact {
            key: "test_key".into(),
            value: value.to_string(),
            confidence: 0.9,
        }
    }

    /// Helper: build a memory with long content.
    fn long_memory(content: &str) -> Memory {
        Memory {
            id: 1,
            content: content.to_string(),
            category: "general".into(),
            source_session_id: None,
            created_at: "".into(),
            updated_at: "".into(),
        }
    }

    #[tokio::test]
    async fn test_saturation_triggers_when_over_threshold() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let notified = AtomicBool::new(false);

        // 1000 tokens -> 3500 chars at the 3.5 chars/token estimate.
        let facts = vec![long_fact(&"x".repeat(3000))]; // profile ~3000 chars
        let mems = vec![long_memory(&"y".repeat(2000))]; // memories ~2000 chars
        // total ~5000 > 3500

        check_system_prompt_saturation(&facts, &mems, 1000, 100, &tx, &notified);

        // Flush — try_send is synchronous so the event should be in the channel.
        let received = rx.try_recv().expect("Expected L1Saturated event");
        match received {
            ProactiveEvent::L1Saturated {
                total_chars,
                threshold,
            } => {
                assert!(
                    total_chars > threshold,
                    "total_chars={total_chars} should exceed threshold={threshold}"
                );
                assert_eq!(threshold, token_budget_to_chars(1000));
            }
            other => panic!("Expected L1Saturated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_saturation_no_event_when_below_threshold() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let notified = AtomicBool::new(false);

        let facts = vec![long_fact("short")];
        let mems = vec![long_memory("tiny")];

        check_system_prompt_saturation(&facts, &mems, 1000, 100, &tx, &notified);

        // Channel should be empty — nothing sent.
        assert!(
            rx.try_recv().is_err(),
            "No event should be emitted when below threshold"
        );
    }

    #[tokio::test]
    async fn test_saturation_deduplication() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let notified = AtomicBool::new(false);

        let facts = vec![long_fact(&"x".repeat(3000))];
        let mems = vec![long_memory(&"y".repeat(2000))];

        // First call: should emit.
        check_system_prompt_saturation(&facts, &mems, 1000, 100, &tx, &notified);
        assert!(rx.try_recv().is_ok(), "First call should emit an event");

        // Second call: `notified` is now true, should NOT emit.
        check_system_prompt_saturation(&facts, &mems, 1000, 100, &tx, &notified);
        assert!(
            rx.try_recv().is_err(),
            "Second call must NOT emit — deduplication failed"
        );
    }

    #[tokio::test]
    async fn test_saturation_uses_memory_budget_pct() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let notified = AtomicBool::new(false);

        // 20% of 32,768 tokens = 6,553 tokens -> 22,935 chars.
        let threshold = token_budget_to_chars(32_768 * 20 / 100);
        let facts = vec![long_fact("short")];
        let below = vec![long_memory(&"y".repeat(20_000))];

        check_system_prompt_saturation(&facts, &below, 32_768, 20, &tx, &notified);
        assert!(
            rx.try_recv().is_err(),
            "20,000 chars must stay below the 20% budget ({threshold})"
        );

        let notified = AtomicBool::new(false);
        let above = vec![long_memory(&"y".repeat(23_000))];
        check_system_prompt_saturation(&facts, &above, 32_768, 20, &tx, &notified);

        let received = rx.try_recv().expect("Expected L1Saturated event");
        match received {
            ProactiveEvent::L1Saturated {
                total_chars,
                threshold: reported,
            } => {
                assert!(total_chars > reported);
                assert_eq!(reported, threshold);
            }
            other => panic!("Expected L1Saturated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_saturation_disabled_at_zero_budget() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let notified = AtomicBool::new(false);

        let facts = vec![long_fact(&"x".repeat(100_000))];
        let mems = vec![long_memory(&"y".repeat(100_000))];

        check_system_prompt_saturation(&facts, &mems, 32_768, 0, &tx, &notified);
        assert!(
            rx.try_recv().is_err(),
            "MEMORY_BUDGET_PCT=0 must disable the L1 saturation check"
        );
    }

    /// Verify the compare_exchange transition: false → true.
    #[test]
    fn test_atomic_bool_state_transition() {
        let notified = AtomicBool::new(false);

        // First check: false → true succeeds.
        assert!(
            notified
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        );
        assert!(notified.load(Ordering::SeqCst));

        // Second check: false → true fails because already true.
        assert!(
            notified
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        );
        assert!(notified.load(Ordering::SeqCst));
    }

    #[test]
    fn build_system_prompt_order_is_correct() {
        let base = "Eres un asistente.";
        let tools = "[TOOLS]";
        let agents = "[AGENTS]";
        let facts = vec![ProfileFact {
            key: "name".into(),
            value: "Daniel".into(),
            confidence: 0.9,
        }];
        let mems = vec![Memory {
            id: 1,
            content: "Recuerda el café".into(),
            category: "general".into(),
            source_session_id: None,
            created_at: "".into(),
            updated_at: "".into(),
        }];
        let corrections = vec![crate::profile::Correction {
            topic: "color".into(),
            correction_text: "azul".into(),
            confidence: 1.0,
        }];

        let prompt = build_system_prompt(
            base,
            "seneschal",
            &facts,
            &mems,
            agents,
            tools,
            &corrections,
            &PluginPromptSections::default(),
        );

        let pos_base = prompt.find(base).unwrap();
        let pos_tools = prompt.find(tools).unwrap();
        let pos_immutable = prompt.find("[IMMUTABLE RULES]").unwrap();
        let pos_profile = prompt.find("[USER PROFILE]").unwrap();
        let pos_memories = prompt.find("[MEMORIES]").unwrap();
        let pos_agents = prompt.find(agents).unwrap();

        assert!(
            pos_base < pos_tools
                && pos_tools < pos_immutable
                && pos_immutable < pos_profile
                && pos_profile < pos_memories
                && pos_memories < pos_agents,
            "Prompt sections must appear in the correct order"
        );
    }

    #[test]
    fn build_system_prompt_includes_corrections_when_present() {
        let corrections = vec![crate::profile::Correction {
            topic: "name".into(),
            correction_text: "Daniel".into(),
            confidence: 1.0,
        }];
        let prompt = build_system_prompt(
            "base",
            "seneschal",
            &[],
            &[],
            "",
            "",
            &corrections,
            &PluginPromptSections::default(),
        );
        assert!(prompt.contains("[IMMUTABLE RULES]"));
        assert!(prompt.contains("name -> Daniel"));
    }

    #[test]
    fn build_system_prompt_omits_corrections_when_empty() {
        let prompt = build_system_prompt(
            "base",
            "seneschal",
            &[],
            &[],
            "",
            "",
            &[],
            &PluginPromptSections::default(),
        );
        assert!(!prompt.contains("[IMMUTABLE RULES]"));
    }

    #[test]
    fn build_system_prompt_omits_profile_when_no_facts() {
        let prompt = build_system_prompt(
            "base",
            "seneschal",
            &[],
            &[],
            "",
            "",
            &[],
            &PluginPromptSections::default(),
        );
        assert!(!prompt.contains("[USER PROFILE]"));
    }

    #[test]
    fn build_system_prompt_omits_memories_when_empty() {
        let prompt = build_system_prompt(
            "base",
            "seneschal",
            &[],
            &[],
            "",
            "",
            &[],
            &PluginPromptSections::default(),
        );
        assert!(!prompt.contains("[MEMORIES]"));
    }

    #[test]
    fn build_system_prompt_replace_mode_replaces_base() {
        let sections = PluginPromptSections {
            replace: "REPLACEMENT_CONTENT".to_string(),
            prepend: String::new(),
            append: String::new(),
        };
        let prompt = build_system_prompt(
            "ORIGINAL_BASE",
            "seneschal",
            &[],
            &[],
            "",
            "",
            &[],
            &sections,
        );
        assert!(prompt.contains("REPLACEMENT_CONTENT"));
        assert!(!prompt.contains("ORIGINAL_BASE"));
    }

    #[test]
    fn build_system_prompt_append_mode_inserts_after_base() {
        let sections = PluginPromptSections {
            replace: String::new(),
            prepend: String::new(),
            append: "APPEND_SECTION".to_string(),
        };
        let prompt =
            build_system_prompt("BASE_PROMPT", "seneschal", &[], &[], "", "", &[], &sections);
        assert!(prompt.contains("BASE_PROMPT"));
        assert!(prompt.contains("APPEND_SECTION"));
        let pos_base = prompt.find("BASE_PROMPT").unwrap();
        let pos_append = prompt.find("APPEND_SECTION").unwrap();
        assert!(pos_base < pos_append);
    }

    #[test]
    fn build_system_prompt_prepend_mode_inserts_before_base() {
        let sections = PluginPromptSections {
            replace: String::new(),
            prepend: "PREPEND_SECTION".to_string(),
            append: String::new(),
        };
        let prompt =
            build_system_prompt("BASE_PROMPT", "seneschal", &[], &[], "", "", &[], &sections);
        assert!(prompt.contains("BASE_PROMPT"));
        assert!(prompt.contains("PREPEND_SECTION"));
        let pos_prepend = prompt.find("PREPEND_SECTION").unwrap();
        let pos_base = prompt.find("BASE_PROMPT").unwrap();
        assert!(pos_prepend < pos_base);
    }

    #[test]
    fn build_system_prompt_both_modes_ordered_correctly() {
        let sections = PluginPromptSections {
            replace: String::new(),
            prepend: "PREPEND".to_string(),
            append: "APPEND".to_string(),
        };
        let prompt = build_system_prompt("BASE", "seneschal", &[], &[], "", "", &[], &sections);
        let pos_prepend = prompt.find("PREPEND").unwrap();
        let pos_base = prompt.find("BASE").unwrap();
        let pos_append = prompt.find("APPEND").unwrap();
        assert!(pos_prepend < pos_base && pos_base < pos_append);
    }

    async fn wait_for(rx: &mut watch::Receiver<PipelineState>, target: &str) {
        let reached = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if rx.borrow().control_wire_state() == target {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "FSM did not reach `{target}` (now `{}`)",
            rx.borrow().control_wire_state()
        );
    }

    /// Announced consolidation must move the FSM `Idle → Paused{Consolidation}`
    /// and back to `Idle` when the cycle finishes.
    ///
    /// No network is exercised: a long system prompt trips
    /// `needs_consolidation` while `keep_turns` exceeds the message count, so
    /// section extraction and summarisation are both skipped.
    #[tokio::test]
    async fn announced_consolidation_pauses_then_resumes_idle() {
        let mut session = LlmSession::new(&"s".repeat(2000));
        for i in 0..2 {
            session.add_user_turn(&format!("Pregunta {i}"));
            session.add_assistant_turn(&format!("Respuesta {i}"));
        }

        let events = Arc::new(PipelineEvents::new());
        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let (transcript_tx, mut transcript_rx) = mpsc::channel::<PipelineFrame>(8);
        let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(8);

        let db_dir = tempfile::TempDir::new().unwrap();
        let db = Database::new(db_dir.path().join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let session_id = db.get_or_create_session().await.unwrap();
        let context = ContextFiles::new(db_dir.path());

        // Never called on this path; the type is required by the signature.
        let background_client: Arc<dyn LlmProvider> = Arc::new(crate::llm::OpenAiLlmProvider::new(
            "http://127.0.0.1:1",
            "unused",
            16,
            0.0,
        ));

        let handle = tokio::spawn(consolidation_task(
            Arc::clone(&events),
            Arc::new(state_tx),
            state_rx.clone(),
            transcript_tx,
            Arc::new(Mutex::new(session)),
            Arc::new(Mutex::new(PromptBuildState::Inactive)),
            background_client,
            db,
            context,
            session_id,
            10, // context_tokens — tiny → consolidation needed
            10, // keep_turns — ≥ messages → nothing summarised
            50, // threshold_pct
            20, // memory_budget_pct
            0,  // idle_consolidation_secs — announced path only
            50, // idle_min_context_pct
            "base".into(),
            None,
            "seneschal".into(),
            String::new(),
            String::new(),
            "es".into(),
            proactive_tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(seneschal_common::settings::HotSettings {
                language: "es".to_string(),
                wake_word: "seneschal".to_string(),
            })),
        ));

        let mut rx = state_rx;
        // Kick the post-turn consolidation cycle.
        events.llm_post_finished.notify_one();

        // The task announces, then waits for the second LLM-post-finished.
        let announced = tokio::time::timeout(Duration::from_secs(5), transcript_rx.recv())
            .await
            .expect("consolidation should emit a notification")
            .expect("transcript channel open");
        assert!(matches!(
            announced,
            PipelineFrame::SystemNotification { .. }
        ));
        events.llm_post_finished.notify_one();

        // Paused (busy, with reason) …
        wait_for(&mut rx, "paused").await;
        assert!(rx.borrow().is_busy(), "Paused must report busy");
        assert_eq!(rx.borrow().control_pause_reason(), Some("consolidation"));

        // … then back to Idle when the cycle completes.
        wait_for(&mut rx, "idle").await;
        assert!(!rx.borrow().is_busy());

        handle.abort();
    }

    /// Regression (issue #5): a multi-alias `WAKE_WORD` keeps the full list in
    /// `HotSettings` for gating and mode answers, but the prompt rebuilt by
    /// consolidation must still render a single identity — the primary alias.
    #[tokio::test]
    async fn consolidation_with_multi_alias_wake_word_keeps_primary_identity() {
        let mut session = LlmSession::new(&"s".repeat(2000));
        for i in 0..2 {
            session.add_user_turn(&format!("Pregunta {i}"));
            session.add_assistant_turn(&format!("Respuesta {i}"));
        }
        let session = Arc::new(Mutex::new(session));

        let events = Arc::new(PipelineEvents::new());
        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let (transcript_tx, mut transcript_rx) = mpsc::channel::<PipelineFrame>(8);
        let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(8);

        let db_dir = tempfile::TempDir::new().unwrap();
        let db = Database::new(db_dir.path().join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let session_id = db.get_or_create_session().await.unwrap();
        let context = ContextFiles::new(db_dir.path());

        // Never called on this path; the type is required by the signature.
        let background_client: Arc<dyn LlmProvider> = Arc::new(crate::llm::OpenAiLlmProvider::new(
            "http://127.0.0.1:1",
            "unused",
            16,
            0.0,
        ));

        let handle = tokio::spawn(consolidation_task(
            Arc::clone(&events),
            Arc::new(state_tx),
            state_rx.clone(),
            transcript_tx,
            Arc::clone(&session),
            Arc::new(Mutex::new(PromptBuildState::Inactive)),
            background_client,
            db,
            context,
            session_id,
            10, // context_tokens — tiny → consolidation needed
            10, // keep_turns — ≥ messages → nothing summarised
            50, // threshold_pct
            20, // memory_budget_pct
            0,  // idle_consolidation_secs — announced path only
            50, // idle_min_context_pct
            "base".into(),
            None,
            "seneschal".into(), // ignored: hot settings are authoritative
            String::new(),
            String::new(),
            "es".into(),
            proactive_tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(seneschal_common::settings::HotSettings {
                language: "es".to_string(),
                wake_word: "seneschal,senescal".to_string(),
            })),
        ));

        let mut rx = state_rx;
        // Kick the post-turn consolidation cycle.
        events.llm_post_finished.notify_one();

        // The task announces, then waits for the second LLM-post-finished.
        let announced = tokio::time::timeout(Duration::from_secs(5), transcript_rx.recv())
            .await
            .expect("consolidation should emit a notification")
            .expect("transcript channel open");
        assert!(matches!(
            announced,
            PipelineFrame::SystemNotification { .. }
        ));
        events.llm_post_finished.notify_one();

        wait_for(&mut rx, "paused").await;
        wait_for(&mut rx, "idle").await;

        let prompt = session.lock().unwrap().system_prompt().to_string();
        assert!(
            prompt.contains("Your name is seneschal."),
            "primary alias must survive consolidation: {prompt}"
        );
        assert!(
            !prompt.contains("seneschal,senescal"),
            "the raw alias list must never become the assistant identity: {prompt}"
        );

        handle.abort();
    }
}
