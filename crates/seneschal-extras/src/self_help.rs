//! User-facing self-knowledge: curated guide plus effective runtime snapshot.
//!
//! The voice model and the concierge can call [`SelfHelpTool`] to answer
//! questions about Seneschal itself. The guide is embedded at compile time so
//! the binary never depends on the repository layout; the runtime snapshot is
//! refreshed by the binary when settings or plugins change.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use seneschal_common::settings::{ConfigFieldView, SettingOrigin, SettingTier};
use seneschal_common::tools::Tool;

use crate::device_controls::DeviceControlsSnapshot;

/// Maximum characters returned by one `read` action.
const MAX_READ_CHARS: usize = 12_000;

/// Short prompt rule injected into the concierge prompt.
pub const SELF_HELP_WORKER_GUIDANCE: &str = "\n\n## AYUDA Y CAPACIDADES\n\
     Usa `seneschal_help` cuando el usuario pregunte cómo usar, configurar o \
     diagnosticar Seneschal, o qué capacidades tiene ahora mismo. Usa \
     `seneschal_doctor` para un diagnóstico de solo lectura de configuración, \
     endpoints, modelos, audio e integraciones. Usa `seneschal_manage` para \
     preparar cambios con diff y aprobación externa; nunca apruebes tus propios \
     cambios. La guía y la instantánea del runtime son la fuente de verdad: no \
     inventes ajustes, comandos ni integraciones. Distingue entre «documentado», \
     «compilado», «configurado» y «operativo».\n";

/// One curated user-guide page.
#[derive(Debug, Clone, Copy)]
pub struct HelpTopic {
    pub id: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub keywords: &'static str,
    pub content: &'static str,
}

macro_rules! topic {
    ($id:literal, $title:literal, $summary:literal, $keywords:literal, $file:literal) => {
        HelpTopic {
            id: $id,
            title: $title,
            summary: $summary,
            keywords: $keywords,
            content: include_str!(concat!("../../../doc/user/", $file)),
        }
    };
}

/// Curated pages. Only user-facing documentation belongs here; developer
/// references and ADRs stay outside the model-facing index.
pub const HELP_TOPICS: &[HelpTopic] = &[
    topic!(
        "getting-started",
        "Arranque y primeros pasos",
        "Requisitos, comandos de arranque, configuración inicial y primeras comprobaciones.",
        "instalar arrancar ejecutar requisitos comandos desarrollo escritorio configuracion",
        "getting-started.md"
    ),
    topic!(
        "listening-modes",
        "Modos de escucha y turnos",
        "Modo activo, ambiente, palabra de activación, perfiles de turno, barge-in, ducking y espera silenciosa.",
        "modo activo ambiente wake word palabra activacion turno pausa barge-in interrumpir ducking parciales parakeet espera silenciosa gracia eot",
        "listening-modes.md"
    ),
    topic!(
        "voice-and-audio",
        "Voz y audio",
        "Micrófono, VAD, transcripción, proveedores TTS, volumen, botones del dispositivo de audio, captura local, evaluación de calidad EOT y diagnóstico de audio.",
        "microfono altavoz audio vad stt tts voz volumen dispositivo bluetooth botones boton control mute play pause next previous nextsong device_controls evdev udev avrcp hid latencia ganancia normalizacion pico ruido captura wav diagnostico eot evaluacion corpus wer cer calidad smart turn barge-in eco aec",
        "voice-and-audio.md"
    ),
    topic!(
        "models-and-providers",
        "Modelos y proveedores",
        "Endpoints y modelos de LLM, STT, TTS, modelos locales, gestor de modelos y concierge.",
        "llm stt tts modelo proveedor endpoint nemotron kokoro phonon whisper parakeet nemotron magpie neMo",
        "models-and-providers.md"
    ),
    topic!(
        "settings",
        "Configuración",
        "Archivo activo, precedencia, cambios en caliente frente a reinicio, secretos y Control.",
        "configuracion toml env variable precedencia settings hot restart secreto api key ajuste aplica",
        "settings.md"
    ),
    topic!(
        "memory-and-personalization",
        "Memoria y personalización",
        "Perfil, reglas inmutables, recuerdos, formato Markdown y consolidación.",
        "memoria perfil reglas recuerdos personalidad consolidacion seneschal.md user_profile aprobacion confirmacion auditoria revertir origen confianza",
        "memory-and-personalization.md"
    ),
    topic!(
        "tools-and-specialists",
        "Herramientas y especialistas",
        "Herramientas de voz, concierge, tareas profundas, estado durable de tareas tras reinicio, especialistas externos y skills actuales.",
        "herramienta tool especialista agente concierge deep worker run_deep_task list_tasks run_agent opencode hermes pi skills tarea delegada reinicio recuperar estado durable permiso aprobacion apple_events calendario recordatorios",
        "tools-and-specialists.md"
    ),
    topic!(
        "scheduling",
        "Temporizadores, recordatorios y notas",
        "Temporizadores, recordatorios, alarmas, recurrencia, DND/horas de silencio, reinicios y notas rápidas durables.",
        "temporizador timer recordatorio reminder alarma alarm recurrencia diario weekly semana horario silencio dnd no molestar nota nota rapida tarea quick note task programado scheduler",
        "scheduling.md"
    ),
    topic!(
        "presentation-board",
        "Tablero de presentación",
        "Visor web en directo de resultados del conserje, contenido enriquecido, acceso por token y seguridad.",
        "tablero presentacion dashboard visor navegador ipad sse present_content html markdown multimedia token presentacion",
        "presentation-board.md"
    ),
    topic!(
        "skills",
        "Skills nativas",
        "Formato SKILL.md, almacenamiento, índice progresivo, uso, aprobación y rollback.",
        "skill skills SKILL.md procedimiento indice progressive disclosure aprobar rollback",
        "skills.md"
    ),
    topic!(
        "integrations",
        "Integraciones",
        "MCP, plugins, agentes externos y Buzz (Nostr). Canales, permisos, identidad y limitaciones.",
        "mcp plugin integracion servidor agente externo acp herdr stdio http buzz nostr relay canal mensaje npub nsec",
        "integrations.md"
    ),
    topic!(
        "control-and-desktop",
        "Control API y escritorio",
        "Endpoints Control, app de escritorio, onboarding, modelos, audio y companion remoto.",
        "control api http sse escritorio desktop tauri onboarding remoto websocket revision aprobaciones tareas memoria",
        "control-and-desktop.md"
    ),
    topic!(
        "troubleshooting",
        "Diagnóstico",
        "Problemas frecuentes de audio, transcripción, latencia, ajustes, MCP, plugins y especialistas.",
        "problema error falla no responde diagnostico troubleshooting latencia audio",
        "troubleshooting.md"
    ),
];

