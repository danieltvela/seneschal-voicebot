//! Context provider for the native deep worker (concierge).
//!
//! Reuses the canonical personal-context files and the live voice session as
//! read-only snapshots. S-DREAM/consolidation remain the only writers; the
//! concierge never maintains a second memory store.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use seneschal_common::ContextFiles;
use seneschal_common::db::Memory;
use seneschal_core::llm::LlmSession;
use seneschal_core::memory::build_memory_context;
use seneschal_core::profile::{ProfileFact, build_corrections_context, build_profile_context};
use seneschal_worker::{TaskContextProvider, TaskContextSnapshot};
use tracing::warn;

/// Number of recent user/assistant messages included in each task snapshot.
const MAX_RECENT_MESSAGES: usize = 10;
/// Per-message character cap to keep the worker prompt bounded.
const MAX_MESSAGE_CHARS: usize = 2_000;

/// Reads the canonical context files and the live voice session at task start.
pub struct ConciergeContextProvider {
    context: ContextFiles,
    session: Arc<Mutex<LlmSession>>,
    language: String,
}

impl ConciergeContextProvider {
    pub fn new(
        context: ContextFiles,
        session: Arc<Mutex<LlmSession>>,
        language: impl Into<String>,
    ) -> Self {
        Self {
            context,
            session,
            language: language.into(),
        }
    }

    fn render_conversation(&self) -> String {
        let session = self.session.lock().unwrap();
        let mut parts = Vec::new();
        if let Some(summary) = session.summary_text()
            && !summary.trim().is_empty()
        {
            parts.push(format!("[Resumen de la conversación]\n{}", summary.trim()));
        }

        let recent: Vec<String> = session
            .messages
            .iter()
            .filter_map(|message| {
                let role = message["role"].as_str()?;
                if role != "user" && role != "assistant" {
                    return None;
                }
                let content = message["content"].as_str()?.trim();
                if content.is_empty() {
                    return None;
                }
                let clipped: String = content.chars().take(MAX_MESSAGE_CHARS).collect();
                Some(format!("{role}: {clipped}"))
            })
            .rev()
            .take(MAX_RECENT_MESSAGES)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        if !recent.is_empty() {
            parts.push(format!("[Turnos recientes]\n{}", recent.join("\n")));
        }
        parts.join("\n\n")
    }
}

#[async_trait]
impl TaskContextProvider for ConciergeContextProvider {
    async fn snapshot(&self, _task: &str) -> TaskContextSnapshot {
        let mut personal_sections = Vec::new();

        match self.context.load_user_profile().await {
            Ok(entries) => {
                let facts: Vec<ProfileFact> = entries
                    .into_iter()
                    .map(|(key, value, confidence)| ProfileFact {
                        key,
                        value,
                        confidence,
                    })
                    .collect();
                let rendered = build_profile_context(&facts);
                if !rendered.is_empty() {
                    personal_sections.push(rendered);
                }
            }
            Err(error) => {
                warn!(target: "deep_worker", "No se pudo cargar el perfil para el conserje: {error}")
            }
        }

        match self.context.load_immutable_rules().await {
            Ok(entries) => {
                let corrections: Vec<seneschal_core::profile::Correction> = entries
                    .into_iter()
                    .map(|(topic, correction_text, confidence)| {
                        seneschal_core::profile::Correction {
                            topic,
                            correction_text,
                            confidence,
                        }
                    })
                    .collect();
                let rendered = build_corrections_context(&corrections);
                if !rendered.is_empty() {
                    personal_sections.push(rendered);
                }
            }
            Err(error) => {
                warn!(target: "deep_worker", "No se pudieron cargar las reglas para el conserje: {error}")
            }
        }

        match self.context.load_active_memories().await {
            Ok(memories) => {
                let memories: Vec<Memory> = memories;
                let rendered = build_memory_context(&memories);
                if !rendered.is_empty() {
                    personal_sections.push(rendered);
                }
            }
            Err(error) => {
                warn!(target: "deep_worker", "No se pudieron cargar las memorias para el conserje: {error}")
            }
        }

        TaskContextSnapshot {
            personal_context: personal_sections.join("\n"),
            conversation_context: self.render_conversation(),
            language: Some(self.language.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn snapshot_includes_profile_memory_rules_and_recent_turns() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("USER_PROFILE.md"),
            "# User Profile\n\n## name\n<!-- confidence: 1.00 -->\nDaniel\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("INMUTABLE_RULES.md"),
            "# Immutable Rules\n\n## units\nUsa el sistema métrico.\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("MEMORIES.md"),
            "# Memories\n\n## Memory 1 — preference\nPrefiere respuestas concisas.\n",
        )
        .unwrap();
        let context = ContextFiles::new(dir.path());

        let mut session = LlmSession::new("voz");
        session.add_user_turn("¿Qué tengo en la agenda?");
        session.add_assistant_turn("Tienes una reunión.");
        let provider = ConciergeContextProvider::new(context, Arc::new(Mutex::new(session)), "es");

        let snapshot = provider.snapshot("consulta la agenda").await;
        assert!(snapshot.personal_context.contains("name: Daniel"));
        assert!(snapshot.personal_context.contains("sistema métrico"));
        assert!(snapshot.personal_context.contains("respuestas concisas"));
        assert!(
            snapshot
                .conversation_context
                .contains("¿Qué tengo en la agenda?")
        );
        assert!(snapshot.language.as_deref() == Some("es"));
    }
}