/// Safe provider information. Credentials are represented only as a boolean.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderSnapshot {
    pub provider: String,
    pub model: String,
    pub endpoint: String,
    pub auth_configured: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentSnapshot {
    pub name: String,
    pub mode: String,
    pub description: String,
    pub available: bool,
}

/// Secret-free view of the configured Buzz integration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuzzSnapshot {
    /// Host-only relay endpoint (`safe_endpoint`).
    pub relay: String,
    /// Subscriptions actually started (channels + sender allowlist + concierge).
    pub inbound_active: bool,
    /// Send tool registered for the voice/concierge path.
    pub send_enabled: bool,
    /// Configured channel aliases with their permissions, never their UUIDs.
    pub channels: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpSnapshot {
    pub name: String,
    pub transport: String,
    pub timeout_secs: u64,
    pub tools: Vec<String>,
}

/// Secret-free view of the effective Presentation Board listener.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresentationSnapshot {
    pub host: String,
    pub port: u16,
    pub authenticated: bool,
    pub documents: usize,
    pub revision: u64,
}

/// Effective external-action permission policy (issue #60).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionPolicySnapshot {
    /// True when the shared action policy service is wired in this process.
    pub enabled: bool,
    /// Seconds a confirmation may wait before it is denied.
    pub approval_timeout_secs: u64,
    /// Origins treated as untrusted for derived writes.
    pub untrusted_origins: Vec<String>,
    /// True when applied memory mutations can be reverted from Control/desktop.
    pub memory_revert_available: bool,
}

/// Effective, secret-free view of the running installation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuntimeCapabilities {
    pub assistant_name: String,
    pub version: String,
    pub platform: String,
    /// Capability-aware onboarding preset ids valid for this build.
    pub onboarding_presets: Vec<String>,
    pub language: String,
    pub stt: ProviderSnapshot,
    pub llm: ProviderSnapshot,
    pub tts: ProviderSnapshot,
    pub turn_policy: String,
    pub interruption_mode: String,
    /// Effective conversational commit grace from the estimated speech end.
    pub turn_commit_grace_ms: u64,
    /// Maximum hold before committing a low-confidence final.
    pub turn_max_hold_ms: u64,
    /// Explicit activation gate for probability-driven audio EOT scoring.
    /// Without corpus evidence this stays false even if a model is configured.
    pub eot_activation_enabled: bool,
    /// True when a pinned EOT model path and SHA-256 are configured.
    pub eot_model_configured: bool,
    /// True when the active STT path emits live partials usable to classify
    /// interruption before the final (e.g. Parakeet with live enabled).
    pub partial_interruption: bool,
    /// True when the streaming cascade is allowed to prepare private
    /// speculative LLM/TTS work from stable partials.
    pub speculation_enabled: bool,
    /// True when TTS text is emitted at clause boundaries instead of waiting
    /// for a full sentence.
    pub clause_streaming_tts: bool,
    /// Backchannels/re-engage are disabled in the effective runtime.
    pub backchannels_enabled: bool,
    /// Local diagnostic audio/event capture is enabled by `VOICE_CAPTURE_DIR`.
    pub voice_capture_enabled: bool,
    /// Effective durable scheduler availability (issue #58).
    pub scheduler_enabled: bool,
    pub scheduler_timezone: String,
    pub scheduler_quiet_hours: String,
    pub scheduler_poll_ms: u64,
    /// Effective runtime state of standard device-control buttons (evdev).
    pub device_controls: DeviceControlsSnapshot,
    pub deep_worker: Option<ProviderSnapshot>,
    pub voice_tools: Vec<String>,
    pub worker_tools: Vec<String>,
    pub agents: Vec<AgentSnapshot>,
    pub plugins: Vec<String>,
    pub active_plugin: Option<String>,
    pub mcp_servers: Vec<McpSnapshot>,
    pub buzz: Option<BuzzSnapshot>,
    pub presentation: Option<PresentationSnapshot>,
    pub action_policy: ActionPolicySnapshot,
    pub control_enabled: bool,
    pub remote_enabled: bool,
    pub skills_native: bool,
    pub skills: Vec<String>,
    pub config_file: Option<String>,
    pub settings: Vec<ConfigFieldView>,
}

/// Tool exposed to the voice model and the concierge.
pub struct SelfHelpTool {
    capabilities: Arc<RwLock<RuntimeCapabilities>>,
}

impl SelfHelpTool {
    pub fn new(capabilities: Arc<RwLock<RuntimeCapabilities>>) -> Self {
        Self { capabilities }
    }
}

#[async_trait]
impl Tool for SelfHelpTool {
    fn name(&self) -> &str {
        "seneschal_help"
    }

    fn description(&self) -> &str {
        "Consulta la guía de usuario y el estado real de Seneschal. Úsala SIEMPRE que \
         el usuario pregunte cómo usar, configurar, cambiar o diagnosticar Seneschal, o \
         qué capacidades tiene. Acciones: search (query), read (topic), capabilities y \
         config (vista redactada de los ajustes permitidos). No inventes ajustes, \
         comandos ni integraciones; si la guía no lo cubre, dilo."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["search", "read", "capabilities", "config"],
                    "description": "search busca en la guía; read lee un tema; capabilities informa del estado efectivo del runtime; config muestra los ajustes permitidos con su origen."
                },
                "query": {
                    "type": "string",
                    "description": "Texto de búsqueda para action=search."
                },
                "topic": {
                    "type": "string",
                    "description": "Identificador exacto del tema para action=read (por ejemplo listening-modes)."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let parsed: serde_json::Value = match serde_json::from_str(args) {
            Ok(value) => value,
            Err(_) => {
                let query = args.trim();
                if query.is_empty() {
                    serde_json::json!({ "action": "capabilities" })
                } else {
                    serde_json::json!({ "action": "search", "query": query })
                }
            }
        };

        let action = parsed
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or("search");

        match action {
            "search" => {
                let query = parsed
                    .get("query")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let topics = search_topics(query);
                format_search(query, &topics)
            }
            "read" => {
                let topic = parsed
                    .get("topic")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match read_topic(topic) {
                    Some(topic) => format_read(topic),
                    None => format!(
                        "No existe el tema '{topic}'. Usa action=search para encontrar el identificador correcto."
                    ),
                }
            }
            "capabilities" => {
                let snapshot = self
                    .capabilities
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                format_capabilities(&snapshot)
            }
            "config" => {
                let snapshot = self
                    .capabilities
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                format_config(&snapshot)
            }
            other => {
                format!("Acción desconocida '{other}'. Usa search, read, capabilities o config.")
            }
        }
    }
}

/// Find the best topics for a free-text query.
pub fn search_topics(query: &str) -> Vec<&'static HelpTopic> {
    let tokens = query_tokens(query);
    if tokens.is_empty() {
        return HELP_TOPICS.iter().collect();
    }

    let normalized_query = normalize(query);
    let mut scored: Vec<(usize, &'static HelpTopic)> = HELP_TOPICS
        .iter()
        .map(|topic| (score_topic(topic, &tokens, &normalized_query), topic))
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|(score_a, topic_a), (score_b, topic_b)| {
        score_b
            .cmp(score_a)
            .then_with(|| topic_a.id.cmp(topic_b.id))
    });

    if scored.is_empty() {
        return HELP_TOPICS.iter().collect();
    }
    scored.into_iter().map(|(_, topic)| topic).collect()
}

/// Read a topic by its exact identifier. No filesystem access is involved.
pub fn read_topic(id: &str) -> Option<&'static HelpTopic> {
    HELP_TOPICS.iter().find(|topic| topic.id == id)
}

fn score_topic(topic: &HelpTopic, tokens: &[String], normalized_query: &str) -> usize {
    let title = normalize(topic.title);
    let summary = normalize(topic.summary);
    let keywords = normalize(topic.keywords);
    let content = normalize(topic.content);
    let id = normalize(topic.id);

    let mut score = 0;
    if !normalized_query.is_empty() && title.contains(normalized_query) {
        score += 8;
    }
    if !normalized_query.is_empty() && summary.contains(normalized_query) {
        score += 5;
    }
    for token in tokens {
        if keywords.split_whitespace().any(|word| word == token) {
            score += 4;
        }
        if id.split_whitespace().any(|word| word == token) {
            score += 3;
        }
        if title.split_whitespace().any(|word| word == token) {
            score += 3;
        }
        if summary.split_whitespace().any(|word| word == token) {
            score += 2;
        }
        if content.split_whitespace().any(|word| word == token) {
            score += 1;
        }
    }
    score
}

fn query_tokens(query: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "a", "al", "algo", "como", "con", "cómo", "de", "del", "el", "en", "es", "esta", "este",
        "hacer", "la", "las", "lo", "los", "me", "mi", "mí", "o", "para", "pero", "por", "que",
        "qué", "se", "sin", "su", "sus", "the", "to", "and", "or", "of", "in", "is", "how", "do",
        "does", "what", "where", "when", "why", "can", "i", "you", "my",
    ];
    normalize(query)
        .split_whitespace()
        .filter(|token| token.len() >= 2 && !STOPWORDS.contains(token))
        .map(str::to_string)
        .collect()
}

/// Lowercase, strip common Spanish accents and keep alphanumeric words.
fn normalize(text: &str) -> String {
    let folded: String = text
        .to_lowercase()
        .chars()
        .map(|character| match character {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            other => other,
        })
        .map(|character| {
            if character.is_alphanumeric() || character == '-' {
                character
            } else {
                ' '
            }
        })
        .collect();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_search(query: &str, topics: &[&HelpTopic]) -> String {
    let mut output = if query.trim().is_empty() {
        "Temas de la guía de usuario de Seneschal:\n".to_string()
    } else {
        format!("Resultados de la guía para «{}»:\n", query.trim())
    };
    for topic in topics.iter().take(5) {
        output.push_str(&format!(
            "- {} — {}: {}\n",
            topic.id, topic.title, topic.summary
        ));
    }
    output.push_str(
        "\nUsa action=read con el identificador del tema para leer el documento completo.",
    );
    output
}

fn format_read(topic: &HelpTopic) -> String {
    let content = truncate_chars(topic.content, MAX_READ_CHARS);
    format!(
        "[Guía de usuario: {}]\n\n{}",
        topic.title,
        content.trim_end()
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str("\n\n[Documento truncado]");
    truncated
}

/// Render the effective runtime snapshot for the model.
pub fn format_capabilities(capabilities: &RuntimeCapabilities) -> String {
    let mut output = String::from("[CAPACIDADES EFECTIVAS DE SENESCHAL]\n");
    output.push_str(&format!(
        "Identidad: {}\nIdioma: {}\nVersión: {} ({})\n",
        empty_as_dash(&capabilities.assistant_name),
        empty_as_dash(&capabilities.language),
        empty_as_dash(&capabilities.version),
        empty_as_dash(&capabilities.platform),
    ));
    output.push_str(&format!(
        "Presets de onboarding disponibles: {}\n",
        list_or_none(&capabilities.onboarding_presets)
    ));

    output.push_str(&format!(
        "\nLLM de voz: {}\n",
        format_provider(&capabilities.llm)
    ));
    output.push_str(&format!("STT: {}\n", format_provider(&capabilities.stt)));
    output.push_str(&format!("TTS: {}\n", format_provider(&capabilities.tts)));
    output.push_str(&format!(
        "Turnos: perfil={}; interrupción={}; parciales={}; especulación={}; tts_por_cláusulas={}; backchannels={}; gracia={}ms; max_hold={}ms; presupuesto=desde fin de habla\n",
        empty_as_dash(&capabilities.turn_policy),
        empty_as_dash(&capabilities.interruption_mode),
        enabled_label(capabilities.partial_interruption),
        enabled_label(capabilities.speculation_enabled),
        enabled_label(capabilities.clause_streaming_tts),
        enabled_label(capabilities.backchannels_enabled),
        capabilities.turn_commit_grace_ms,
        capabilities.turn_max_hold_ms,
    ));
    output.push_str(&format!(
        "EOT de audio (Smart Turn): activación={}; modelo_configurado={}; requiere evidencia de corpus (doc/voice-quality-evaluation.md) y EOT_ACTIVATION_ENABLED=1\n",
        enabled_label(capabilities.eot_activation_enabled),
        enabled_label(capabilities.eot_model_configured),
    ));
    output.push_str(&format!(
        "Captura local de diagnóstico: {} (mic.wav + agent.wav + events.jsonl; solo local)\n",
        enabled_label(capabilities.voice_capture_enabled),
    ));
    output.push_str(&format!(
        "Planificador durable: {}; zona={}; silencio={}; polling={}ms\n",
        enabled_label(capabilities.scheduler_enabled),
        empty_as_dash(&capabilities.scheduler_timezone),
        if capabilities.scheduler_quiet_hours.trim().is_empty() {
            "desactivado"
        } else {
            capabilities.scheduler_quiet_hours.as_str()
        },
        capabilities.scheduler_poll_ms,
    ));
    output.push_str(&format!(
        "Controles de dispositivo (evdev): {}; monitor={}; bindings={}; dispositivos={}\n",
        enabled_label(capabilities.device_controls.enabled),
        enabled_label(capabilities.device_controls.monitor_active),
        if capabilities.device_controls.bindings.is_empty() {
            "ninguno".to_string()
        } else {
            capabilities.device_controls.bindings.join(", ")
        },
        list_or_none(&capabilities.device_controls.devices),
    ));
    if let Some(error) = &capabilities.device_controls.error {
        output.push_str(&format!("  Aviso controles de dispositivo: {error}\n"));
    }

    match &capabilities.deep_worker {
        Some(worker) => {
            output.push_str(&format!(
                "Concierge: activado; {}\n",
                format_provider(worker)
            ));
        }
        None => output.push_str("Concierge: desactivado\n"),
    }

    output.push_str(&format!(
        "\nHerramientas de voz ({}): {}\n",
        capabilities.voice_tools.len(),
        list_or_none(&capabilities.voice_tools)
    ));
    if capabilities.deep_worker.is_some() {
        output.push_str(&format!(
            "Herramientas del concierge ({}): {}\n",
            capabilities.worker_tools.len(),
            list_or_none(&capabilities.worker_tools)
        ));
    }

    if capabilities.agents.is_empty() {
        output.push_str("Especialistas: ninguno registrado\n");
    } else {
        output.push_str(&format!("Especialistas ({}):\n", capabilities.agents.len()));
        for agent in &capabilities.agents {
            output.push_str(&format!(
                "- {} [{}]{}: {}\n",
                agent.name,
                empty_as_dash(&agent.mode),
                if agent.available {
                    ""
                } else {
                    " (no operativo en este entorno)"
                },
                empty_as_dash(&agent.description),
            ));
        }
    }

    match &capabilities.buzz {
        Some(buzz) => {
            output.push_str(&format!(
                "\nBuzz: configurado; relay={}; entrada={}; envío={}; canales: {}\n",
                empty_as_dash(&buzz.relay),
                if buzz.inbound_active {
                    "iniciada"
                } else {
                    "inactiva"
                },
                if buzz.send_enabled {
                    "habilitado"
                } else {
                    "deshabilitado"
                },
                list_or_none(&buzz.channels),
            ));
        }
        None => output.push_str("\nBuzz: desactivado\n"),
    }

    if capabilities.plugins.is_empty() {
        output.push_str("Plugins: ninguno disponible\n");
    } else {
        output.push_str(&format!(
            "Plugins disponibles: {}; activo: {}\n",
            capabilities.plugins.join(", "),
            capabilities
                .active_plugin
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or("ninguno"),
        ));
    }

    if capabilities.mcp_servers.is_empty() {
        output.push_str("MCP: ninguno configurado\n");
    } else {
        output.push_str("MCP configurados:\n");
        for server in &capabilities.mcp_servers {
            let tools = if server.tools.is_empty() {
                "sin herramientas registradas".to_string()
            } else {
                format!(
                    "{} herramienta(s): {}",
                    server.tools.len(),
                    server.tools.join(", ")
                )
            };
            output.push_str(&format!(
                "- {} ({}; timeout {}s; {})\n",
                server.name, server.transport, server.timeout_secs, tools
            ));
        }
    }

    match &capabilities.presentation {
        Some(board) => {
            let host = if board.host.contains(':') {
                format!("[{}]", board.host)
            } else {
                board.host.clone()
            };
            output.push_str(&format!(
                "\nTablero de presentación: activado; http://{host}:{}/presentation/; autenticación={}; {} documento(s); revisión {}\n",
                board.port,
                enabled_label(board.authenticated),
                board.documents,
                board.revision,
            ));
        }
        None => output.push_str("\nTablero de presentación: desactivado\n"),
    }

    output.push_str(&format!(
        "Política de acciones externas: {}; confirmación obligatoria para memoria, calendario/recordatorios, comunicación externa y acciones destructivas; timeout={}s (deniega por defecto); contenido no confiable={}; reversión de memoria={}\n",
        enabled_label(capabilities.action_policy.enabled),
        capabilities.action_policy.approval_timeout_secs,
        if capabilities.action_policy.untrusted_origins.is_empty() {
            "ninguno".to_string()
        } else {
            capabilities.action_policy.untrusted_origins.join(", ")
        },
        if capabilities.action_policy.memory_revert_available {
            "disponible"
        } else {
            "no disponible"
        },
    ));

    output.push_str(&format!(
        "Control API: {} (autenticación de token obligatoria en todas las rutas)\n\
         Remote WebSocket: {} (autenticación de token obligatoria en el handshake)\n\
         Skills nativas: {}\n\
         Configuración inspeccionable: {} campo(s) (action=config)\n",
        enabled_label(capabilities.control_enabled),
        enabled_label(capabilities.remote_enabled),
        if capabilities.skills_native {
            "disponibles"
        } else {
            "no disponibles en esta versión"
        },
        capabilities.settings.len(),
    ));
    if capabilities.skills_native {
        output.push_str(&format!(
            "Skills nativas ({}): {}\n",
            capabilities.skills.len(),
            list_or_none(&capabilities.skills)
        ));
    }
    output.push_str(
        "\nNota: una función documentada puede no estar compilada o configurada. \
         Esta instantánea describe lo que el proceso tiene registrado ahora mismo; \
         no muestra credenciales.",
    );
    output
}

/// Render the allow-listed effective settings and their origin.
pub fn format_config(capabilities: &RuntimeCapabilities) -> String {
    let mut output = String::from("[CONFIGURACIÓN EFECTIVA PERMITIDA]\n");
    output.push_str(&format!(
        "Archivo: {}\nCampos: {}\n",
        capabilities.config_file.as_deref().unwrap_or("-"),
        capabilities.settings.len()
    ));
    for field in &capabilities.settings {
        output.push_str(&format!(
            "- {}.{} = {} ({}; {}; {})\n",
            field.category,
            field.key,
            render_setting_value(&field.value),
            origin_label(field.origin),
            tier_label(field.tier),
            if field.editable {
                "editable"
            } else {
                "bloqueado por entorno"
            },
        ));
    }
    output.push_str(
        "\nSolo se muestran campos del allowlist de Settings. Las credenciales no se \
         incluyen. Un valor bloqueado por entorno no puede cambiarse desde la aplicación.",
    );
    output
}

fn render_setting_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "-".to_string(),
        serde_json::Value::String(text) if text.is_empty() => "(vacío)".to_string(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn origin_label(origin: SettingOrigin) -> &'static str {
    match origin {
        SettingOrigin::Default => "default",
        SettingOrigin::File => "file",
        SettingOrigin::Environment => "environment",
    }
}

fn tier_label(tier: SettingTier) -> &'static str {
    match tier {
        SettingTier::Hot => "hot",
        SettingTier::Restart => "restart",
    }
}

/// Reduce an endpoint to scheme + authority, dropping userinfo, path and query.
pub fn safe_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, trimmed),
    };
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    match scheme {
        Some(scheme) => format!("{scheme}://{host}"),
        None => host.to_string(),
    }
}

fn format_provider(provider: &ProviderSnapshot) -> String {
    let mut parts = vec![empty_as_dash(&provider.provider).to_string()];
    if !provider.model.trim().is_empty() {
        parts.push(format!("modelo={}", provider.model.trim()));
    }
    if !provider.endpoint.trim().is_empty() {
        parts.push(format!("endpoint={}", provider.endpoint.trim()));
    }
    parts.push(format!(
        "credencial={}",
        if provider.auth_configured {
            "configurada"
        } else {
            "no configurada"
        }
    ));
    parts.join(", ")
}

fn enabled_label(enabled: bool) -> &'static str {
    if enabled { "activada" } else { "desactivada" }
}

fn empty_as_dash(value: &str) -> &str {
    if value.trim().is_empty() { "-" } else { value }
}

fn list_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "ninguna".to_string()
    } else {
        values.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_capabilities() -> RuntimeCapabilities {
        RuntimeCapabilities {
            assistant_name: "seneschal".into(),
            version: "0.1.0".into(),
            platform: "linux x86_64".into(),
            onboarding_presets: vec!["linux-local".into(), "byo-endpoint".into()],
            language: "es".into(),
            stt: ProviderSnapshot {
                provider: "nemotron".into(),
                model: "nemotron-3.5".into(),
                endpoint: "http://127.0.0.1:8026".into(),
                auth_configured: true,
            },
            llm: ProviderSnapshot {
                provider: "openai-compatible".into(),
                model: "qwen3".into(),
                endpoint: "http://127.0.0.1:8000".into(),
                auth_configured: true,
            },
            tts: ProviderSnapshot {
                provider: "kokoro".into(),
                model: "af_heart".into(),
                endpoint: String::new(),
                auth_configured: false,
            },
            turn_policy: "conversation".into(),
            interruption_mode: "adaptive".into(),
            turn_commit_grace_ms: 2_000,
            turn_max_hold_ms: 3_500,
            eot_activation_enabled: false,
            eot_model_configured: false,
            partial_interruption: true,
            speculation_enabled: true,
            clause_streaming_tts: true,
            backchannels_enabled: false,
            voice_capture_enabled: false,
            scheduler_enabled: true,
            scheduler_timezone: "UTC".into(),
            scheduler_quiet_hours: "22:00-07:00".into(),
            scheduler_poll_ms: 500,
            device_controls: DeviceControlsSnapshot {
                enabled: true,
                monitor_active: true,
                devices: vec!["Plantronics Poly BT700 (mic_mute, play_pause)".into()],
                bindings: vec!["mic_mute=toggle_input_mute".into()],
                error: None,
            },
            deep_worker: None,
            voice_tools: vec!["current_time".into(), "seneschal_help".into()],
            worker_tools: vec![],
            agents: vec![AgentSnapshot {
                name: "opencode".into(),
                mode: "acp".into(),
                description: "Ingeniería de software".into(),
                available: true,
            }],
            plugins: vec!["focus".into()],
            active_plugin: Some("focus".into()),
            mcp_servers: vec![McpSnapshot {
                name: "apple".into(),
                transport: "stdio".into(),
                timeout_secs: 30,
                tools: vec!["reminders".into()],
            }],
            buzz: None,
            presentation: None,
            action_policy: ActionPolicySnapshot {
                enabled: true,
                approval_timeout_secs: 120,
                untrusted_origins: vec!["web".into(), "file".into(), "buzz".into()],
                memory_revert_available: true,
            },
            control_enabled: true,
            remote_enabled: false,
            skills_native: true,
            skills: vec!["pdf-tools".into()],
            config_file: Some("/tmp/seneschal.pro.toml".into()),
            settings: vec![ConfigFieldView {
                key: "llm_model",
                label: "LLM model",
                category: "llm",
                value: serde_json::json!("qwen3"),
                origin: SettingOrigin::File,
                tier: SettingTier::Restart,
                editable: true,
            }],
        }
    }

    #[test]
    fn every_topic_has_metadata_and_content() {
        for topic in HELP_TOPICS {
            assert!(!topic.id.is_empty(), "topic id is empty");
            assert!(!topic.title.is_empty(), "{} has no title", topic.id);
            assert!(!topic.summary.is_empty(), "{} has no summary", topic.id);
            assert!(!topic.keywords.is_empty(), "{} has no keywords", topic.id);
            assert!(
                topic.content.len() > 200,
                "{} content is too small",
                topic.id
            );
            assert!(
                topic.content.starts_with('#'),
                "{} does not look like Markdown",
                topic.id
            );
        }
    }

    #[test]
    fn topic_ids_are_unique() {
        let mut ids = std::collections::HashSet::new();
        for topic in HELP_TOPICS {
            assert!(ids.insert(topic.id), "duplicate topic id: {}", topic.id);
        }
    }

    #[test]
    fn search_finds_voice_and_settings_topics() {
        let voice = search_topics("cómo cambio la voz y el volumen");
        assert_eq!(voice[0].id, "voice-and-audio");

        let settings = search_topics("por qué un ajuste no se aplica");
        assert_eq!(settings[0].id, "settings");

        let specialists = search_topics("qué especialistas tengo");
        assert_eq!(specialists[0].id, "tools-and-specialists");
    }

    #[test]
    fn empty_search_lists_all_topics() {
        let topics = search_topics("");
        assert_eq!(topics.len(), HELP_TOPICS.len());
    }

    #[test]
    fn read_topic_only_accepts_known_ids() {
        assert!(read_topic("settings").is_some());
        assert!(read_topic("../SENESCHAL.md").is_none());
        assert!(read_topic("unknown").is_none());
    }

    #[test]
    fn capabilities_render_effective_device_controls_state() {
        let mut capabilities = sample_capabilities();
        let rendered = format_capabilities(&capabilities);
        assert!(rendered.contains("Controles de dispositivo (evdev): activada; monitor=activada"));
        assert!(rendered.contains("mic_mute=toggle_input_mute"));
        assert!(rendered.contains("Plantronics Poly BT700"));

        capabilities.device_controls.monitor_active = false;
        capabilities.device_controls.error = Some("Sin permiso para leer /dev/input/event1".into());
        let rendered = format_capabilities(&capabilities);
        assert!(rendered.contains("monitor=desactivada"));
        assert!(rendered.contains("Aviso controles de dispositivo: Sin permiso"));
    }

    #[test]
    fn capabilities_render_eot_activation_and_model_status() {
        let mut capabilities = sample_capabilities();
        let rendered = format_capabilities(&capabilities);
        assert!(rendered.contains(
            "EOT de audio (Smart Turn): activación=desactivada; modelo_configurado=desactivada"
        ));
        capabilities.eot_activation_enabled = true;
        capabilities.eot_model_configured = true;
        let rendered = format_capabilities(&capabilities);
        assert!(rendered.contains("activación=activada; modelo_configurado=activada"));
    }

    #[test]
    fn capabilities_never_render_credential_values() {
        let mut capabilities = sample_capabilities();
        capabilities.llm.auth_configured = true;
        let rendered = format_capabilities(&capabilities);
        assert!(rendered.contains("credencial=configurada"));
        assert!(!rendered.contains("sk-"));
        assert!(!rendered.contains("secret"));
    }

    #[test]
    fn capabilities_show_configured_mcp_and_agents() {
        let rendered = format_capabilities(&sample_capabilities());
        assert!(rendered.contains("opencode [acp]"));
        assert!(rendered.contains("apple (stdio; timeout 30s"));
        assert!(rendered.contains("Plugins disponibles: focus; activo: focus"));
        assert!(rendered.contains("Skills nativas (1): pdf-tools"));
        assert!(rendered.contains("Tablero de presentación: desactivado"));
        assert!(rendered.contains("Presets de onboarding disponibles: linux-local, byo-endpoint"));
    }

    #[test]
    fn capabilities_render_action_policy_and_review_surfaces() {
        let rendered = format_capabilities(&sample_capabilities());
        assert!(rendered.contains("Política de acciones externas: activada"));
        assert!(rendered.contains("timeout=120s (deniega por defecto)"));
        assert!(rendered.contains("web, file, buzz"));
        assert!(rendered.contains("reversión de memoria=disponible"));
    }

    #[test]
    fn capabilities_show_presentation_board_without_credentials() {
        let mut capabilities = sample_capabilities();
        capabilities.presentation = Some(PresentationSnapshot {
            host: "127.0.0.1".into(),
            port: 9005,
            authenticated: true,
            documents: 3,
            revision: 7,
        });
        let rendered = format_capabilities(&capabilities);
        assert!(rendered.contains("http://127.0.0.1:9005/presentation/"));
        assert!(rendered.contains("autenticación=activada"));
        assert!(rendered.contains("3 documento(s)"));
        assert!(rendered.contains("revisión 7"));
    }

    #[test]
    fn read_is_truncated_at_the_character_limit() {
        let long = "a".repeat(MAX_READ_CHARS + 10);
        let truncated = truncate_chars(&long, MAX_READ_CHARS);
        assert!(truncated.ends_with("[Documento truncado]"));
        assert!(truncated.chars().count() <= MAX_READ_CHARS + 25);
    }

    #[tokio::test]
    async fn tool_search_read_and_capabilities_work() {
        let capabilities = Arc::new(RwLock::new(sample_capabilities()));
        let tool = SelfHelpTool::new(capabilities);

        let search = tool
            .run(r#"{"action":"search","query":"palabra de activación"}"#)
            .await;
        assert!(search.contains("listening-modes"));

        let read = tool
            .run(r#"{"action":"read","topic":"listening-modes"}"#)
            .await;
        assert!(read.contains("Modos de escucha y turnos"));

        let status = tool.run(r#"{"action":"capabilities"}"#).await;
        assert!(status.contains("CAPACIDADES EFECTIVAS"));

        let config = tool.run(r#"{"action":"config"}"#).await;
        assert!(config.contains("CONFIGURACIÓN EFECTIVA"));
        assert!(config.contains("llm.llm_model = qwen3 (file; restart; editable)"));
    }

    #[tokio::test]
    async fn plain_text_is_treated_as_search() {
        let capabilities = Arc::new(RwLock::new(sample_capabilities()));
        let tool = SelfHelpTool::new(capabilities);
        let result = tool.run("cómo cambio la voz").await;
        assert!(result.contains("voice-and-audio"));
    }
}
