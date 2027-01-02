use anyhow::{Context, Result};
use serde::Deserialize;
use std::env;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tracing::{info, warn};

use crate::context_files::SYSTEM_PROMPT_FILE;
use crate::device_controls::DeviceControlBindings;

/// Embedded neutral default configuration. `seneschal.pro.toml` and
/// `seneschal.dev.toml` in the repository are copies of this neutral default so
/// a fresh checkout never embeds private author settings.
const DEFAULT_CONFIG_TOML: &str = include_str!("../../../seneschal.default.toml");

// ── Shared config sub-structs (moved from agents::config and mcp::config) ──────

/// Merge one optional env var into a string field, leaving it untouched when
/// the variable is unset.
fn merge_env_string(field: &mut String, var: &str) {
    if let Ok(v) = env::var(var) {
        *field = v;
    }
}

/// First present environment variable from a preference-ordered list.
fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| env::var(name).ok())
}

fn parse_csv_env(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// Agent configuration loaded from TOML.
#[derive(Debug, Clone, Deserialize)]
pub struct AgentTomlConfig {
    pub name: String,
    pub mode: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub acp_command: Option<String>,
    #[serde(default)]
    pub remote_url: String,
    #[serde(default)]
    pub remote_dir: String,
    #[serde(default)]
    pub remote_session_path: String,
    #[serde(default)]
    pub remote_message_path: String,
    #[serde(default)]
    pub remote_event_path: String,
    #[serde(default)]
    pub remote_api_key: String,
    #[serde(default)]
    pub when_to_use: String,
    #[serde(default, alias = "instructions")]
    pub prompt: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub task_description: String,
}

/// MCP server configuration loaded from TOML.
#[derive(Debug, Clone, Deserialize)]
pub struct McpServerTomlConfig {
    pub name: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default = "default_mcp_tool_timeout")]
    pub tool_timeout_secs: u64,
}

fn default_mcp_tool_timeout() -> u64 {
    30
}

/// One Buzz channel the assistant may read and/or write.
///
/// `id` is the Buzz channel UUID used in NIP-29 `h` tags and relay filters.
/// `alias` is the stable, human-facing name the voice model and the user use.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BuzzChannelConfig {
    pub id: String,
    pub alias: String,
    #[serde(default)]
    pub subscribe: bool,
    #[serde(default)]
    pub send: bool,
}

fn default_buzz_catch_up_secs() -> u64 {
    900
}

fn default_buzz_max_concurrency() -> usize {
    1
}

fn default_buzz_rate_per_minute() -> usize {
    6
}

/// Active Seneschal runtime environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeneschalEnv {
    #[default]
    Pro,
    Dev,
}

impl SeneschalEnv {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pro => "pro",
            Self::Dev => "dev",
        }
    }

    pub fn from_env_var() -> Self {
        match env::var("SENECHAL_ENV") {
            Ok(v) => v.parse().unwrap_or_else(|e| {
                warn!(
                    "Invalid SENECHAL_ENV value '{}': {}; defaulting to pro",
                    v, e
                );
                Self::Pro
            }),
            Err(_) => Self::Pro,
        }
    }
}

impl std::str::FromStr for SeneschalEnv {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "pro" | "production" => Ok(Self::Pro),
            "dev" | "development" => Ok(Self::Dev),
            _ => Err(format!(
                "Invalid SeneschalEnv: {s}. Expected 'pro' or 'dev'"
            )),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct Config {
    // ── Audio input ──────────────────────────────────────────────────────────
    /// Microphone sample rate (default 16000 — required by Silero VAD)
    pub sample_rate: u32,
    pub channels: u16,
    pub chunk_ms: u32,
    pub audio_input_device: Option<String>,
    pub audio_output_device: Option<String>,
    /// Master playback volume for TTS/fillers, `0.0`–`1.0`
    /// (AUDIO_OUTPUT_VOLUME, default 1.0).
    #[serde(default = "default_output_volume")]
    pub output_volume: f32,
    pub list_devices: bool,
    pub list_voices: bool,
    pub device_monitor_enabled: bool,
    pub device_monitor_poll_secs: u64,
    /// Listen for standard HID/AVRCP audio-control buttons through Linux
    /// evdev (DEVICE_CONTROLS_ENABLED, default true). Restart-only, non-secret.
    #[serde(default = "default_device_controls_enabled")]
    pub device_controls_enabled: bool,
    /// Comma-separated substrings matched against evdev device name/phys.
    /// Empty = auto-detect audio HID/AVRCP devices.
    /// (DEVICE_CONTROLS_DEVICE_FILTER)
    #[serde(default)]
    pub device_controls_device_filter: String,
    /// Button → Seneschal action map (DEVICE_CONTROLS_BINDINGS overrides).
    #[serde(default)]
    pub device_controls_bindings: DeviceControlBindings,

    // ── VAD ───────────────────────────────────────────────────────────────────
    /// Milliseconds of continuous silence before SpeechEnd fires.
    /// Lower = faster response; higher = fewer false cuts mid-sentence.
    /// With STT_PROVIDER=speech this also controls the short-utterance silence window:
    /// unconfirmed speech followed by this much silence is still fed to STT.
    pub vad_silence_ms: u32,
    /// Speech probability threshold to start a segment (silence -> speech).
    pub vad_start_threshold: f32,
    /// Speech probability threshold to keep a segment open (speech -> silence below this).
    pub vad_end_threshold: f32,
    /// Path to Silero VAD model file (.bin) used by whisper-cpp-plus
    pub vad_model: String,
    /// Minimum speech probes required before VAD *commits* to full STT:
    /// N speech probes within a sliding window of N+1 probes (one natural
    /// inter-word gap is tolerated; an isolated burst — cough/click — fails
    /// to confirm). SpeechStart (barge-in / LISTENING) fires at commit or on
    /// the short-utterance finalize; coughs/noise are rejected by NoSpeechGate.
    /// Default: 2 (≈400–600 ms at the default 200 ms probe).
    pub vad_confirm_probes: usize,
    /// VAD probe window in ms (VAD_PROBE_MS). Default: 200 — 100 ms windows
    /// make Silero's probability oscillate (calibration audit
    /// `vad_probe_calibration`), which breaks the confirm chain and closes
    /// segments on mid-sentence dips.
    #[serde(default = "default_vad_probe_ms")]
    pub vad_probe_ms: usize,
    /// Real-audio pre-roll prepended to confirmed segments, in ms
    /// (VAD_PREROLL_MS). Default: 300 — keeps the utterance onset that the
    /// VAD threshold crossed late (contract P4).
    #[serde(default = "default_vad_preroll_ms")]
    pub vad_preroll_ms: usize,
    /// Grace period after the silence timeout during which resumed speech
    /// cancels the closure, in ms (VAD_POST_ROLL_MS). Default: 200 — uniform
    /// for whisper/parakeet/openai; avoids premature closes on soft tails.
    #[serde(default = "default_vad_post_roll_ms")]
    pub vad_post_roll_ms: usize,
    /// Live transcription while the user speaks (STT_LIVE_ENABLED, default
    /// true): partial decodes run during the open segment; the segment close
    /// reuses a decode that already covered all speech (contract P3/P4).
    #[serde(default = "default_stt_live_enabled")]
    pub stt_live_enabled: bool,
    /// Minimum new speech audio (ms) between live partial decodes
    /// (STT_LIVE_INTERVAL_MS). Default: 300, matching the 200–300 ms streaming
    /// cadence recommended for interactive voice agents.
    #[serde(default = "default_stt_live_interval_ms")]
    pub stt_live_interval_ms: u64,
    /// Consume the Nemotron service's realtime WebSocket partials
    /// (STT_REALTIME_PARTIALS, default true). Best-effort: a server without
    /// realtime streaming (or SALM) disables the side channel and keeps the
    /// authoritative REST final.
    #[serde(default = "default_stt_realtime_partials")]
    pub stt_realtime_partials: bool,
    /// Cap on the audio length per live partial decode (STT_LIVE_WINDOW_MS);
    /// longer segments decode their tail. Default: 15000.
    #[serde(default = "default_stt_live_window_ms")]
    pub stt_live_window_ms: u64,

    // ── Turn-taking / end-of-turn ────────────────────────────────────────────
    /// Conversational turn policy (TURN_POLICY):
    /// `legacy` dispatches every acoustic segment immediately; `command`
    /// applies a short commit grace; `conversation` allows thinking pauses;
    /// `dictation` waits for long monologue pauses.
    #[serde(default = "default_turn_policy")]
    pub turn_policy: String,
    /// Time to wait after an `EndOfTurn` final before committing, in ms
    /// (TURN_COMMIT_GRACE_MS). A renewed onset within this window merges the
    /// new segment into the same logical turn instead of dispatching.
    #[serde(default = "default_turn_commit_grace_ms")]
    pub turn_commit_grace_ms: u64,
    /// Maximum time to hold a turn open after the latched final, in ms
    /// (TURN_MAX_HOLD_MS). The turn is dispatched when this expires even if
    /// the EOT model still considers it unfinished.
    #[serde(default = "default_turn_max_hold_ms")]
    pub turn_max_hold_ms: u64,
    /// Hold duration for explicit "let me think" phrases, in ms
    /// (TURN_EXPLICIT_WAIT_MS).
    #[serde(default = "default_turn_explicit_wait_ms")]
    pub turn_explicit_wait_ms: u64,
    /// EOT probability at or above which the final is treated as complete
    /// (TURN_EOT_P_HIGH). Used only when the audio EOT scorer is loaded; a
    /// high score still waits for the commit grace, never bypassing it.
    #[serde(default = "default_turn_eot_p_high")]
    pub turn_eot_p_high: f32,
    /// EOT probability at or below which the final is treated as unfinished
    /// (TURN_EOT_P_LOW).
    #[serde(default = "default_turn_eot_p_low")]
    pub turn_eot_p_low: f32,
    /// Private speculative LLM/TTS preparation while the user finishes a turn
    /// (SPECULATION_ENABLED, default true). Speculative output is never played,
    /// persisted, or sent to tools until the authoritative final lexically
    /// matches the stable partial prefix.
    #[serde(default = "default_speculation_enabled")]
    pub speculation_enabled: bool,
    /// Minimum stable partial words before speculation starts
    /// (SPECULATION_MIN_WORDS, default 2).
    #[serde(default = "default_speculation_min_words")]
    pub speculation_min_words: usize,
    /// Partial-stability pause before speculation starts
    /// (SPECULATION_STALL_MS, default 450 ms, in the 200–500 ms endpointing
    /// window used by real-time voice agents).
    #[serde(default = "default_speculation_stall_ms")]
    pub speculation_stall_ms: u64,
    /// Wall-clock budget for one private speculative LLM request
    /// (SPECULATION_TIMEOUT_MS, default 3000 ms).
    #[serde(default = "default_speculation_timeout_ms")]
    pub speculation_timeout_ms: u64,
    /// Pre-synthesize the first TTS clause of a promoted speculative answer
    /// (SPECULATION_PRE_SYNTH, default true).
    #[serde(default = "default_speculation_pre_synth")]
    pub speculation_pre_synth: bool,
    /// Pinned Smart Turn v3.2 ONNX artifact (EOT_MODEL_PATH). Empty disables
    /// the audio EOT scorer and leaves the policy purely timing-based.
    #[serde(default)]
    pub eot_model_path: Option<String>,
    /// Lower-case hex SHA-256 of the pinned Smart Turn artifact
    /// (EOT_MODEL_SHA256). Required when `eot_model_path` is set.
    #[serde(default)]
    pub eot_model_sha256: Option<String>,
    /// Explicit activation gate for probability-driven EOT scoring
    /// (EOT_ACTIVATION_ENABLED, default false). The Smart Turn scorer is never
    /// loaded unless this is true *and* the pinned model path+SHA are set.
    /// Activation requires corpus evidence (see `doc/voice-quality-evaluation.md`);
    /// without it the runtime stays on the timing-only/legacy path.
    #[serde(default = "default_eot_activation_enabled")]
    pub eot_activation_enabled: bool,
    /// Listener fillers/re-engage are deprecated and disabled. Kept only so
    /// old config files remain parseable and observable.
    /// Soft listener signal while a logical turn is held (TURN_BACKCHANNEL_MS).
    /// 0 disables it.
    #[serde(default = "default_turn_backchannel_ms")]
    pub turn_backchannel_ms: u64,
    /// Deprecated master switch for the short backchannel phrase; ignored.
    #[serde(default = "default_backchannel_enabled")]
    pub backchannel_enabled: bool,
    /// Short phrase played as a listener signal ("Mmm.").
    #[serde(default = "default_backchannel_phrase")]
    pub backchannel_phrase: String,
    /// Re-engage the user after the max hold expires (TURN_REENGAGE_ENABLED).
    #[serde(default = "default_turn_reengage_enabled")]
    pub turn_reengage_enabled: bool,
    /// Extra hold granted after the re-engage phrase (TURN_REENGAGE_HOLD_MS).
    #[serde(default = "default_turn_reengage_hold_ms")]
    pub turn_reengage_hold_ms: u64,
    /// Short phrase played when re-engaging ("¿Quieres continuar?").
    #[serde(default = "default_reengage_phrase")]
    pub reengage_phrase: String,
    /// Interruption handling: `vad` cancels on every acoustic onset;
    /// `adaptive` ducks playback at onset and uses live partials to cancel
    /// only on real content (`sí`/`no` are turns; neutral fillers are not).
    #[serde(default = "default_interruption_mode")]
    pub interruption_mode: String,
    /// Deprecated: no timeout-based cancellation is used.
    #[serde(default = "default_interruption_min_ms")]
    pub interruption_min_ms: u64,
    /// Deprecated: in-session pause EMA is disabled.
    #[serde(default = "default_turn_adaptive_enabled")]
    pub turn_adaptive_enabled: bool,
    /// EMA coefficient for the observed pause (higher = stickier history).
    #[serde(default = "default_turn_adaptive_alpha")]
    pub turn_adaptive_alpha: f32,
    /// Safety margin added to the learned pause before using it as grace.
    #[serde(default = "default_turn_adaptive_margin_ms")]
    pub turn_adaptive_margin_ms: u64,
    /// Deprecated: speech-end anchoring is always active.
    /// Overlap the ASR decode with the high-confidence commit budget.
    #[serde(default = "default_turn_overlap_asr_grace")]
    pub turn_overlap_asr_grace: bool,

    // ── Language ─────────────────────────────────────────────────────────────
    /// "es" (default) or "en"
    pub language: String,

    // ── STT ──────────────────────────────────────────────────────────────────
    /// STT backend selector. `nemotron` uses the queue-backed REST runtime in
    /// `crates/asr`; `whisper`/`parakeet`/`speech`/`openai` select the legacy
    /// providers retained in `seneschal-core`.
    pub stt_provider: String,
    /// Language hint for STT. "auto" (default) enables auto-detection (whisper
    /// large-v3-turbo) so code-switched phrases (ES with EN terms) transcribe
    /// correctly; a concrete code ("es", "en", "es-ES") pins the language.
    /// Independent from `language`, which drives i18n + agent prompts.
    #[serde(default = "default_stt_language")]
    pub stt_language: String,
    /// Path to whisper.cpp GGML model file (.bin)
    pub whisper_model: String,
    /// Path to Parakeet model directory (required when STT_PROVIDER=parakeet).
    pub parakeet_model_dir: Option<String>,
    /// Remote STT base URL (runtime Nemotron provider). The queue-backed
    /// runtime sends `POST {stt_url}/v1/audio/transcriptions` once per locally
    /// segmented utterance.
    #[serde(default = "default_stt_url")]
    pub stt_url: String,
    /// Bearer token sent as `Authorization: Bearer <key>`. Empty = no auth.
    #[serde(default)]
    pub stt_api_key: String,
    /// Model name sent in the remote transcription `model` field.
    #[serde(default = "default_stt_model")]
    pub stt_model: String,
    /// Per-request timeout (ms) for a remote transcription (issue #17).
    #[serde(default = "default_stt_timeout_ms")]
    pub stt_timeout_ms: u64,
    /// Optional cap on the trailing silence kept in a Nemotron REST upload
    /// (`STT_UPLOAD_MAX_TAIL_MS`). `None` uploads the complete segment.
    #[serde(default)]
    pub stt_upload_max_tail_ms: Option<u64>,

    // ── GPU assignment (issue #14: multi-GPU hosts) ──────────────────────────
    /// Master switch for automatic per-model GPU assignment (GPU_AUTO, default
    /// true). When enabled, each local model (VAD, Parakeet, Kokoro) is
    /// assigned round-robin to the GPUs with the most free VRAM. Per-model
    /// overrides win. Whisper follows whisper.cpp's default device (GPU 0).
    #[serde(default = "default_gpu_auto")]
    pub gpu_auto: bool,
    /// Force the Silero VAD device: "0", "1", ... or "cpu" (VAD_GPU).
    #[serde(default)]
    pub vad_gpu: Option<String>,
    /// Force the Parakeet ONNX device (PARAKEET_GPU).
    #[serde(default)]
    pub parakeet_gpu: Option<String>,
    /// Force the Kokoro ONNX TTS device (TTS_GPU).
    #[serde(default)]
    pub tts_gpu: Option<String>,
    /// NoSpeechGate: no_speech_prob threshold (default 0.6).
    /// Above this + low logprob → reject. (STT_NO_SPEECH_THRESHOLD)
    pub stt_no_speech_threshold: f32,
    /// NoSpeechGate: avg_logprob threshold (default -1.0).
    /// Below this + high no_speech → reject. (STT_LOGPROB_THRESHOLD)
    pub stt_logprob_threshold: f32,
    /// NoSpeechGate: compression_ratio threshold (default 2.4).
    /// Above this → gibberish → reject. (STT_COMPRESSION_THRESHOLD)
    pub stt_compression_threshold: f32,

    // ── LLM ──────────────────────────────────────────────────────────────────
    /// LLM backend provider: "openai" (default).
    pub llm_provider: String,
    /// LLM server base URL (OpenAI-compatible, default http://127.0.0.1:8000 for mlx-lm)
    pub llm_url: String,
    /// API key sent as `Authorization: Bearer <key>`. Empty = no auth header.
    pub llm_api_key: String,
    /// Model name sent in the `model` field of API requests
    pub llm_model: String,
    /// Max tokens per voice response
    pub llm_max_tokens: u32,
    /// Max output tokens for background JSON extractions (profile facts,
    /// memories) and summaries. Independent of the voice response budget.
    /// (LLM_EXTRACTION_MAX_TOKENS, default 2048)
    #[serde(default = "default_extraction_max_tokens")]
    pub llm_extraction_max_tokens: u32,
    pub llm_system_prompt: String,
    pub llm_temperature: f32,
    /// Sampling top-p (LLM_TOP_P, default 0.95)
    pub llm_top_p: f32,
    /// Sampling top-k (LLM_TOP_K, default 20)
    pub llm_top_k: i32,
    /// Sampling min-p (LLM_MIN_P, default 0.0)
    pub llm_min_p: f32,
    /// Presence penalty (LLM_PRESENCE_PENALTY, default 0.0)
    pub llm_presence_penalty: f32,
    /// Repetition penalty (LLM_REPETITION_PENALTY, default 1.0)
    pub llm_repetition_penalty: f32,
    /// Enable Qwen3 thinking mode on the main LLM (LLM_THINKING, default false).
    /// When true, `chat_template_kwargs: {"enable_thinking": true}` is sent and
    /// `<think>…</think>` blocks are stripped from the output.
    pub llm_thinking: bool,
    /// Cómo se pide el thinking al servidor de voz (LLM_THINKING_STYLE):
    /// "auto" (default; heurística por nombre de modelo) | "kwargs"
    /// (chat_template_kwargs; vLLM/SGLang/llama.cpp) | "effort"
    /// (reasoning_effort; o-series/gpt-5) | "ollama" (think:true|false) |
    /// "none" (el servidor manda; thinking inline en content).
    #[serde(default = "default_thinking_style")]
    pub llm_thinking_style: String,
    /// Enviar el flag de thinking junto a `tools` en las peticiones de voz
    /// (LLM_THINKING_WITH_TOOLS; default false). Necesario para forzar el
    /// thinking OFF en servidores cuyo default es thinking activado (SGLang,
    /// vLLM con reasoning parser). PELIGROSO con cuantizaciones mlx-community
    /// (conflicto Jinja kwargs+tools): alli debe quedar false.
    #[serde(default)]
    pub llm_thinking_with_tools: bool,
    // ── Intent Classifier (cascada C01) ───────────────────────────────
    /// Keywords (CSV) that mark a request as COMPLEX.
    /// Empty → use DEFAULT_COMPLEX_KEYWORDS from the classifier module.
    pub llm_complex_keywords: Vec<String>,
    /// Umbral de confianza [0.0,1.0]: si un nivel baja de éste, la cascada continúa.
    pub classifier_confidence_threshold: f32,
    /// Activar Niveles 2/3 (embeddings) — requiere feature `classifier-embedding`.
    pub classifier_enable_embedding: bool,
    /// Ruta al modelo de embeddings ONNX (dir o .onnx). Vacío → skip Nivel 2.
    pub classifier_model_path: String,
    /// Ruta al fichero JSON con centroides de referencia por categoría.
    pub classifier_centroids_path: String,
    /// Ruta al fichero JSON con pesos de la regresión logística (Nivel 3).
    pub classifier_weights_path: String,
    /// Activar Nivel 4 (SLM fallback). Si false, la cascada termina en último nivel.
    pub classifier_enable_fallback: bool,
    /// URL base del segundo endpoint LLM (SLM en vLLM) para el fallback.
    pub classifier_fallback_url: String,
    /// Modelo del SLM fallback (campo `model` del payload).
    pub classifier_fallback_model: String,
    /// API key del SLM fallback (Bearer; vacío = sin auth).
    pub classifier_fallback_api_key: String,
    /// Timeout en ms del fallback SLM.
    pub classifier_fallback_timeout_ms: u64,

    // ── Deep Worker (LLM secundario nativo, issue #236) ──────────────────────
    /// Activar el deep worker: subagente pesado nativo con LLM secundario propio.
    /// Cuando está activo, la tool `run_deep_task` del modelo de voz delega el
    /// trabajo pesado y el pool de tools MCP/agentes se carga en el worker.
    /// (DEEP_WORKER_ENABLED, default false — rollout sin regresión).
    pub deep_worker_enabled: bool,
    /// URL base del endpoint propio del deep worker (OpenAI-compatible).
    /// En tesla: vLLM con reasoning-parser, p. ej. "http://127.0.0.1:8006".
    pub deep_worker_url: String,
    /// Modelo del deep worker (p. ej. un modelo denso con thinking).
    pub deep_worker_model: String,
    /// API key del deep worker (Bearer; vacío = sin auth).
    pub deep_worker_api_key: String,
    /// Activar thinking en las llamadas del deep worker.
    pub deep_worker_thinking: bool,
    /// Cómo convive el thinking con las tools:
    /// - "external" (default): paso 1 one-shot SIN tools con thinking → plan;
    ///   paso 2 loop de tools SIN thinking siguiendo el plan. Dos inferencias,
    ///   cero riesgo de conflicto Jinja (rodea la restricción de client.rs).
    /// - "inline": envía `chat_template_kwargs` junto a tools. SOLO backends
    ///   verificados (vLLM con --enable-reasoning --reasoning-parser).
    pub deep_worker_thinking_mode: String,
    /// Cómo se pide el thinking al endpoint del worker (mismos valores que
    /// llm_thinking_style). DEEP_WORKER_THINKING_STYLE.
    #[serde(default = "default_thinking_style")]
    pub deep_worker_thinking_style: String,
    /// Max tokens por respuesta del deep worker.
    pub deep_worker_max_tokens: u32,
    /// System prompt propio del deep worker (independiente del de voz).
    pub deep_worker_system_prompt: String,
    /// Sampling del deep worker (valores independientes del bloque principal).
    pub deep_worker_temperature: f32,
    pub deep_worker_top_p: f32,
    pub deep_worker_top_k: i32,
    pub deep_worker_min_p: f32,
    pub deep_worker_presence_penalty: f32,
    pub deep_worker_repetition_penalty: f32,
    /// Iteraciones máximas del loop de tool-calling del worker (default 10).
    pub deep_worker_max_iterations: u32,
    /// Timeout duro (ms) de una tarea completa del worker (default 300000).
    pub deep_worker_timeout_ms: u64,
    /// Cuando true, la visión (EYES) se resuelve contra el endpoint del worker
    /// en vez de contra el modelo de voz (arregla la deuda vision_client).
    /// Requiere un modelo multimodal en el endpoint del worker.
    pub deep_worker_vision_enabled: bool,

    // ── Buzz (relay Nostr NIP-29/NIP-42) ─────────────────────────────────────
    /// Activa la integración con Buzz. Requiere relay, identidad y al menos
    /// un canal con `subscribe` o `send`. (BUZZ_ENABLED, restart-only)
    pub buzz_enabled: bool,
    /// URL WebSocket del relay Buzz (p. ej. wss://buzz.example.com).
    pub buzz_relay_url: String,
    /// Nombre de la variable de entorno que contiene la clave privada Nostr.
    /// La clave nunca se guarda en el TOML ni se expone en logs o estado.
    pub buzz_private_key_env: String,
    /// Permite `ws://` sin TLS solo para desarrollo local explícito.
    #[serde(default)]
    pub buzz_allow_insecure_ws: bool,
    /// Pubkeys (npub o hex) que pueden dirigir tareas al conserje desde Buzz.
    /// La pertenencia al canal no autoriza por sí sola.
    #[serde(default)]
    pub buzz_allowed_senders: Vec<String>,
    /// Canales configurados en TOML. `BUZZ_CHANNELS` en el entorno los sustituye.
    #[serde(default)]
    pub buzz_channels: Vec<BuzzChannelConfig>,
    /// Ventana máxima de recuperación de mensajes perdidos tras reconectar.
    #[serde(default = "default_buzz_catch_up_secs")]
    pub buzz_catch_up_max_age_secs: u64,
    /// Máximo de tareas externas de Buzz ejecutándose a la vez en el conserje.
    #[serde(default = "default_buzz_max_concurrency")]
    pub buzz_max_inbound_concurrency: usize,
    /// Límite de mensajes entrantes por remitente y minuto.
    #[serde(default = "default_buzz_rate_per_minute")]
    pub buzz_rate_limit_per_minute: usize,

    // ── TTS ──────────────────────────────────────────────────────────────────
    /// TTS backend: "avspeech" (default on macOS, native AVSpeechSynthesizer,
    /// --features avspeech), "kokoro" (default elsewhere, --features kokoro),
    /// "phonon" (Phonon 40m CPU, --features phonon; installer Linux default) or
    /// "openai" (OpenAI-compatible service, --features openai-tts).
    #[serde(default = "default_tts_provider")]
    pub tts_provider: String,
    /// AVSpeechSynthesizer voice display name (AVSPEECH_VOICE, default "Jorge (Enhanced)").
    pub avspeech_voice: String,
    /// AVSpeechSynthesizer normalized speech rate 0.0–1.0 (AVSPEECH_RATE, default 0.55).
    /// AVSpeechUtteranceDefaultSpeechRate (0.5) ≈ 180 wpm; 0.55 ≈ 215 wpm.
    pub avspeech_rate: f32,
    /// Path to kokoro-v1.0.onnx model file (KOKORO_MODEL)
    pub kokoro_model: String,
    /// Path to voices-v1.0.bin embeddings file (KOKORO_VOICES)
    pub kokoro_voices: String,
    /// Kokoro voice style name, e.g. "af_bella" or "es_*" (KOKORO_VOICE)
    pub kokoro_voice: String,
    /// BCP-47 language code for espeak-ng, e.g. "en-us" or "es" (KOKORO_LANGUAGE)
    pub kokoro_language: String,
    /// Default Kokoro speech speed (KOKORO_SPEED, default 1.3).
    pub kokoro_speed: f32,

    // ── TTS: Phonon 40m (native CPU runtime) ────────────────────────────────
    /// Local Phonon checkpoint directory (PHONON_MODEL_DIR). The directory must
    /// contain config.json, tokenizer.json and model.q8.gguf.
    #[serde(default = "default_phonon_model_dir")]
    pub phonon_model_dir: String,
    /// Optional JSONL voice catalog (PHONON_VOICE_CATALOG). Empty uses only the
    /// voices bundled with the checkpoint. Catalog rows whose files are missing
    /// are ignored, so a shared multi-language catalog can coexist with a
    /// Spanish-only voice pack.
    #[serde(default)]
    pub phonon_voice_catalog: String,
    /// Text-normalization language for Phonon (PHONON_LANGUAGE, default "es").
    /// Must be one of the spoken languages of the active checkpoint.
    #[serde(default = "default_phonon_language")]
    pub phonon_language: String,
    /// Phonon voice name (PHONON_VOICE, default "default"). Changing it applies
    /// to the next synthesized sentence without restarting.
    #[serde(default = "default_phonon_voice")]
    pub phonon_voice: String,

    // ── TTS: OpenAI-compatible speech API (issue #16) ───────────────────────
    /// Base URL of the OpenAI-compatible speech service (OPENAI_TTS_URL,
    /// default "http://localhost:8025"). Only used when `tts_provider = "openai"`.
    #[serde(default = "default_openai_tts_url")]
    pub openai_tts_url: String,
    /// Preset voice name (OPENAI_TTS_VOICE, default "vivian"). Discover the full
    /// list with `--list-voices` or `GET /v1/audio/voices`.
    #[serde(default = "default_openai_tts_voice")]
    pub openai_tts_voice: String,
    /// Language hint sent as `language` (OPENAI_TTS_LANGUAGE, default "auto").
    /// "auto" (case-insensitive) is sent as the literal `"Auto"` so the model
    /// adapts per utterance (ES/EN code-switching). Never pin a single
    /// language unless the user explicitly wants to.
    #[serde(default = "default_openai_tts_language")]
    pub openai_tts_language: String,
    /// Natural-language style/emotion instruction applied to every synthesis
    /// request (OPENAI_TTS_INSTRUCTIONS, default ""). Empty = omitted.
    #[serde(default)]
    pub openai_tts_instructions: String,
    /// Speech speed (OPENAI_TTS_SPEED, default 0.0 = service default). Sent as
    /// `speed` only when > 0.
    #[serde(default)]
    pub openai_tts_speed: f32,
    /// PCM sample rate in Hz (OPENAI_TTS_SAMPLE_RATE, default 24000). Sent as
    /// `sample_rate` and reported to the pipeline. Set 22050 for NVIDIA
    /// MagpieTTS/NanoCodec served by NeMo-Speech.cpp (issue #20); 0 lets the
    /// service choose and assumes the 24000 default.
    #[serde(default = "default_openai_tts_sample_rate")]
    pub openai_tts_sample_rate: u32,
    /// Warm up the service at startup with a throwaway request
    /// (OPENAI_TTS_WARMUP, default false). The first request after container
    /// start takes ~90 s; warming up avoids that latency on the first turn.
    #[serde(default)]
    pub openai_tts_warmup: bool,
    /// HTTP timeout for a synthesis request in milliseconds
    /// (OPENAI_TTS_TIMEOUT_MS, default 120000) — must cover the ~90 s warmup.
    #[serde(default = "default_openai_tts_timeout_ms")]
    pub openai_tts_timeout_ms: u64,

    // ── Context consolidation ────────────────────────────────────────────────
    /// Approximate context window of the LLM model in tokens.
    /// Context consolidation triggers when the prompt exceeds the configured
    /// threshold percentage of this limit.
    pub llm_context_tokens: usize,
    /// Number of most-recent (role, content) turns to keep verbatim after consolidation.
    pub llm_summary_keep_turns: usize,
    /// Percentage of the context window that triggers consolidation (default 80).
    pub llm_consolidation_threshold_pct: usize,
    /// Seconds of user inactivity after which a silent consolidation is triggered
    /// (if context needs it). 0 = disabled. Default: 900 (15 minutes).
    pub llm_idle_consolidation_secs: u64,
    /// Minimum context fill percentage required for an idle-triggered consolidation to run.
    /// If the current context is below this threshold, idle consolidation is skipped.
    /// Default: 20. Set to 0 to disable the minimum check.
    pub llm_idle_min_context_pct: usize,
    /// Percentage of the context window reserved for `[USER PROFILE]` + `[MEMORIES]`.
    /// The L1 saturation check compares the rendered block against this budget.
    /// 0 disables the L1 saturation check. Default: 20.
    pub memory_budget_pct: usize,
    /// Maximum number of messages loaded from the DB on startup (0 = unlimited).
    /// Older messages beyond this count are skipped — the session summary covers them.
    /// Default: 0. Recommended: 40–60 to prevent restart compaction. (LLM_HISTORY_LOAD_LIMIT)
    pub llm_history_load_limit: usize,

    // ── Agent delegation ──────────────────────────────────────────────────────
    /// CLI command used to invoke the agent (e.g. "hermes chat"). May include arguments.
    /// None = agent tools disabled. Used in "cli" mode only.
    pub agent_command: Option<String>,
    /// Hard timeout in seconds for synchronous agent calls (AGENT_TIMEOUT_SECS).
    pub agent_timeout_secs: u64,
    /// Agent communication mode: "cli" (default, fire-and-forget subprocess) or
    /// "acp" (persistent ACP JSON-RPC stdio process with bidirectional communication).
    pub agent_mode: String,
    /// Command to start the ACP process (AGENT_ACP_COMMAND, default "hermes acp").
    /// Only used when agent_mode = "acp".
    pub agent_acp_command: String,
    /// When true, periodically ping the ACP process to keep it alive.
    /// Default: true when AGENT_ACP_WARMUP=1, otherwise false.
    pub agent_acp_keepalive_enabled: bool,
    /// Seconds between keep-alive pings (AGENT_ACP_KEEPALIVE_INTERVAL_SECS, default 300).
    pub agent_acp_keepalive_interval_secs: u64,
    /// Seconds to wait for warmup response before giving up (AGENT_ACP_WARMUP_TIMEOUT_SECS, default 10).
    pub agent_acp_warmup_timeout_secs: u64,
    /// Initial backoff in seconds after an ACP restart (AGENT_ACP_RESTART_BACKOFF_SECS, default 2).
    pub agent_acp_restart_backoff_secs: u64,
    /// Maximum backoff cap in seconds (AGENT_ACP_RESTART_MAX_BACKOFF_SECS, default 60).
    pub agent_acp_restart_max_backoff_secs: u64,

    /// Permission mode for backend agent `session/request_permission` requests.
    /// "ask" (default) — speak the question and let the user answer via the
    /// `respond_agent_permission` LLM tool.
    /// "full" — auto-approve every permission (trusted projects only).
    /// Env var: SENESCHAL_PERMISSION_MODE.
    pub permission_mode: String,

    // ── Visible agent sessions (PTY) ──────────────────────────────────────────
    /// Directory for visible session log files (SENECHAL_SESSION_DIR, default "/tmp/seneschal_sessions").
    pub session_dir: String,
    /// Enable visible agent mode (VISIBLE_AGENT_ENABLED, default false).
    /// When true, agents with mode="visible" are accepted.
    pub visible_agent_enabled: bool,

    // ── Agent delegation (TOML array) ────────────────────────────────────────
    /// External agents defined in `[[agents]]` TOML array.
    /// Loaded by `AgentRegistry::from_config_and_env()` when no env vars are set.
    #[serde(default)]
    pub agents: Vec<AgentTomlConfig>,

    // ── MCP servers (TOML array) ─────────────────────────────────────────────
    /// MCP servers defined in `[[mcp_servers]]` TOML array.
    /// Loaded by `McpRegistry::from_config_and_env()` when no env vars are set.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerTomlConfig>,

    // ── Inference daemon ──────────────────────────────────────────────────────
    /// Enable the background "is there anything worth saying?" loop.
    pub daemon_enabled: bool,
    /// Seconds between daemon checks (DAEMON_INTERVAL_SECS, default 300).
    pub daemon_interval_secs: u64,

    // ── EYES (visual awareness) ───────────────────────────────────────────────
    /// Seconds between screen-capture checks for EYES (EYES_INTERVAL_SECS).
    /// 0 = disabled (default).
    pub eyes_interval_secs: u64,

    // ── Shell tool ────────────────────────────────────────────────────────────
    /// Enable the `run_shell` tool (SHELL_ENABLED=1). Off by default.
    pub shell_enabled: bool,
    /// Hard timeout per shell command in seconds (SHELL_TIMEOUT_SECS).
    pub shell_timeout_secs: u64,

    // ── Web Search (Native API providers) ─────────────────────────────────────
    /// Brave public search scraper enabled (BRAVE_PUBLIC_SEARCH, default true).
    /// Free keyless last resort for `quick_search` (public search.brave.com
    /// endpoint, ~1 req/s). Native API keys (Tavily/Exa) and SearXNG take
    /// priority when configured; this only serves when none are.
    pub brave_public_search_enabled: bool,
    /// Tavily Search API key (TAVILY_API_KEY). When set, enables the
    /// `quick_search` tool with Tavily backend (fast path, preferred).
    pub tavily_api_key: Option<String>,
    /// Max tokens for Tavily's AI-generated answer (TAVILY_MAX_TOKENS, default 512).
    /// Set to 0 to disable the AI-generated answer and return raw results only.
    pub tavily_max_tokens: usize,
    /// Exa API key (EXA_API_KEY). When set, enables `quick_search` with Exa
    /// backend. Only used when TAVILY_API_KEY is not set.
    pub exa_api_key: Option<String>,

    // ── Web Search (SearXNG fallback) ─────────────────────────────────────────
    /// Base URL of the SearXNG instance (SEARXNG_URL). Used as fallback when
    /// no native API key (TAVILY_API_KEY / EXA_API_KEY) is configured.
    pub searxng_url: Option<String>,
    /// Bearer token for SearXNG authentication (SEARXNG_SECRET).
    pub searxng_secret: String,
    /// Enable the web_search tool (WEB_SEARCH_ENABLED, default true).
    /// Set to 0 to disable without removing SEARXNG_URL.
    pub web_search_enabled: bool,

    // ── Speaker verification ──────────────────────────────────────────────────
    /// Enable/disable speaker verification at runtime (SPEAKER_ENABLED, default true).
    /// Set to false to skip model loading and the 50-200ms latency penalty per utterance.
    #[serde(default = "default_speaker_enabled")]
    pub speaker_enabled: bool,
    /// Path to sherpa-onnx speaker embedding ONNX model (SPEAKER_MODEL).
    /// None = auto-detect from models/speaker_embedding.onnx; disabled if absent.
    pub speaker_model: Option<String>,
    /// Path where the enrolled speaker embedding is persisted (SPEAKER_ENROLLMENT_PATH).
    pub speaker_enrollment_path: String,
    /// Cosine similarity threshold [0..1] (SPEAKER_SIMILARITY_MIN, default 0.45).
    pub speaker_similarity_min: f32,

    // ── Conversation mode (ambient state machine) ─────────────────────────────
    /// Wake word(s) that trigger a response in Ambient mode (WAKE_WORD,
    /// default "seneschal"). May hold a comma-separated list (issue #228),
    /// e.g. "seneschal,senescal". Every entry is matched as a case-insensitive
    /// substring against the STT transcript; the first entry is the bot's
    /// primary name, used in the LLM system prompt.
    pub wake_word: String,
    /// Seconds of inactivity in Active mode before auto-switching to Ambient
    /// (AMBIENT_CLEAR_SECS, default 300). `0` disables the inactivity path;
    /// the separate non-user-speaker trigger is unaffected.
    pub ambient_clear_secs: u64,
    /// Consecutive non-enrolled-speaker VAD segments before auto-switching to
    /// Ambient mode (SPEAKER_AMBIENT_TRIGGER, default 3). Only applies when
    /// speaker verification is enabled.
    pub speaker_ambient_trigger: u8,

    // ── Ambient context buffer ────────────────────────────────────────────────
    /// Maximum number of speaker profiles to auto-enroll (SPEAKER_MAX_PROFILES, default 5).
    /// The first enrolled speaker is always the "main user" (id=0).
    pub speaker_max_profiles: u8,
    /// Rolling window duration for the ambient context buffer in minutes
    /// (AMBIENT_BUFFER_MINUTES, default 3).
    pub ambient_buffer_minutes: u64,
    /// Maximum number of utterances to keep in the ambient context buffer
    /// (AMBIENT_BUFFER_MAX_ENTRIES, default 30).
    pub ambient_buffer_max_entries: usize,

    // ── Remote device (WebSocket) ──────────────────────────────────────────────
    /// WebSocket server port. None = disabled (WS_PORT).
    pub ws_port: Option<u16>,
    /// Bind address for the remote WebSocket server (WS_HOST). Defaults to
    /// loopback; a non-loopback bind is an explicit exposure choice.
    #[serde(default = "default_loopback_host")]
    pub ws_host: String,
    /// Token required for the remote WebSocket handshake (WS_ACCESS_TOKEN).
    /// Secret: never exposed through Settings or capability snapshots.
    #[serde(default)]
    pub ws_access_token: String,
    /// Additional allowed Host header values for the remote WebSocket server.
    #[serde(default)]
    pub ws_allowed_hosts: Vec<String>,
    /// Additional allowed Origin header values for the remote WebSocket server.
    #[serde(default)]
    pub ws_allowed_origins: Vec<String>,
    /// Maximum WebSocket frame size in bytes (WS_MAX_FRAME_BYTES, default 64 KiB).
    #[serde(default = "default_ws_max_frame_bytes")]
    pub ws_max_frame_bytes: usize,
    /// Maximum WebSocket message size in bytes (WS_MAX_MESSAGE_BYTES, default 64 KiB).
    #[serde(default = "default_ws_max_message_bytes")]
    pub ws_max_message_bytes: usize,
    /// Seconds a WebSocket client has to authenticate before being closed
    /// (WS_PREAUTH_TIMEOUT_SECS, default 10).
    #[serde(default = "default_ws_preauth_timeout_secs")]
    pub ws_preauth_timeout_secs: u64,

    // ── Control API (HTTP + SSE) ──────────────────────────────────────────────
    /// HTTP control/SSE API port. None = disabled (CONTROL_PORT).
    pub control_port: Option<u16>,
    /// Bind address for the Control API (CONTROL_HOST). Defaults to loopback.
    #[serde(default = "default_loopback_host")]
    pub control_host: String,
    /// Bearer token required by every Control route (CONTROL_ACCESS_TOKEN).
    /// Secret: never exposed through Settings or capability snapshots.
    #[serde(default)]
    pub control_access_token: String,
    /// Additional allowed Host header values for the Control API.
    #[serde(default)]
    pub control_allowed_hosts: Vec<String>,
    /// Additional allowed Origin header values for the Control API.
    #[serde(default)]
    pub control_allowed_origins: Vec<String>,

    // ── Presentation Board (issue #47) ────────────────────────────────────────
    /// Dedicated read-only HTTP/SSE board port. None = disabled
    /// (PRESENTATION_PORT). Independent from `control_port`.
    #[serde(default)]
    pub presentation_port: Option<u16>,
    /// Bind address for the board. Defaults to loopback (PRESENTATION_HOST).
    #[serde(default = "default_presentation_host")]
    pub presentation_host: String,
    /// Access token required by browser sessions (PRESENTATION_ACCESS_TOKEN).
    /// Secret: never exposed through Settings or capability snapshots.
    #[serde(default)]
    pub presentation_access_token: String,

    // ── Self-managed LLM process ──────────────────────────────────────────────
    /// When true, seneschal launches and supervises the LLM server process.
    /// Requires LLM_COMMAND to be set. (LLM_SELF_MANAGED, default false)
    #[serde(default)]
    pub llm_self_managed: bool,
    /// Full shell command to launch the LLM server (LLM_COMMAND).
    /// Required when LLM_SELF_MANAGED=1.
    /// Example: `mlx_lm.server --model google/gemma-4-26b-a4b --host 0.0.0.0 --port 8080 --max-tokens 32768`
    pub llm_command: Option<String>,

    // ── Persistence ───────────────────────────────────────────────────────────
    pub db_path: String,

    // ── Cold Path Memory (S-DREAM) ─────────────────────────────────────────────
    /// Interval in seconds between S-DREAM consolidation cycles.
    /// 0 = disabled. Default: 3600 (1 hour). (S_DREAM_INTERVAL_SECS)
    pub s_dream_interval_secs: u64,
    /// Whether S-DREAM should trigger consolidation when the user is idle.
    /// Default: true. (S_DREAM_ON_IDLE)
    pub s_dream_on_idle: bool,
    /// Seconds of user inactivity before idle consolidation triggers.
    /// Default: 600 (10 minutes). (S_DREAM_IDLE_THRESHOLD_SECS)
    pub s_dream_idle_threshold_secs: u64,
    /// Scheduled hour (0-23) for daily consolidation.
    /// None = no scheduled consolidation. Default: Some(3) (3 AM).
    /// (S_DREAM_SCHEDULED_HOUR)
    pub s_dream_scheduled_hour: Option<u8>,
    /// Minimum number of L2 messages before consolidation triggers.
    /// Default: 50. (S_DREAM_L2_MIN_MESSAGES)
    pub s_dream_l2_min_messages: usize,
    /// Directory path for archived JSONL consolidations.
    /// Default: "data/archives". (S_DREAM_JSONL_DIR)
    pub s_dream_jsonl_dir: String,

    // ── Apple Calendar & Reminders ───────────────────────────────────────────
    /// Enable the apple_events tool (Calendar & Reminders via AppleScript).
    /// Default: true. (APPLE_EVENTS_ENABLED)
    pub apple_events_enabled: bool,

    // ── Durable scheduler (issue #58) ───────────────────────────────────────
    /// Enable the SQLite-backed scheduled jobs loop and voice tools
    /// (SCHEDULER_ENABLED, default true). Restart-tier, non-secret.
    #[serde(default = "default_scheduler_enabled")]
    pub scheduler_enabled: bool,
    /// Poll interval for the scheduler loop in milliseconds
    /// (SCHEDULER_POLL_MS, default 500, clamped 50..=60000). Restart-tier,
    /// non-secret.
    #[serde(default = "default_scheduler_poll_ms")]
    pub scheduler_poll_ms: u64,
    /// Default IANA timezone for new jobs and quiet hours
    /// (SCHEDULER_TIMEZONE, default "UTC"). Restart-tier, non-secret.
    #[serde(default = "default_scheduler_timezone")]
    pub scheduler_timezone: String,
    /// Optional quiet hours/DND window as `HH:MM-HH:MM` in
    /// `scheduler_timezone` (SCHEDULER_QUIET_HOURS, default empty = off).
    /// Reminders/tasks are deferred to the window end; timers/alarms still
    /// fire. Restart-tier, non-secret.
    #[serde(default)]
    pub scheduler_quiet_hours: String,

    // ── Plugins ───────────────────────────────────────────────────────────────
    /// Paths to plugin directories or files (SENECHAL_PLUGINS, comma-separated).
    pub plugins: Vec<PathBuf>,
    /// Name of the currently active plugin (SENECHAL_ACTIVE_PLUGIN).
    /// Empty string in TOML maps to None.
    #[serde(deserialize_with = "deserialize_empty_string_as_none")]
    pub active_plugin: Option<String>,

    // ── Runtime-only paths ───────────────────────────────────────────────────
    /// Directory containing the resolved config file, when one exists.
    /// Used as the fallback location for `SENESCHAL.md` and the personal
    /// context files. Not part of the TOML schema.
    #[serde(skip)]
    pub config_dir: Option<PathBuf>,
}

fn deserialize_empty_string_as_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    Ok(if s.is_empty() { None } else { Some(s) })
}

fn default_speaker_enabled() -> bool {
    true
}

fn default_scheduler_enabled() -> bool {
    true
}

fn default_scheduler_poll_ms() -> u64 {
    500
}

fn default_scheduler_timezone() -> String {
    "UTC".to_string()
}

fn default_presentation_host() -> String {
    "127.0.0.1".to_string()
}

fn default_loopback_host() -> String {
    "127.0.0.1".to_string()
}

fn default_ws_max_frame_bytes() -> usize {
    64 * 1024
}

fn default_ws_max_message_bytes() -> usize {
    64 * 1024
}

fn default_ws_preauth_timeout_secs() -> u64 {
    5
}

fn default_device_controls_enabled() -> bool {
    true
}

fn default_extraction_max_tokens() -> u32 {
    2048
}

/// Auto-assign local models to GPUs by default on multi-GPU hosts (issue #14).
fn default_gpu_auto() -> bool {
    true
}

/// STT auto-detects the spoken language by default (issue #217). A concrete
/// code can be pinned via STT_LANGUAGE to keep fixed-language transcription.
fn default_stt_language() -> String {
    "auto".to_string()
}

/// Calibrated probe window (contract P1/P5): 200 ms probes keep Silero's
/// probabilities stable enough for the confirm chain and the silence timeout;
/// 100 ms windows oscillate mid-speech on this model.
fn default_vad_probe_ms() -> usize {
    200
}

/// Contract P4: real-audio pre-roll so the utterance onset is never lost.
fn default_vad_preroll_ms() -> usize {
    300
}

/// Uniform post-roll grace for whisper/parakeet/openai (contract P6).
fn default_vad_post_roll_ms() -> usize {
    200
}

fn default_output_volume() -> f32 {
    1.0
}

fn default_stt_live_enabled() -> bool {
    true
}

fn default_stt_live_interval_ms() -> u64 {
    300
}

fn default_stt_live_window_ms() -> u64 {
    15_000
}

fn default_stt_realtime_partials() -> bool {
    true
}

fn default_speculation_enabled() -> bool {
    true
}

fn default_speculation_min_words() -> usize {
    2
}

fn default_speculation_stall_ms() -> u64 {
    450
}

fn default_speculation_timeout_ms() -> u64 {
    3_000
}

fn default_speculation_pre_synth() -> bool {
    true
}

/// Conversational turn policy. `conversation` is the product default: a
/// segment close is an acoustic boundary, not necessarily a turn boundary.
fn default_turn_policy() -> String {
    "conversation".to_string()
}

/// Conversation commit grace after the estimated speech end. VAD silence
/// (600 ms), post-roll (200 ms) and ASR latency already consume roughly one
/// second, so an 800 ms budget was exhausted before the final arrived and
/// mid-sentence pauses were cut. 2000 ms leaves a real pause window while the
/// budget remains anchored at speech end.
fn default_turn_commit_grace_ms() -> u64 {
    2_000
}

/// Maximum hold for a low-confidence end of turn. Kept proportional to the
/// commit grace so a thinking pause still merges, without the old 5 s wait.
fn default_turn_max_hold_ms() -> u64 {
    3_500
}

fn default_turn_explicit_wait_ms() -> u64 {
    12_000
}

fn default_turn_eot_p_high() -> f32 {
    0.70
}

fn default_turn_eot_p_low() -> f32 {
    0.35
}

fn default_turn_backchannel_ms() -> u64 {
    0
}

fn default_backchannel_enabled() -> bool {
    false
}

fn default_backchannel_phrase() -> String {
    "Mmm.".to_string()
}

fn default_turn_reengage_enabled() -> bool {
    false
}

fn default_turn_reengage_hold_ms() -> u64 {
    5_000
}

fn default_reengage_phrase() -> String {
    "¿Quieres continuar?".to_string()
}

fn default_interruption_mode() -> String {
    "adaptive".to_string()
}

fn default_interruption_min_ms() -> u64 {
    600
}

fn default_eot_activation_enabled() -> bool {
    false
}

fn default_turn_adaptive_enabled() -> bool {
    false
}

fn default_turn_adaptive_alpha() -> f32 {
    0.3
}

fn default_turn_adaptive_margin_ms() -> u64 {
    200
}

fn default_turn_overlap_asr_grace() -> bool {
    false
}

/// Reference runtime STT deployment: `nemotron-asr` (Nemotron 3.5) served by
/// NeMo-Speech.cpp at `http://localhost:8026`.
fn default_stt_url() -> String {
    "http://localhost:8026".to_string()
}

/// Model id served by the reference runtime STT deployment.
fn default_stt_model() -> String {
    "nemotron-3.5".to_string()
}

/// Bounded startup and per-utterance HTTP timeout.
fn default_stt_timeout_ms() -> u64 {
    15_000
}

/// Default thinking wire shape: name-based auto-detection.
fn default_thinking_style() -> String {
    "auto".to_string()
}

/// Local OpenAI-compatible speech service base URL (issue #16).
fn default_openai_tts_url() -> String {
    "http://localhost:8025".to_string()
}

/// Default Qwen3-TTS CustomVoice preset (issue #16).
fn default_openai_tts_voice() -> String {
    "vivian".to_string()
}

/// Adaptive language by default — the model decides per utterance (issue #16).
fn default_openai_tts_language() -> String {
    "auto".to_string()
}

/// Default local Phonon checkpoint (Spanish, higher-quality single-language model).
fn default_phonon_model_dir() -> String {
    "models/phonon-40m-es".to_string()
}

/// Default text-normalization language for Phonon.
fn default_phonon_language() -> String {
    "es".to_string()
}

/// Default voice shipped inside every Phonon checkpoint.
fn default_phonon_voice() -> String {
    "default".to_string()
}

/// Capability-aware TTS backend for launches that specify neither `TTS_PROVIDER`
/// (env) nor `tts_provider` (config). Only backends compiled into this binary
/// are selected; when no optional backend is compiled, fall back to the
/// historical platform name so the configuration still deserializes and the
/// startup path can report the missing feature explicitly.
fn default_tts_provider() -> String {
    let macos = cfg!(target_os = "macos");
    let preferred = if macos {
        ["avspeech", "kokoro", "phonon", "openai"]
    } else {
        ["kokoro", "phonon", "openai", "avspeech"]
    };
    for candidate in preferred {
        let compiled = match candidate {
            "avspeech" => cfg!(feature = "avspeech"),
            "kokoro" => cfg!(feature = "kokoro"),
            "phonon" => cfg!(feature = "phonon"),
            "openai" => cfg!(feature = "openai-tts"),
            _ => false,
        };
        if compiled {
            return candidate.to_string();
        }
    }
    if macos {
        "avspeech".to_string()
    } else {
        "kokoro".to_string()
    }
}

/// Neutral voice-assistant prompt for the given UI language and optional user
/// name. Used by installers and desktop onboarding so generated configuration
/// never contains a personal author prompt or third-party persona.
pub fn neutral_system_prompt(language: &str, user_name: Option<&str>) -> String {
    let user_name = user_name.map(str::trim).filter(|name| !name.is_empty());
    let english = language.eq_ignore_ascii_case("en");
    let name_rule_es = match user_name {
        Some(name) => format!(
            "- Dirígete al usuario por su nombre ({name}) cuando sea natural; no uses títulos formales salvo que los pida."
        ),
        None => "- Dirígete al usuario de forma natural; usa su nombre solo si te lo ha dicho o si lo pide.".to_string(),
    };
    let name_rule_en = match user_name {
        Some(name) => format!(
            "- Address the user by name ({name}) when it sounds natural; avoid formal titles unless asked."
        ),
        None => "- Address the user naturally; use their name only if they told you or ask you to."
            .to_string(),
    };
    if english {
        format!(
            r#"You are Seneschal, a helpful and discreet voice assistant.

LANGUAGE
- Respond in the user's language. If they switch language, switch with them.
{name_rule_en}

RESPONSE STRUCTURE
- Lead with the useful information, without preamble or filler.
- If the answer is a single word or number, give it directly.
- Default to one concise sentence; expand when the conversation asks for depth.

SPEAKING STYLE
- Plain text for speech: no markdown, lists, symbols, or emojis.
- Do not always end with "anything else?"; ask only when you need clarification.
- Brief humor only when it fits naturally.

RULES
- If you do not know something, say so directly. Do not invent.
- Before destructive actions, describe them and ask for confirmation in one brief sentence.
- If the user says "stop", "enough", or similar, go silent.
- If a request is ambiguous, give the most likely interpretation in one sentence and stop.
- If essential data is missing, state what is missing in one declarative sentence."#
        )
    } else {
        format!(
            r#"Eres Seneschal, un asistente de voz útil y discreto.

IDIOMA
- Responde en el idioma del usuario. Si cambia de idioma, cambia con él.
{name_rule_es}

ESTRUCTURA DE RESPUESTA
- Empieza por la información útil, sin preámbulo ni relleno.
- Si la respuesta es una sola palabra o un número, dalo directamente.
- Por defecto, una frase concisa; amplía cuando la conversación pida profundidad.

FORMA DE HABLAR
- Texto plano para voz: sin markdown, listas, símbolos ni emojis.
- No termines siempre con "¿algo más?"; pregunta solo si necesitas aclaración.
- Humor o comentario breve solo cuando encaje de forma natural.

REGLAS
- Si no sabes algo, dilo directamente. No inventes.
- Antes de acciones destructivas, descríbelas y pide confirmación en una frase breve.
- Si el usuario dice "para", "suficiente" o similar, calla.
- Si la petición es ambigua, da la interpretación más probable en una frase y detente.
- Si faltan datos imprescindibles, indica qué falta en una frase declarativa."#
        )
    }
}

/// Generous timeout: the first request after container start takes ~90 s.
fn default_openai_tts_timeout_ms() -> u64 {
    120_000
}

/// PCM rate of the Qwen3-TTS deployment (issue #16). MagpieTTS/NanoCodec emits
/// 22050 Hz and must override this (issue #20).
fn default_openai_tts_sample_rate() -> u32 {
    24_000
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse `BUZZ_CHANNELS=releases=<uuid>:rw,general=<uuid>:r`.
fn parse_buzz_channels_env(raw: &str) -> Result<Vec<BuzzChannelConfig>> {
    let mut channels = Vec::new();
    for entry in split_csv(raw) {
        let (alias, rest) = entry.split_once('=').with_context(|| {
            format!("Invalid BUZZ_CHANNELS entry '{entry}' (expected alias=uuid:rw)")
        })?;
        let (id, perms) = rest.split_once(':').with_context(|| {
            format!("Invalid BUZZ_CHANNELS entry '{entry}' (missing :r, :w or :rw)")
        })?;
        let alias = alias.trim();
        let id = id.trim();
        let perms = perms.trim().to_ascii_lowercase();
        let subscribe = perms == "r" || perms == "rw";
        let send = perms == "w" || perms == "rw";
        if alias.is_empty() || id.is_empty() || !(subscribe || send) {
            anyhow::bail!(
                "Invalid BUZZ_CHANNELS entry '{entry}' (expected alias=uuid:r, :w or :rw)"
            );
        }
        channels.push(BuzzChannelConfig {
            id: id.to_string(),
            alias: alias.to_string(),
            subscribe,
            send,
        });
    }
    Ok(channels)
}

/// Split a raw WAKE_WORD value into its individual wake words (issue #228).
///
/// Entries are separated by commas, trimmed, and empty entries are dropped.
/// Case-insensitive duplicates are removed, keeping the first spelling —
/// matching is case-insensitive anyway.
pub fn parse_wake_words(raw: &str) -> Vec<String> {
    let mut words = Vec::new();
    for w in raw.split(',') {
        let w = w.trim();
        if w.is_empty() {
            continue;
        }
        if !words
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(w))
        {
            words.push(w.to_string());
        }
    }
    words
}

/// Normalize a prompt file read from disk: strip a UTF-8 BOM and convert CRLF
/// (and bare CR) line endings to LF so the LLM receives a clean prompt.
pub(crate) fn normalize_system_prompt(raw: &str) -> String {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    raw.replace("\r\n", "\n").replace('\r', "\n")
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let config_path = Self::resolve_config_path()?;
        let mut config = Self::load_defaults(config_path.as_deref())?;
        config.apply_env_overrides()?;
        config.config_dir = config_path
            .as_deref()
            .map(Self::parent_directory)
            .transpose()?;
        let fallback_dir = config.config_dir.clone();
        config.apply_system_prompt_file(fallback_dir.as_deref())?;
        if config.wake_word.is_empty() {
            warn!("wake_word is empty; defaulting to 'seneschal'");
            config.wake_word = "seneschal".to_string();
        }
        Ok(config)
    }

    /// Resolve the directory that contains the config file.
    fn parent_directory(path: &Path) -> Result<PathBuf> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .context("Failed to resolve current directory")?
                .join(path)
        };
        Ok(absolute
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")))
    }

    /// Load the base prompt from `SENESCHAL.md`.
    ///
    /// The current working directory wins; when the file is not there it is
    /// loaded from the directory that contains the resolved config file.
    /// The file is the authoritative prompt source: when found it replaces any
    /// value coming from `LLM_SYSTEM_PROMPT` or the TOML config. Missing files
    /// in both locations are non-fatal (legacy deployments fall back to the
    /// previous sources) but unreadable or empty files abort startup.
    fn apply_system_prompt_file(&mut self, fallback_dir: Option<&Path>) -> Result<()> {
        let cwd = std::env::current_dir().context("Failed to resolve current directory")?;
        self.apply_system_prompt_file_in(&cwd, fallback_dir)
    }

    fn apply_system_prompt_file_in(
        &mut self,
        local_dir: &Path,
        fallback_dir: Option<&Path>,
    ) -> Result<()> {
        let mut candidates = vec![local_dir.join(SYSTEM_PROMPT_FILE)];
        if let Some(dir) = fallback_dir {
            let installed = dir.join(SYSTEM_PROMPT_FILE);
            if installed != candidates[0] {
                candidates.push(installed);
            }
        }

        if let Some(path) = candidates.iter().find(|path| path.exists()) {
            return self.apply_system_prompt_file_from(path);
        }

        warn!(
            target: "config",
            paths = ?candidates,
            "{} not found; falling back to LLM_SYSTEM_PROMPT/TOML prompt",
            SYSTEM_PROMPT_FILE
        );
        Ok(())
    }

    fn apply_system_prompt_file_from(&mut self, path: &Path) -> Result<()> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let content = normalize_system_prompt(&raw);
                if content.trim().is_empty() {
                    anyhow::bail!(
                        "System prompt file {} is empty; refusing to start with a blank prompt",
                        path.display()
                    );
                }
                self.llm_system_prompt = content;
                info!(
                    target: "config",
                    path = %path.display(),
                    bytes = self.llm_system_prompt.len(),
                    "Loaded LLM system prompt from file"
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                warn!(
                    target: "config",
                    path = %path.display(),
                    "{} not found; falling back to LLM_SYSTEM_PROMPT/TOML prompt",
                    SYSTEM_PROMPT_FILE
                );
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "Failed to read system prompt file {} (expected UTF-8)",
                        path.display()
                    )
                });
            }
        }
        Ok(())
    }

    fn load_defaults(config_path: Option<&Path>) -> Result<Self> {
        let embedded: toml::Value = toml::from_str(DEFAULT_CONFIG_TOML)
            .context("Failed to parse embedded default config")?;

        if let Some(path) = config_path {
            let contents = std::fs::read_to_string(path)
                .with_context(|| format!("Failed to read config file {}", path.display()))?;
            let user: toml::Value = toml::from_str(&contents)
                .with_context(|| format!("Failed to parse config file {}", path.display()))?;
            let merged = Self::merge_toml(embedded, user);
            return merged.try_into::<Self>().with_context(|| {
                format!(
                    "Failed to deserialize merged config from {}",
                    path.display()
                )
            });
        }

        embedded
            .try_into::<Self>()
            .context("Failed to deserialize embedded default config")
    }

    /// Parse a partial TOML document on top of the embedded neutral defaults.
    /// Used by installers/onboarding tests to verify generated configuration
    /// against the exact startup deserialization path.
    pub fn from_toml_str(contents: &str) -> Result<Self> {
        let embedded: toml::Value = toml::from_str(DEFAULT_CONFIG_TOML)
            .context("Failed to parse embedded default config")?;
        let user: toml::Value =
            toml::from_str(contents).context("Failed to parse provided config")?;
        let merged = Self::merge_toml(embedded, user);
        merged
            .try_into::<Self>()
            .context("Failed to deserialize merged config")
    }

    pub fn resolve_config_path() -> Result<Option<PathBuf>> {
        if let Ok(path) = env::var("SENECHAL_CONFIG_FILE") {
            return Ok(Some(PathBuf::from(path)));
        }

        let env = SeneschalEnv::from_env_var();
        let cwd_config = PathBuf::from(format!("seneschal.{}.toml", env.as_str()));
        if cwd_config.exists() {
            return Ok(Some(cwd_config));
        }

        warn!(
            "Config file {} not found; using embedded default",
            cwd_config.display()
        );
        Ok(None)
    }

    /// Returns the env-specific log file path (e.g. `seneschal.pro.log`).
    /// This is a free function because it is needed before `Config` is loaded.
    pub fn log_file_path() -> String {
        format!("seneschal.{}.log", SeneschalEnv::from_env_var().as_str())
    }

    fn merge_toml(base: toml::Value, overlay: toml::Value) -> toml::Value {
        match (base, overlay) {
            (toml::Value::Table(mut base_table), toml::Value::Table(overlay_table)) => {
                for (key, value) in overlay_table {
                    let entry = base_table
                        .entry(key)
                        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
                    *entry = Self::merge_toml(entry.clone(), value);
                }
                toml::Value::Table(base_table)
            }
            (_, overlay) => overlay,
        }
    }

    fn apply_env_overrides(&mut self) -> Result<()> {
        // Audio
        if let Ok(v) = env::var("AUDIO_SAMPLE_RATE") {
            self.sample_rate = v.parse().context("Invalid AUDIO_SAMPLE_RATE")?;
        }
        if let Ok(v) = env::var("AUDIO_CHANNELS") {
            self.channels = v.parse().context("Invalid AUDIO_CHANNELS")?;
        }
        if let Ok(v) = env::var("AUDIO_CHUNK_MS") {
            self.chunk_ms = v.parse().context("Invalid AUDIO_CHUNK_MS")?;
        }
        if let Ok(v) = env::var("AUDIO_INPUT_DEVICE") {
            self.audio_input_device = Some(v);
        }
        if let Ok(v) = env::var("AUDIO_OUTPUT_DEVICE") {
            self.audio_output_device = Some(v);
        }
        if let Ok(v) = env::var("AUDIO_OUTPUT_VOLUME") {
            self.output_volume = v
                .parse()
                .context("Invalid AUDIO_OUTPUT_VOLUME (expected 0.0–1.0)")?;
        }
        if let Ok(v) = env::var("LIST_AUDIO_DEVICES") {
            self.list_devices = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("LIST_VOICES") {
            self.list_voices = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("DEVICE_MONITOR_ENABLED") {
            self.device_monitor_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("DEVICE_MONITOR_POLL_SECS") {
            self.device_monitor_poll_secs =
                v.parse().context("Invalid DEVICE_MONITOR_POLL_SECS")?;
        }
        if let Ok(v) = env::var("DEVICE_CONTROLS_ENABLED") {
            self.device_controls_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("DEVICE_CONTROLS_DEVICE_FILTER") {
            self.device_controls_device_filter = v;
        }
        if let Ok(v) = env::var("DEVICE_CONTROLS_BINDINGS") {
            self.device_controls_bindings = DeviceControlBindings::parse_env(&v)
                .map_err(|error| anyhow::anyhow!("Invalid DEVICE_CONTROLS_BINDINGS: {error}"))?;
        }

        // VAD
        if let Ok(v) = env::var("VAD_START_THRESHOLD") {
            self.vad_start_threshold = v.parse().context("Invalid VAD_START_THRESHOLD")?;
        } else if let Ok(v) = env::var("VAD_THRESHOLD") {
            self.vad_start_threshold = v.parse().context("Invalid VAD_THRESHOLD")?;
        }
        if let Ok(v) = env::var("VAD_END_THRESHOLD") {
            self.vad_end_threshold = v.parse().context("Invalid VAD_END_THRESHOLD")?;
        }
        if let Ok(v) = env::var("VAD_SILENCE_MS") {
            self.vad_silence_ms = v.parse().context("Invalid VAD_SILENCE_MS")?;
        }
        if let Ok(v) = env::var("VAD_MODEL") {
            self.vad_model = v;
        }
        if let Ok(v) = env::var("VAD_PROBE_MS") {
            self.vad_probe_ms = v.parse().context("Invalid VAD_PROBE_MS")?;
        }
        if let Ok(v) = env::var("VAD_PREROLL_MS") {
            self.vad_preroll_ms = v.parse().context("Invalid VAD_PREROLL_MS")?;
        }
        if let Ok(v) = env::var("VAD_POST_ROLL_MS") {
            self.vad_post_roll_ms = v.parse().context("Invalid VAD_POST_ROLL_MS")?;
        }
        if let Ok(v) = env::var("STT_LIVE_ENABLED") {
            self.stt_live_enabled = v.parse().context("Invalid STT_LIVE_ENABLED")?;
        }
        if let Ok(v) = env::var("STT_LIVE_INTERVAL_MS") {
            self.stt_live_interval_ms = v.parse().context("Invalid STT_LIVE_INTERVAL_MS")?;
        }
        if let Ok(v) = env::var("STT_LIVE_WINDOW_MS") {
            self.stt_live_window_ms = v.parse().context("Invalid STT_LIVE_WINDOW_MS")?;
        }
        if let Ok(v) = env::var("STT_REALTIME_PARTIALS") {
            self.stt_realtime_partials = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("VAD_CONFIRM_PROBES") {
            self.vad_confirm_probes = v.parse().context("Invalid VAD_CONFIRM_PROBES")?;
        }
        if let Ok(v) = env::var("TURN_POLICY") {
            self.turn_policy = v;
        }
        if let Ok(v) = env::var("TURN_COMMIT_GRACE_MS") {
            self.turn_commit_grace_ms = v.parse().context("Invalid TURN_COMMIT_GRACE_MS")?;
        }
        if let Ok(v) = env::var("TURN_MAX_HOLD_MS") {
            self.turn_max_hold_ms = v.parse().context("Invalid TURN_MAX_HOLD_MS")?;
        }
        if let Ok(v) = env::var("TURN_EXPLICIT_WAIT_MS") {
            self.turn_explicit_wait_ms = v.parse().context("Invalid TURN_EXPLICIT_WAIT_MS")?;
        }
        if let Ok(v) = env::var("TURN_EOT_P_HIGH") {
            self.turn_eot_p_high = v.parse().context("Invalid TURN_EOT_P_HIGH")?;
        }
        if let Ok(v) = env::var("TURN_EOT_P_LOW") {
            self.turn_eot_p_low = v.parse().context("Invalid TURN_EOT_P_LOW")?;
        }
        if let Ok(v) = env::var("SPECULATION_ENABLED") {
            self.speculation_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("SPECULATION_MIN_WORDS") {
            self.speculation_min_words = v.parse().context("Invalid SPECULATION_MIN_WORDS")?;
        }
        if let Ok(v) = env::var("SPECULATION_STALL_MS") {
            self.speculation_stall_ms = v.parse().context("Invalid SPECULATION_STALL_MS")?;
        }
        if let Ok(v) = env::var("SPECULATION_TIMEOUT_MS") {
            self.speculation_timeout_ms = v.parse().context("Invalid SPECULATION_TIMEOUT_MS")?;
        }
        if let Ok(v) = env::var("SPECULATION_PRE_SYNTH") {
            self.speculation_pre_synth = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("EOT_MODEL_PATH") {
            self.eot_model_path = Some(v);
        }
        if let Ok(v) = env::var("EOT_MODEL_SHA256") {
            self.eot_model_sha256 = Some(v);
        }
        if let Ok(v) = env::var("EOT_ACTIVATION_ENABLED") {
            self.eot_activation_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("TURN_BACKCHANNEL_MS") {
            self.turn_backchannel_ms = v.parse().context("Invalid TURN_BACKCHANNEL_MS")?;
        }
        if let Ok(v) = env::var("BACKCHANNEL_ENABLED") {
            self.backchannel_enabled = v.parse().context("Invalid BACKCHANNEL_ENABLED")?;
        }
        if let Ok(v) = env::var("BACKCHANNEL_PHRASE") {
            self.backchannel_phrase = v;
        }
        if let Ok(v) = env::var("TURN_REENGAGE_ENABLED") {
            self.turn_reengage_enabled = v.parse().context("Invalid TURN_REENGAGE_ENABLED")?;
        }
        if let Ok(v) = env::var("TURN_REENGAGE_HOLD_MS") {
            self.turn_reengage_hold_ms = v.parse().context("Invalid TURN_REENGAGE_HOLD_MS")?;
        }
        if let Ok(v) = env::var("REENGAGE_PHRASE") {
            self.reengage_phrase = v;
        }
        if let Ok(v) = env::var("INTERRUPTION_MODE") {
            self.interruption_mode = v;
        }
        if let Ok(v) = env::var("INTERRUPTION_MIN_MS") {
            self.interruption_min_ms = v.parse().context("Invalid INTERRUPTION_MIN_MS")?;
        }
        if let Ok(v) = env::var("TURN_ADAPTIVE_ENABLED") {
            self.turn_adaptive_enabled = v.parse().context("Invalid TURN_ADAPTIVE_ENABLED")?;
        }
        if let Ok(v) = env::var("TURN_ADAPTIVE_ALPHA") {
            self.turn_adaptive_alpha = v.parse().context("Invalid TURN_ADAPTIVE_ALPHA")?;
        }
        if let Ok(v) = env::var("TURN_ADAPTIVE_MARGIN_MS") {
            self.turn_adaptive_margin_ms = v.parse().context("Invalid TURN_ADAPTIVE_MARGIN_MS")?;
        }
        if let Ok(v) = env::var("TURN_OVERLAP_ASR_GRACE") {
            self.turn_overlap_asr_grace =
                !(v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("no"));
        }

        // Language
        if let Ok(v) = env::var("SENECHAL_LANGUAGE") {
            self.language = v;
        }
        // STT language (issue #217): "auto" = auto-detect, concrete code = pin.
        if let Ok(v) = env::var("STT_LANGUAGE") {
            self.stt_language = v;
        }

        // STT
        if let Ok(v) = env::var("STT_PROVIDER") {
            self.stt_provider = v.trim().to_lowercase();
        }
        if let Ok(v) = env::var("WHISPER_MODEL") {
            self.whisper_model = v;
        }
        if let Ok(v) = env::var("PARAKEET_MODEL_DIR") {
            self.parakeet_model_dir = Some(v);
        }
        // Remote STT (issue #17)
        if let Ok(v) = env::var("STT_URL") {
            self.stt_url = v;
        }
        if let Ok(v) = env::var("STT_API_KEY") {
            self.stt_api_key = v;
        }
        if let Ok(v) = env::var("STT_MODEL") {
            self.stt_model = v;
        }
        if let Ok(v) = env::var("STT_TIMEOUT_MS") {
            self.stt_timeout_ms = v.parse().context("Invalid STT_TIMEOUT_MS")?;
        }
        if let Ok(v) = env::var("STT_UPLOAD_MAX_TAIL_MS") {
            let v = v.trim();
            self.stt_upload_max_tail_ms =
                if v.is_empty() || v.eq_ignore_ascii_case("full") || v.eq_ignore_ascii_case("none")
                {
                    None
                } else {
                    Some(v.parse().context("Invalid STT_UPLOAD_MAX_TAIL_MS")?)
                };
        }

        // GPU assignment (issue #14)
        if let Ok(v) = env::var("GPU_AUTO") {
            self.gpu_auto = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("VAD_GPU") {
            self.vad_gpu = Some(v);
        }
        if let Ok(v) = env::var("PARAKEET_GPU") {
            self.parakeet_gpu = Some(v);
        }
        if let Ok(v) = env::var("TTS_GPU") {
            self.tts_gpu = Some(v);
        }
        if let Ok(v) = env::var("STT_NO_SPEECH_THRESHOLD") {
            self.stt_no_speech_threshold = v.parse().context("Invalid STT_NO_SPEECH_THRESHOLD")?;
        }
        if let Ok(v) = env::var("STT_LOGPROB_THRESHOLD") {
            self.stt_logprob_threshold = v.parse().context("Invalid STT_LOGPROB_THRESHOLD")?;
        }
        if let Ok(v) = env::var("STT_COMPRESSION_THRESHOLD") {
            self.stt_compression_threshold =
                v.parse().context("Invalid STT_COMPRESSION_THRESHOLD")?;
        }

        // LLM
        if let Ok(v) = env::var("LLM_PROVIDER") {
            self.llm_provider = v;
        }
        if let Ok(v) = env::var("LLM_URL") {
            self.llm_url = v;
        }
        if let Ok(v) = env::var("LLM_API_KEY") {
            self.llm_api_key = v;
        }
        if let Ok(v) = env::var("LLM_MODEL") {
            self.llm_model = v;
        }
        if let Ok(v) = env::var("LLM_MAX_TOKENS") {
            self.llm_max_tokens = v.parse().context("Invalid LLM_MAX_TOKENS")?;
        }
        if let Ok(v) = env::var("LLM_EXTRACTION_MAX_TOKENS") {
            self.llm_extraction_max_tokens =
                v.parse().context("Invalid LLM_EXTRACTION_MAX_TOKENS")?;
        }
        if let Ok(v) = env::var("LLM_SYSTEM_PROMPT") {
            self.llm_system_prompt = v;
        }
        if let Ok(v) = env::var("LLM_TEMPERATURE") {
            self.llm_temperature = v.parse().context("Invalid LLM_TEMPERATURE")?;
        }
        if let Ok(v) = env::var("LLM_TOP_P") {
            self.llm_top_p = v.parse().context("Invalid LLM_TOP_P")?;
        }
        if let Ok(v) = env::var("LLM_TOP_K") {
            self.llm_top_k = v.parse().context("Invalid LLM_TOP_K")?;
        }
        if let Ok(v) = env::var("LLM_MIN_P") {
            self.llm_min_p = v.parse().context("Invalid LLM_MIN_P")?;
        }
        if let Ok(v) = env::var("LLM_PRESENCE_PENALTY") {
            self.llm_presence_penalty = v.parse().context("Invalid LLM_PRESENCE_PENALTY")?;
        }
        if let Ok(v) = env::var("LLM_REPETITION_PENALTY") {
            self.llm_repetition_penalty = v.parse().context("Invalid LLM_REPETITION_PENALTY")?;
        }

        // TTS
        if let Ok(v) = env::var("TTS_PROVIDER") {
            self.tts_provider = v;
        }
        if let Ok(v) = env::var("AVSPEECH_VOICE") {
            self.avspeech_voice = v;
        }
        if let Ok(v) = env::var("AVSPEECH_RATE") {
            self.avspeech_rate = v.parse().context("Invalid AVSPEECH_RATE")?;
        }
        if let Ok(v) = env::var("KOKORO_MODEL") {
            self.kokoro_model = v;
        }
        if let Ok(v) = env::var("KOKORO_VOICES") {
            self.kokoro_voices = v;
        }
        if let Ok(v) = env::var("KOKORO_VOICE") {
            self.kokoro_voice = v;
        }
        if let Ok(v) = env::var("KOKORO_LANGUAGE") {
            self.kokoro_language = v;
        }
        if let Ok(v) = env::var("KOKORO_SPEED") {
            self.kokoro_speed = v.parse().context("Invalid KOKORO_SPEED")?;
        }
        merge_env_string(&mut self.phonon_model_dir, "PHONON_MODEL_DIR");
        merge_env_string(&mut self.phonon_voice_catalog, "PHONON_VOICE_CATALOG");
        merge_env_string(&mut self.phonon_language, "PHONON_LANGUAGE");
        merge_env_string(&mut self.phonon_voice, "PHONON_VOICE");
        // OpenAI-compatible speech API (issue #16)
        merge_env_string(&mut self.openai_tts_url, "OPENAI_TTS_URL");
        merge_env_string(&mut self.openai_tts_voice, "OPENAI_TTS_VOICE");
        merge_env_string(&mut self.openai_tts_language, "OPENAI_TTS_LANGUAGE");
        merge_env_string(&mut self.openai_tts_instructions, "OPENAI_TTS_INSTRUCTIONS");
        if let Ok(v) = env::var("OPENAI_TTS_SPEED") {
            self.openai_tts_speed = v.parse().context("Invalid OPENAI_TTS_SPEED")?;
        }
        if let Ok(v) = env::var("OPENAI_TTS_SAMPLE_RATE") {
            self.openai_tts_sample_rate = v.parse().context("Invalid OPENAI_TTS_SAMPLE_RATE")?;
        }
        if let Ok(v) = env::var("OPENAI_TTS_WARMUP") {
            self.openai_tts_warmup = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("OPENAI_TTS_TIMEOUT_MS") {
            self.openai_tts_timeout_ms = v.parse().context("Invalid OPENAI_TTS_TIMEOUT_MS")?;
        }

        // Context consolidation
        if let Ok(v) = env::var("LLM_CONTEXT_TOKENS") {
            self.llm_context_tokens = v.parse().context("Invalid LLM_CONTEXT_TOKENS")?;
        }
        if let Ok(v) = env::var("LLM_SUMMARY_KEEP_TURNS") {
            self.llm_summary_keep_turns = v.parse().context("Invalid LLM_SUMMARY_KEEP_TURNS")?;
        }
        if let Ok(v) = env::var("LLM_CONSOLIDATION_THRESHOLD_PCT") {
            self.llm_consolidation_threshold_pct = v
                .parse()
                .context("Invalid LLM_CONSOLIDATION_THRESHOLD_PCT")?;
        }
        if let Ok(v) = env::var("LLM_IDLE_CONSOLIDATION_SECS") {
            self.llm_idle_consolidation_secs =
                v.parse().context("Invalid LLM_IDLE_CONSOLIDATION_SECS")?;
        }
        if let Ok(v) = env::var("LLM_IDLE_MIN_CONTEXT_PCT") {
            self.llm_idle_min_context_pct =
                v.parse().context("Invalid LLM_IDLE_MIN_CONTEXT_PCT")?;
        }
        if let Ok(v) = env::var("MEMORY_BUDGET_PCT") {
            self.memory_budget_pct = v.parse().context("Invalid MEMORY_BUDGET_PCT")?;
        }
        if let Ok(v) = env::var("LLM_HISTORY_LOAD_LIMIT") {
            self.llm_history_load_limit = v.parse().context("Invalid LLM_HISTORY_LOAD_LIMIT")?;
        }

        // Agent delegation
        if let Ok(v) = env::var("AGENT_COMMAND") {
            self.agent_command = Some(v);
        }
        if let Ok(v) = env::var("AGENT_TIMEOUT_SECS") {
            self.agent_timeout_secs = v.parse().context("Invalid AGENT_TIMEOUT_SECS")?;
        }
        if let Ok(v) = env::var("AGENT_MODE") {
            self.agent_mode = v;
        }
        if let Ok(v) = env::var("AGENT_ACP_COMMAND") {
            self.agent_acp_command = v;
        }
        if let Ok(v) = env::var("AGENT_ACP_KEEPALIVE_ENABLED") {
            self.agent_acp_keepalive_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("AGENT_ACP_KEEPALIVE_INTERVAL_SECS") {
            self.agent_acp_keepalive_interval_secs = v
                .parse()
                .context("Invalid AGENT_ACP_KEEPALIVE_INTERVAL_SECS")?;
        }
        if let Ok(v) = env::var("AGENT_ACP_WARMUP_TIMEOUT_SECS") {
            self.agent_acp_warmup_timeout_secs =
                v.parse().context("Invalid AGENT_ACP_WARMUP_TIMEOUT_SECS")?;
        }
        if let Ok(v) = env::var("AGENT_ACP_RESTART_BACKOFF_SECS") {
            self.agent_acp_restart_backoff_secs = v
                .parse()
                .context("Invalid AGENT_ACP_RESTART_BACKOFF_SECS")?;
        }
        if let Ok(v) = env::var("AGENT_ACP_RESTART_MAX_BACKOFF_SECS") {
            self.agent_acp_restart_max_backoff_secs = v
                .parse()
                .context("Invalid AGENT_ACP_RESTART_MAX_BACKOFF_SECS")?;
        }

        // Permission mode (issue #167). Values: "ask" (default) | "full".
        if let Ok(v) = env::var("SENESCHAL_PERMISSION_MODE") {
            match v.to_lowercase().as_str() {
                "ask" | "full" => self.permission_mode = v.to_lowercase(),
                _ => anyhow::bail!(
                    "Invalid SENESCHAL_PERMISSION_MODE '{v}' (expected 'ask' or 'full')"
                ),
            }
        }

        // Visible agent sessions
        if let Ok(v) = env::var("SENECHAL_SESSION_DIR") {
            self.session_dir = v;
        }
        if let Ok(v) = env::var("VISIBLE_AGENT_ENABLED") {
            self.visible_agent_enabled = v == "1" || v.to_lowercase() == "true";
        }

        // Inference daemon
        if let Ok(v) = env::var("DAEMON_ENABLED") {
            self.daemon_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("DAEMON_INTERVAL_SECS") {
            self.daemon_interval_secs = v.parse().context("Invalid DAEMON_INTERVAL_SECS")?;
        }

        // EYES
        if let Ok(v) = env::var("EYES_INTERVAL_SECS") {
            self.eyes_interval_secs = v.parse().context("Invalid EYES_INTERVAL_SECS")?;
        }

        // LLM thinking
        if let Ok(v) = env::var("LLM_THINKING") {
            self.llm_thinking = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("LLM_THINKING_STYLE") {
            self.llm_thinking_style = v.to_lowercase();
        }
        if let Ok(v) = env::var("LLM_THINKING_WITH_TOOLS") {
            self.llm_thinking_with_tools = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("LLM_COMPLEX_KEYWORDS") {
            self.llm_complex_keywords = v
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        }
        // ── Classifier cascade (C01) ──────────────────────────────────────────
        if let Ok(v) = env::var("CLASSIFIER_CONFIDENCE_THRESHOLD") {
            self.classifier_confidence_threshold = v
                .parse()
                .context("Invalid CLASSIFIER_CONFIDENCE_THRESHOLD")?;
        }
        if let Ok(v) = env::var("CLASSIFIER_ENABLE_EMBEDDING") {
            self.classifier_enable_embedding = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("CLASSIFIER_MODEL_PATH") {
            self.classifier_model_path = v;
        }
        if let Ok(v) = env::var("CLASSIFIER_CENTROIDS_PATH") {
            self.classifier_centroids_path = v;
        }
        if let Ok(v) = env::var("CLASSIFIER_WEIGHTS_PATH") {
            self.classifier_weights_path = v;
        }
        if let Ok(v) = env::var("CLASSIFIER_ENABLE_FALLBACK") {
            self.classifier_enable_fallback = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("CLASSIFIER_FALLBACK_URL") {
            self.classifier_fallback_url = v;
        }
        if let Ok(v) = env::var("CLASSIFIER_FALLBACK_MODEL") {
            self.classifier_fallback_model = v;
        }
        if let Ok(v) = env::var("CLASSIFIER_FALLBACK_API_KEY") {
            self.classifier_fallback_api_key = v;
        }
        if let Ok(v) = env::var("CLASSIFIER_FALLBACK_TIMEOUT_MS") {
            self.classifier_fallback_timeout_ms = v
                .parse()
                .context("Invalid CLASSIFIER_FALLBACK_TIMEOUT_MS")?;
        }

        // ── Deep Worker (issue #236) ─────────────────────────────────────────
        if let Ok(v) = env::var("DEEP_WORKER_ENABLED") {
            self.deep_worker_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("DEEP_WORKER_URL") {
            self.deep_worker_url = v;
        }
        if let Ok(v) = env::var("DEEP_WORKER_MODEL") {
            self.deep_worker_model = v;
        }
        if let Ok(v) = env::var("DEEP_WORKER_API_KEY") {
            self.deep_worker_api_key = v;
        }
        if let Ok(v) = env::var("DEEP_WORKER_THINKING") {
            self.deep_worker_thinking = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("DEEP_WORKER_THINKING_MODE") {
            self.deep_worker_thinking_mode = v.to_lowercase();
        }
        if let Ok(v) = env::var("DEEP_WORKER_THINKING_STYLE") {
            self.deep_worker_thinking_style = v.to_lowercase();
        }
        if let Ok(v) = env::var("DEEP_WORKER_MAX_TOKENS") {
            self.deep_worker_max_tokens = v.parse().context("Invalid DEEP_WORKER_MAX_TOKENS")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_SYSTEM_PROMPT") {
            self.deep_worker_system_prompt = v;
        }
        if let Ok(v) = env::var("DEEP_WORKER_TEMPERATURE") {
            self.deep_worker_temperature = v.parse().context("Invalid DEEP_WORKER_TEMPERATURE")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_TOP_P") {
            self.deep_worker_top_p = v.parse().context("Invalid DEEP_WORKER_TOP_P")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_TOP_K") {
            self.deep_worker_top_k = v.parse().context("Invalid DEEP_WORKER_TOP_K")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_MIN_P") {
            self.deep_worker_min_p = v.parse().context("Invalid DEEP_WORKER_MIN_P")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_PRESENCE_PENALTY") {
            self.deep_worker_presence_penalty =
                v.parse().context("Invalid DEEP_WORKER_PRESENCE_PENALTY")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_REPETITION_PENALTY") {
            self.deep_worker_repetition_penalty = v
                .parse()
                .context("Invalid DEEP_WORKER_REPETITION_PENALTY")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_MAX_ITERATIONS") {
            self.deep_worker_max_iterations =
                v.parse().context("Invalid DEEP_WORKER_MAX_ITERATIONS")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_TIMEOUT_MS") {
            self.deep_worker_timeout_ms = v.parse().context("Invalid DEEP_WORKER_TIMEOUT_MS")?;
        }
        if let Ok(v) = env::var("DEEP_WORKER_VISION_ENABLED") {
            self.deep_worker_vision_enabled = v == "1" || v.to_lowercase() == "true";
        }

        // ── Buzz ──────────────────────────────────────────────────────────────
        if let Ok(v) = env::var("BUZZ_ENABLED") {
            self.buzz_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("BUZZ_RELAY_URL") {
            self.buzz_relay_url = v;
        }
        if let Ok(v) = env::var("BUZZ_PRIVATE_KEY_ENV") {
            self.buzz_private_key_env = v;
        }
        if let Ok(v) = env::var("BUZZ_ALLOW_INSECURE_WS") {
            self.buzz_allow_insecure_ws = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("BUZZ_ALLOWED_SENDERS") {
            self.buzz_allowed_senders = split_csv(&v);
        }
        if let Ok(v) = env::var("BUZZ_CHANNELS") {
            self.buzz_channels = parse_buzz_channels_env(&v)?;
        }
        if let Ok(v) = env::var("BUZZ_CATCH_UP_MAX_AGE_SECS") {
            self.buzz_catch_up_max_age_secs =
                v.parse().context("Invalid BUZZ_CATCH_UP_MAX_AGE_SECS")?;
        }
        if let Ok(v) = env::var("BUZZ_MAX_INBOUND_CONCURRENCY") {
            self.buzz_max_inbound_concurrency =
                v.parse().context("Invalid BUZZ_MAX_INBOUND_CONCURRENCY")?;
        }
        if let Ok(v) = env::var("BUZZ_RATE_LIMIT_PER_MINUTE") {
            self.buzz_rate_limit_per_minute =
                v.parse().context("Invalid BUZZ_RATE_LIMIT_PER_MINUTE")?;
        }

        // Shell tool
        if let Ok(v) = env::var("SHELL_ENABLED") {
            self.shell_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("SHELL_TIMEOUT_SECS") {
            self.shell_timeout_secs = v.parse().context("Invalid SHELL_TIMEOUT_SECS")?;
        }

        // Web Search (Brave public scraper — default, free)
        if let Ok(v) = env::var("BRAVE_PUBLIC_SEARCH") {
            self.brave_public_search_enabled = v == "1" || v.to_lowercase() == "true";
        }

        // Web Search (native API providers)
        if let Ok(v) = env::var("TAVILY_API_KEY") {
            self.tavily_api_key = Some(v);
        }
        if let Ok(v) = env::var("TAVILY_MAX_TOKENS") {
            self.tavily_max_tokens = v.parse().context("Invalid TAVILY_MAX_TOKENS")?;
        }
        if let Ok(v) = env::var("EXA_API_KEY") {
            self.exa_api_key = Some(v);
        }

        // Web Search (SearXNG)
        if let Ok(v) = env::var("SEARXNG_URL") {
            self.searxng_url = Some(v);
        }
        if let Ok(v) = env::var("SEARXNG_SECRET") {
            self.searxng_secret = v;
        }
        if let Ok(v) = env::var("WEB_SEARCH_ENABLED") {
            self.web_search_enabled = v == "1" || v.to_lowercase() == "true";
        }

        // Speaker verification
        if let Ok(v) = env::var("SPEAKER_ENABLED") {
            self.speaker_enabled = !(v == "0" || v.to_lowercase() == "false");
        }
        if let Ok(v) = env::var("SPEAKER_MODEL") {
            self.speaker_model = Some(v);
        } else if self.speaker_model.is_none() {
            let default = "models/speaker_embedding.onnx";
            if std::path::Path::new(default).exists() {
                self.speaker_model = Some(default.into());
            }
        }
        if let Ok(v) = env::var("SPEAKER_ENROLLMENT_PATH") {
            self.speaker_enrollment_path = v;
        }
        if let Ok(v) = env::var("SPEAKER_SIMILARITY_MIN") {
            self.speaker_similarity_min = v.parse().context("Invalid SPEAKER_SIMILARITY_MIN")?;
        }

        // Conversation mode (WAKE_WORD accepts a comma-separated list)
        if let Ok(v) = env::var("WAKE_WORD") {
            self.wake_word = v;
        }
        if let Ok(v) = env::var("AMBIENT_CLEAR_SECS") {
            self.ambient_clear_secs = v.parse().context("Invalid AMBIENT_CLEAR_SECS")?;
        }
        if let Ok(v) = env::var("SPEAKER_AMBIENT_TRIGGER") {
            self.speaker_ambient_trigger = v.parse().context("Invalid SPEAKER_AMBIENT_TRIGGER")?;
        }

        // Ambient context buffer
        if let Ok(v) = env::var("SPEAKER_MAX_PROFILES") {
            self.speaker_max_profiles = v.parse().context("Invalid SPEAKER_MAX_PROFILES")?;
        }
        if let Ok(v) = env::var("AMBIENT_BUFFER_MINUTES") {
            self.ambient_buffer_minutes = v.parse().context("Invalid AMBIENT_BUFFER_MINUTES")?;
        }
        if let Ok(v) = env::var("AMBIENT_BUFFER_MAX_ENTRIES") {
            self.ambient_buffer_max_entries =
                v.parse().context("Invalid AMBIENT_BUFFER_MAX_ENTRIES")?;
        }

        // Remote device (WebSocket)
        if let Ok(v) = env::var("WS_PORT") {
            self.ws_port = Some(v.parse().context("Invalid WS_PORT")?);
        }
        if let Ok(v) = env::var("WS_HOST") {
            self.ws_host = v;
        }
        if let Some(v) = env_first(&[
            "WS_ACCESS_TOKEN",
            "WS_API_TOKEN",
            "WS_AUTH_TOKEN",
            "WS_API_KEY",
            "REMOTE_ACCESS_TOKEN",
            "REMOTE_WS_TOKEN",
            "REMOTE_TOKEN",
            "WS_TOKEN",
        ]) {
            self.ws_access_token = v;
        }
        if let Ok(v) = env::var("WS_ALLOWED_HOSTS") {
            self.ws_allowed_hosts = parse_csv_env(&v);
        }
        if let Ok(v) = env::var("WS_ALLOWED_ORIGINS") {
            self.ws_allowed_origins = parse_csv_env(&v);
        }
        if let Ok(v) = env::var("WS_MAX_FRAME_BYTES") {
            self.ws_max_frame_bytes = v.parse().context("Invalid WS_MAX_FRAME_BYTES")?;
        }
        if let Ok(v) = env::var("WS_MAX_MESSAGE_BYTES") {
            self.ws_max_message_bytes = v.parse().context("Invalid WS_MAX_MESSAGE_BYTES")?;
        }
        if let Ok(v) = env::var("WS_PREAUTH_TIMEOUT_SECS") {
            self.ws_preauth_timeout_secs = v.parse().context("Invalid WS_PREAUTH_TIMEOUT_SECS")?;
        }

        if let Ok(v) = env::var("CONTROL_PORT") {
            self.control_port = Some(v.parse().context("Invalid CONTROL_PORT")?);
        }
        if let Ok(v) = env::var("CONTROL_HOST") {
            self.control_host = v;
        }
        if let Some(v) = env_first(&[
            "CONTROL_ACCESS_TOKEN",
            "CONTROL_API_TOKEN",
            "CONTROL_AUTH_TOKEN",
            "CONTROL_API_KEY",
            "CONTROL_TOKEN",
            "SENESCHAL_CONTROL_TOKEN",
            "SENESCHAL_CONTROL_ACCESS_TOKEN",
        ]) {
            self.control_access_token = v;
        }
        if let Ok(v) = env::var("CONTROL_ALLOWED_HOSTS") {
            self.control_allowed_hosts = parse_csv_env(&v);
        }
        if let Ok(v) = env::var("CONTROL_ALLOWED_ORIGINS") {
            self.control_allowed_origins = parse_csv_env(&v);
        }

        // Presentation Board (issue #47)
        if let Ok(v) = env::var("PRESENTATION_PORT") {
            self.presentation_port = Some(v.parse().context("Invalid PRESENTATION_PORT")?);
        }
        if let Ok(v) = env::var("PRESENTATION_HOST") {
            self.presentation_host = v;
        }
        if let Ok(v) = env::var("PRESENTATION_ACCESS_TOKEN") {
            self.presentation_access_token = v;
        }

        // Self-managed LLM process
        if let Ok(v) = env::var("LLM_SELF_MANAGED") {
            self.llm_self_managed = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("LLM_COMMAND") {
            self.llm_command = Some(v);
        }

        // DB
        if let Ok(v) = env::var("DB_PATH") {
            self.db_path = v;
        }

        // Cold Path Memory (S-DREAM)
        if let Ok(v) = env::var("S_DREAM_INTERVAL_SECS") {
            self.s_dream_interval_secs = v.parse().context("Invalid S_DREAM_INTERVAL_SECS")?;
        }
        if let Ok(v) = env::var("S_DREAM_ON_IDLE") {
            self.s_dream_on_idle = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("S_DREAM_IDLE_THRESHOLD_SECS") {
            self.s_dream_idle_threshold_secs =
                v.parse().context("Invalid S_DREAM_IDLE_THRESHOLD_SECS")?;
        }
        if let Ok(v) = env::var("S_DREAM_SCHEDULED_HOUR") {
            self.s_dream_scheduled_hour =
                Some(v.parse().context("Invalid S_DREAM_SCHEDULED_HOUR")?);
        }
        if let Ok(v) = env::var("S_DREAM_L2_MIN_MESSAGES") {
            self.s_dream_l2_min_messages = v.parse().context("Invalid S_DREAM_L2_MIN_MESSAGES")?;
        }
        if let Ok(v) = env::var("S_DREAM_JSONL_DIR") {
            self.s_dream_jsonl_dir = v;
        }

        // Apple Events
        if let Ok(v) = env::var("APPLE_EVENTS_ENABLED") {
            self.apple_events_enabled = v == "1" || v.to_lowercase() == "true";
        }

        // Durable scheduler (issue #58)
        if let Ok(v) = env::var("SCHEDULER_ENABLED") {
            self.scheduler_enabled = v == "1" || v.to_lowercase() == "true";
        }
        if let Ok(v) = env::var("SCHEDULER_POLL_MS") {
            self.scheduler_poll_ms = v.parse().context("Invalid SCHEDULER_POLL_MS")?;
        }
        if let Ok(v) = env::var("SCHEDULER_TIMEZONE") {
            self.scheduler_timezone = v;
        }
        if let Ok(v) = env::var("SCHEDULER_QUIET_HOURS") {
            self.scheduler_quiet_hours = v;
        }

        // Plugins
        if let Ok(v) = env::var("SENECHAL_PLUGINS") {
            self.plugins = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
        }
        if let Ok(v) = env::var("SENECHAL_ACTIVE_PLUGIN") {
            self.active_plugin = if v.is_empty() { None } else { Some(v) };
        }

        self.validate()
    }

    /// Validate the effective configuration independently of env loading.
    pub fn validate(&self) -> Result<()> {
        if self.llm_self_managed && self.llm_command.is_none() {
            anyhow::bail!("LLM_COMMAND must be set when LLM_SELF_MANAGED=1");
        }

        if !matches!(
            self.stt_provider.as_str(),
            "whisper" | "parakeet" | "speech" | "openai" | "nemotron"
        ) {
            anyhow::bail!(
                "Invalid STT_PROVIDER '{}'. Values: nemotron (queue-backed REST runtime), \
                 whisper, parakeet, speech, openai (legacy). \
                 Note: for TTS backends use TTS_PROVIDER (avspeech, kokoro, phonon, openai).",
                self.stt_provider
            );
        }

        if self.tts_provider == "phonon" {
            if self.phonon_model_dir.trim().is_empty() {
                anyhow::bail!("PHONON_MODEL_DIR must be set when TTS_PROVIDER=phonon");
            }
            if self.phonon_language.trim().is_empty() {
                anyhow::bail!("PHONON_LANGUAGE must be set when TTS_PROVIDER=phonon");
            }
            if self.phonon_voice.trim().is_empty() {
                anyhow::bail!("PHONON_VOICE must be set when TTS_PROVIDER=phonon");
            }
        }

        if let Some(hour) = self.s_dream_scheduled_hour
            && hour > 23
        {
            anyhow::bail!("Invalid S_DREAM_SCHEDULED_HOUR: {hour}. Must be between 0 and 23.");
        }

        if self.memory_budget_pct > 100 {
            anyhow::bail!(
                "Invalid MEMORY_BUDGET_PCT: {}. Must be between 0 and 100.",
                self.memory_budget_pct
            );
        }

        if self.device_controls_device_filter.len() > 512 {
            anyhow::bail!("DEVICE_CONTROLS_DEVICE_FILTER is too long (maximum 512 characters)");
        }
        if self
            .device_controls_device_filter
            .chars()
            .any(char::is_control)
        {
            anyhow::bail!("DEVICE_CONTROLS_DEVICE_FILTER must not contain control characters");
        }
        self.device_controls_bindings
            .validate()
            .map_err(|error| anyhow::anyhow!("Invalid DEVICE_CONTROLS_BINDINGS: {error}"))?;

        if !matches!(
            self.turn_policy.to_lowercase().as_str(),
            "legacy" | "command" | "conversation" | "dictation"
        ) {
            anyhow::bail!(
                "Invalid TURN_POLICY '{}'. Values: legacy, command, conversation, dictation.",
                self.turn_policy
            );
        }
        if !matches!(
            self.interruption_mode.to_lowercase().as_str(),
            "vad" | "adaptive"
        ) {
            anyhow::bail!(
                "Invalid INTERRUPTION_MODE '{}'. Values: vad, adaptive.",
                self.interruption_mode
            );
        }
        if !(0.0..=1.0).contains(&self.turn_eot_p_high)
            || !(0.0..=1.0).contains(&self.turn_eot_p_low)
            || self.turn_eot_p_high < self.turn_eot_p_low
        {
            anyhow::bail!(
                "Invalid TURN_EOT_P_HIGH/TURN_EOT_P_LOW ({}/{}): must be in 0..=1 with high >= low.",
                self.turn_eot_p_high,
                self.turn_eot_p_low
            );
        }
        if self.turn_commit_grace_ms > self.turn_max_hold_ms {
            anyhow::bail!(
                "TURN_COMMIT_GRACE_MS ({}) must not exceed TURN_MAX_HOLD_MS ({}).",
                self.turn_commit_grace_ms,
                self.turn_max_hold_ms
            );
        }
        if self.speculation_min_words == 0 {
            anyhow::bail!("SPECULATION_MIN_WORDS must be at least 1.");
        }

        // Deep Worker (issue #236): the mode must always be valid; the endpoint
        // fields are only required when the worker is enabled.
        if !matches!(
            self.deep_worker_thinking_mode.as_str(),
            "external" | "inline"
        ) {
            anyhow::bail!(
                "Invalid DEEP_WORKER_THINKING_MODE '{}' (expected 'external' or 'inline')",
                self.deep_worker_thinking_mode
            );
        }
        if !matches!(
            self.llm_thinking_style.as_str(),
            "auto" | "kwargs" | "effort" | "ollama" | "none" | "inline"
        ) {
            anyhow::bail!(
                "Invalid LLM_THINKING_STYLE '{}' (expected auto|kwargs|effort|ollama|none)",
                self.llm_thinking_style
            );
        }
        if !matches!(
            self.deep_worker_thinking_style.as_str(),
            "auto" | "kwargs" | "effort" | "ollama" | "none" | "inline"
        ) {
            anyhow::bail!(
                "Invalid DEEP_WORKER_THINKING_STYLE '{}' (expected auto|kwargs|effort|ollama|none)",
                self.deep_worker_thinking_style
            );
        }
        if self.deep_worker_enabled
            && (self.deep_worker_url.is_empty() || self.deep_worker_model.is_empty())
        {
            anyhow::bail!(
                "DEEP_WORKER_URL and DEEP_WORKER_MODEL must be set when DEEP_WORKER_ENABLED=1"
            );
        }

        // Presentation Board (issue #47): loopback by default, and enabling it
        // requires a non-trivial access token. The token is a secret and is
        // deliberately excluded from the Settings allow-list.
        if self.presentation_host.parse::<std::net::IpAddr>().is_err() {
            anyhow::bail!(
                "Invalid PRESENTATION_HOST '{}': expected an IP address such as 127.0.0.1 or 0.0.0.0",
                self.presentation_host
            );
        }
        if let Some(port) = self.presentation_port {
            if port == 0 {
                anyhow::bail!("PRESENTATION_PORT must be between 1 and 65535");
            }
            if self.control_port == Some(port) || self.ws_port == Some(port) {
                anyhow::bail!(
                    "PRESENTATION_PORT {port} must be different from CONTROL_PORT and WS_PORT"
                );
            }
            let token = &self.presentation_access_token;
            if token.trim() != token {
                anyhow::bail!("PRESENTATION_ACCESS_TOKEN must not have surrounding whitespace");
            }
            if token.len() < 32 {
                anyhow::bail!(
                    "PRESENTATION_ACCESS_TOKEN must be at least 32 characters when PRESENTATION_PORT is set"
                );
            }
            if token.chars().any(char::is_control) {
                anyhow::bail!("PRESENTATION_ACCESS_TOKEN must not contain control characters");
            }
        }

        self.validate_scheduler_config()?;
        // Control API security (issue #52): loopback by default and a
        // mandatory long-lived token whenever the port is enabled.
        if self.control_host.parse::<std::net::IpAddr>().is_err() {
            anyhow::bail!(
                "Invalid CONTROL_HOST '{}': expected an IP address such as 127.0.0.1 or 0.0.0.0",
                self.control_host
            );
        }
        if self.ws_host.parse::<std::net::IpAddr>().is_err() {
            anyhow::bail!(
                "Invalid WS_HOST '{}': expected an IP address such as 127.0.0.1 or 0.0.0.0",
                self.ws_host
            );
        }
        if let Some(port) = self.control_port {
            if port == 0 {
                anyhow::bail!("CONTROL_PORT must be between 1 and 65535");
            }
            if self.ws_port == Some(port) || self.presentation_port == Some(port) {
                anyhow::bail!(
                    "CONTROL_PORT {port} must be different from WS_PORT and PRESENTATION_PORT"
                );
            }
            let token = &self.control_access_token;
            if token.trim() != token {
                anyhow::bail!("CONTROL_ACCESS_TOKEN must not have surrounding whitespace");
            }
            if token.len() < 32 {
                anyhow::bail!(
                    "CONTROL_ACCESS_TOKEN must be at least 32 characters when CONTROL_PORT is set"
                );
            }
            if token.chars().any(char::is_control) {
                anyhow::bail!("CONTROL_ACCESS_TOKEN must not contain control characters");
            }
        } else if !self.control_access_token.is_empty()
            && (self.control_access_token.trim() != self.control_access_token
                || self.control_access_token.len() < 32
                || self.control_access_token.chars().any(char::is_control))
        {
            anyhow::bail!("CONTROL_ACCESS_TOKEN is invalid (minimum 32 clean characters)");
        }
        if let Some(port) = self.ws_port {
            if port == 0 {
                anyhow::bail!("WS_PORT must be between 1 and 65535");
            }
            if self.control_port == Some(port) || self.presentation_port == Some(port) {
                anyhow::bail!(
                    "WS_PORT {port} must be different from CONTROL_PORT and PRESENTATION_PORT"
                );
            }
            let token = &self.ws_access_token;
            if token.trim() != token {
                anyhow::bail!("WS_ACCESS_TOKEN must not have surrounding whitespace");
            }
            if token.len() < 32 {
                anyhow::bail!("WS_ACCESS_TOKEN must be at least 32 characters when WS_PORT is set");
            }
            if token.chars().any(char::is_control) {
                anyhow::bail!("WS_ACCESS_TOKEN must not contain control characters");
            }
            if self.ws_max_frame_bytes == 0 || self.ws_max_frame_bytes > 4 * 1024 * 1024 {
                anyhow::bail!("WS_MAX_FRAME_BYTES must be between 1 and 4194304");
            }
            if self.ws_max_message_bytes == 0 || self.ws_max_message_bytes > 4 * 1024 * 1024 {
                anyhow::bail!("WS_MAX_MESSAGE_BYTES must be between 1 and 4194304");
            }
            if !(1..=300).contains(&self.ws_preauth_timeout_secs) {
                anyhow::bail!("WS_PREAUTH_TIMEOUT_SECS must be between 1 and 300");
            }
        } else if !self.ws_access_token.is_empty()
            && (self.ws_access_token.trim() != self.ws_access_token
                || self.ws_access_token.len() < 32
                || self.ws_access_token.chars().any(char::is_control))
        {
            anyhow::bail!("WS_ACCESS_TOKEN is invalid (minimum 32 clean characters)");
        }

        self.validate_buzz_config()?;
        Ok(())
    }

    /// Validate the scheduler block. Called by `validate()` and at startup so a
    /// bad timezone/window fails fast with an actionable message.
    pub fn validate_scheduler_config(&self) -> Result<()> {
        if !(50..=60_000).contains(&self.scheduler_poll_ms) {
            anyhow::bail!("SCHEDULER_POLL_MS must be between 50 and 60000");
        }
        if chrono_tz::Tz::from_str(self.scheduler_timezone.trim()).is_err() {
            anyhow::bail!(
                "Invalid SCHEDULER_TIMEZONE '{}': expected an IANA timezone such as UTC or Europe/Madrid",
                self.scheduler_timezone
            );
        }
        let quiet = self.scheduler_quiet_hours.trim();
        if !quiet.is_empty() {
            let Some((start, end)) = quiet.split_once('-') else {
                anyhow::bail!(
                    "Invalid SCHEDULER_QUIET_HOURS '{}': expected HH:MM-HH:MM",
                    self.scheduler_quiet_hours
                );
            };
            for part in [start, end] {
                let Some((hour, minute)) = part.trim().split_once(':') else {
                    anyhow::bail!(
                        "Invalid SCHEDULER_QUIET_HOURS '{}': expected HH:MM-HH:MM",
                        self.scheduler_quiet_hours
                    );
                };
                let hour: u32 = hour.parse().context("Invalid SCHEDULER_QUIET_HOURS hour")?;
                let minute: u32 = minute
                    .parse()
                    .context("Invalid SCHEDULER_QUIET_HOURS minute")?;
                if hour > 23 || minute > 59 {
                    anyhow::bail!(
                        "Invalid SCHEDULER_QUIET_HOURS '{}': hour must be 0-23 and minute 0-59",
                        self.scheduler_quiet_hours
                    );
                }
            }
        }
        Ok(())
    }

    /// Validate the Buzz block independently so startup can disable the
    /// integration with an actionable warning instead of aborting the voice
    /// pipeline.
    pub fn validate_buzz_config(&self) -> Result<()> {
        if self.buzz_catch_up_max_age_secs > 86_400 {
            anyhow::bail!("BUZZ_CATCH_UP_MAX_AGE_SECS must be at most 86400");
        }
        if !(1..=8).contains(&self.buzz_max_inbound_concurrency) {
            anyhow::bail!("BUZZ_MAX_INBOUND_CONCURRENCY must be between 1 and 8");
        }
        if !(1..=60).contains(&self.buzz_rate_limit_per_minute) {
            anyhow::bail!("BUZZ_RATE_LIMIT_PER_MINUTE must be between 1 and 60");
        }

        let mut aliases = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        for channel in &self.buzz_channels {
            let alias = channel.alias.trim();
            if alias.is_empty()
                || alias.len() > 64
                || !alias
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                anyhow::bail!(
                    "Invalid Buzz channel alias '{}' (use 1-64 ASCII letters, digits, '-' or '_')",
                    channel.alias
                );
            }
            if channel.alias != alias {
                anyhow::bail!(
                    "Buzz channel alias '{}' must not have surrounding whitespace",
                    channel.alias
                );
            }
            if uuid::Uuid::parse_str(channel.id.trim()).is_err() {
                anyhow::bail!(
                    "Buzz channel '{}' has invalid UUID '{}'",
                    channel.alias,
                    channel.id
                );
            }
            if !channel.subscribe && !channel.send {
                anyhow::bail!(
                    "Buzz channel '{}' must enable subscribe, send, or both",
                    channel.alias
                );
            }
            if !aliases.insert(alias.to_ascii_lowercase()) {
                anyhow::bail!("Duplicate Buzz channel alias '{}'", channel.alias);
            }
            if !ids.insert(channel.id.trim().to_owned()) {
                anyhow::bail!("Duplicate Buzz channel UUID '{}'", channel.id);
            }
        }

        for sender in &self.buzz_allowed_senders {
            let sender = sender.trim();
            let hex = sender.len() == 64 && sender.chars().all(|c| c.is_ascii_hexdigit());
            if !(hex || sender.starts_with("npub1")) {
                anyhow::bail!(
                    "Invalid Buzz sender pubkey '{sender}' (expected 64-char hex or npub1...)"
                );
            }
        }

        if self.buzz_enabled {
            if self.buzz_relay_url.trim().is_empty() {
                anyhow::bail!("BUZZ_RELAY_URL must be set when BUZZ_ENABLED=1");
            }
            let relay = self.buzz_relay_url.trim().to_ascii_lowercase();
            let secure = relay.starts_with("wss://");
            let local_ws = relay.starts_with("ws://")
                && (relay.contains("://localhost")
                    || relay.contains("://127.0.0.1")
                    || relay.contains("://[::1]"));
            if !secure && !(local_ws || self.buzz_allow_insecure_ws) {
                anyhow::bail!(
                    "BUZZ_RELAY_URL must use wss:// (ws:// requires loopback or BUZZ_ALLOW_INSECURE_WS=1)"
                );
            }
            if !(relay.starts_with("wss://") || relay.starts_with("ws://")) {
                anyhow::bail!("BUZZ_RELAY_URL must be a WebSocket URL");
            }
            if self.buzz_private_key_env.trim().is_empty() {
                anyhow::bail!("BUZZ_PRIVATE_KEY_ENV must name an environment variable");
            }
            if self.buzz_channels.is_empty() {
                anyhow::bail!("BUZZ_ENABLED=1 requires at least one Buzz channel");
            }
            if self.buzz_channels.iter().any(|c| c.subscribe)
                && self.buzz_allowed_senders.is_empty()
            {
                anyhow::bail!(
                    "Subscribed Buzz channels require BUZZ_ALLOWED_SENDERS so unattended channel messages cannot direct the concierge"
                );
            }
            if self.buzz_channels.iter().any(|c| c.subscribe) && !self.deep_worker_enabled {
                anyhow::bail!(
                    "Buzz inbound subscriptions require DEEP_WORKER_ENABLED=1 (the concierge owns those tasks)"
                );
            }
        }

        Ok(())
    }

    pub fn samples_per_chunk(&self) -> usize {
        (self.sample_rate as usize * self.chunk_ms as usize) / 1000
    }

    /// All configured wake words (issue #228). Never empty: a blank
    /// `wake_word` falls back to the "seneschal" default.
    pub fn wake_words(&self) -> Vec<String> {
        let words = parse_wake_words(&self.wake_word);
        if words.is_empty() {
            vec!["seneschal".to_string()]
        } else {
            words
        }
    }

    /// Primary wake word — the first configured one — used as the bot's name
    /// in the LLM system prompt.
    pub fn primary_wake_word(&self) -> &str {
        self.wake_word
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("seneschal")
    }

    /// True when `text` contains any configured wake word (case-insensitive
    /// substring match).
    pub fn has_wake_word(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.wake_words()
            .into_iter()
            .any(|w| text.contains(&w.to_lowercase()))
    }
}

#[cfg(test)]
impl Config {
    /// Config built from the embedded defaults only (no env, no cwd file).
    /// Used by unit tests that need a fully-populated `Config`.
    pub(crate) fn test_defaults() -> Self {
        Self::embedded_defaults()
    }
}

impl Config {
    /// Config built from the embedded defaults only (no env, no cwd file).
    /// Useful for API/service tests that must not touch the host config file.
    pub fn embedded_defaults() -> Self {
        toml::from_str(DEFAULT_CONFIG_TOML).expect("embedded config must deserialize")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_file_present_wins_over_existing_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SENESCHAL.md");
        std::fs::write(&path, "# Rol\nSaludos\n\n").unwrap();

        let mut config = Config::embedded_defaults();
        config.llm_system_prompt = "old prompt".to_string();
        config.apply_system_prompt_file_from(&path).unwrap();

        assert_eq!(config.llm_system_prompt, "# Rol\nSaludos\n\n");
    }

    #[test]
    fn missing_system_prompt_file_keeps_existing_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SENESCHAL.md");

        let mut config = Config::embedded_defaults();
        config.llm_system_prompt = "old prompt".to_string();
        config.apply_system_prompt_file_from(&path).unwrap();

        assert_eq!(config.llm_system_prompt, "old prompt");
    }

    #[test]
    fn empty_system_prompt_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SENESCHAL.md");
        std::fs::write(&path, "  \n").unwrap();

        let mut config = Config::embedded_defaults();
        let err = config.apply_system_prompt_file_from(&path).unwrap_err();

        assert!(err.to_string().contains("empty"), "unexpected error: {err}");
    }

    #[test]
    fn system_prompt_file_normalizes_crlf_and_bom() {
        assert_eq!(
            normalize_system_prompt("\u{feff}# Rol\r\nHola\r"),
            "# Rol\nHola\n"
        );
    }

    #[test]
    fn system_prompt_file_prefers_local_over_config_dir() {
        let local = tempfile::tempdir().unwrap();
        let installed = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join("SENESCHAL.md"), "local prompt").unwrap();
        std::fs::write(installed.path().join("SENESCHAL.md"), "installed prompt").unwrap();

        let mut config = Config::embedded_defaults();
        config
            .apply_system_prompt_file_in(local.path(), Some(installed.path()))
            .unwrap();

        assert_eq!(config.llm_system_prompt, "local prompt");
    }

    #[test]
    fn system_prompt_file_falls_back_to_config_dir_when_local_missing() {
        let local = tempfile::tempdir().unwrap();
        let installed = tempfile::tempdir().unwrap();
        std::fs::write(installed.path().join("SENESCHAL.md"), "installed prompt").unwrap();

        let mut config = Config::embedded_defaults();
        config
            .apply_system_prompt_file_in(local.path(), Some(installed.path()))
            .unwrap();

        assert_eq!(config.llm_system_prompt, "installed prompt");
    }

    #[test]
    fn phonon_defaults_are_local_and_safe_without_a_catalog() {
        let config = Config::embedded_defaults();
        assert_eq!(config.phonon_model_dir, "models/phonon-40m-es");
        assert_eq!(config.phonon_voice_catalog, "");
        assert_eq!(config.phonon_language, "es");
        assert_eq!(config.phonon_voice, "default");
    }

    #[test]
    fn phonon_requires_a_model_directory_when_selected() {
        let mut config = Config::embedded_defaults();
        config.tts_provider = "phonon".to_string();
        config.phonon_model_dir.clear();
        assert!(config.validate().is_err());
        config.phonon_model_dir = "models/phonon-40m-es".to_string();
        config.phonon_language.clear();
        assert!(config.validate().is_err());
        config.phonon_language = "es".to_string();
        config.phonon_voice.clear();
        assert!(config.validate().is_err());
        config.phonon_voice = "Iker".to_string();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn tts_provider_defaults_to_a_compiled_backend() {
        let actual = Config::embedded_defaults().tts_provider;
        let compiled = if cfg!(target_os = "macos") {
            ["avspeech", "kokoro", "phonon", "openai"]
        } else {
            ["kokoro", "phonon", "openai", "avspeech"]
        };
        let selected = compiled.iter().copied().find(|candidate| match *candidate {
            "avspeech" => cfg!(feature = "avspeech"),
            "kokoro" => cfg!(feature = "kokoro"),
            "phonon" => cfg!(feature = "phonon"),
            "openai" => cfg!(feature = "openai-tts"),
            _ => false,
        });
        match selected {
            Some(expected) => assert_eq!(actual, expected),
            None => {
                let fallback = if cfg!(target_os = "macos") {
                    "avspeech"
                } else {
                    "kokoro"
                };
                assert_eq!(actual, fallback);
            }
        }
    }

    #[test]
    fn embedded_defaults_are_neutral_and_compiled() {
        let config = Config::embedded_defaults();
        let raw = DEFAULT_CONFIG_TOML.to_ascii_lowercase();
        for forbidden in [
            "tesla",
            "altman",
            concat!("al", "fred"),
            concat!("jar", "vis"),
            "daniel",
            "danielvela",
            "tail4c7b1f",
            ".ts.net",
            "vieta",
        ] {
            assert!(
                !raw.contains(forbidden),
                "default config contains {forbidden}"
            );
        }
        assert_eq!(config.stt_provider, "whisper");
        assert!(config.agents.is_empty());
        assert_eq!(config.llm_url, "http://127.0.0.1:8000");
        assert_eq!(config.llm_model, "local-model");
        assert_eq!(config.audio_input_device, None);
        assert_eq!(config.audio_output_device, None);
        assert!(config.llm_system_prompt.contains("Seneschal"));
        assert!(!config.llm_system_prompt.contains("señor"));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn neutral_prompt_follows_language_and_optional_name() {
        let es = neutral_system_prompt("es", Some("Lucía"));
        assert!(es.contains("Eres Seneschal"));
        assert!(es.contains("Lucía"));
        assert!(!es.to_ascii_lowercase().contains("señor"));
        let en = neutral_system_prompt("en", Some("Alex"));
        assert!(en.contains("You are Seneschal"));
        assert!(en.contains("Alex"));
        let anon = neutral_system_prompt("es", None);
        assert!(!anon.contains("Daniel"));
        assert!(anon.contains("idioma del usuario"));
    }

    #[test]
    fn turn_overlap_is_opt_in_and_environment_overridable() {
        use temp_env::with_vars;
        with_vars([("TURN_OVERLAP_ASR_GRACE", None::<&str>)], || {
            let config = Config::from_env().unwrap();
            assert!(!config.turn_overlap_asr_grace);
        });
        with_vars([("TURN_OVERLAP_ASR_GRACE", Some("1"))], || {
            let config = Config::from_env().unwrap();
            assert!(config.turn_overlap_asr_grace);
        });
        with_vars([("TURN_OVERLAP_ASR_GRACE", Some("false"))], || {
            let config = Config::from_env().unwrap();
            assert!(!config.turn_overlap_asr_grace);
        });
    }

    #[test]
    fn turn_taking_defaults_disable_listener_signals_and_ema() {
        let config = Config::embedded_defaults();
        // Conservative defaults until corpus evidence approves conversational/
        // adaptive behavior and audio EOT activation.
        assert_eq!(config.turn_policy, "legacy");
        assert_eq!(config.turn_commit_grace_ms, 2_000);
        assert_eq!(config.turn_max_hold_ms, 3_500);
        assert_eq!(config.interruption_mode, "vad");
        assert!(!config.eot_activation_enabled);
        assert_eq!(config.turn_backchannel_ms, 0);
        assert!(!config.backchannel_enabled);
        assert!(!config.turn_reengage_enabled);
        assert!(!config.turn_adaptive_enabled);
    }

    #[test]
    fn eot_activation_defaults_off_and_requires_explicit_env() {
        use temp_env::with_vars;
        assert!(!Config::embedded_defaults().eot_activation_enabled);
        with_vars([("EOT_ACTIVATION_ENABLED", Some("1"))], || {
            let config = Config::from_env().unwrap();
            assert!(config.eot_activation_enabled);
        });
        with_vars([("EOT_ACTIVATION_ENABLED", Some("0"))], || {
            let config = Config::from_env().unwrap();
            assert!(!config.eot_activation_enabled);
        });
    }

    #[test]
    fn streaming_cascade_defaults_and_environment_are_bounded() {
        use temp_env::with_vars;
        let config = Config::embedded_defaults();
        assert!(config.stt_realtime_partials);
        assert!(config.speculation_enabled);
        assert_eq!(config.speculation_min_words, 2);
        assert_eq!(config.speculation_stall_ms, 450);
        assert_eq!(config.speculation_timeout_ms, 3_000);
        assert!(config.speculation_pre_synth);
        assert_eq!(config.stt_live_interval_ms, 300);

        with_vars(
            [
                ("STT_REALTIME_PARTIALS", Some("0")),
                ("SPECULATION_ENABLED", Some("false")),
                ("SPECULATION_MIN_WORDS", Some("3")),
                ("SPECULATION_STALL_MS", Some("250")),
                ("SPECULATION_TIMEOUT_MS", Some("1500")),
                ("SPECULATION_PRE_SYNTH", Some("0")),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!(!config.stt_realtime_partials);
                assert!(!config.speculation_enabled);
                assert_eq!(config.speculation_min_words, 3);
                assert_eq!(config.speculation_stall_ms, 250);
                assert_eq!(config.speculation_timeout_ms, 1_500);
                assert!(!config.speculation_pre_synth);
            },
        );

        let mut config = Config::embedded_defaults();
        config.speculation_min_words = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn turn_taking_validation_rejects_invalid_policy_mode_and_bounds() {
        let mut config = Config::embedded_defaults();
        config.turn_policy = "unknown".into();
        assert!(config.validate().is_err());

        let mut config = Config::embedded_defaults();
        config.interruption_mode = "sometimes".into();
        assert!(config.validate().is_err());

        let mut config = Config::embedded_defaults();
        config.turn_eot_p_high = 0.2;
        config.turn_eot_p_low = 0.8;
        assert!(config.validate().is_err());

        let mut config = Config::embedded_defaults();
        config.turn_commit_grace_ms = 5_000;
        config.turn_max_hold_ms = 3_000;
        assert!(config.validate().is_err());
    }

    #[test]
    fn stt_upload_tail_defaults_to_full_and_is_environment_overridable() {
        use temp_env::with_vars;
        with_vars([("STT_UPLOAD_MAX_TAIL_MS", None::<&str>)], || {
            let config = Config::from_env().unwrap();
            assert_eq!(config.stt_upload_max_tail_ms, None);
        });
        with_vars([("STT_UPLOAD_MAX_TAIL_MS", Some("300"))], || {
            let config = Config::from_env().unwrap();
            assert_eq!(config.stt_upload_max_tail_ms, Some(300));
        });
        with_vars([("STT_UPLOAD_MAX_TAIL_MS", Some("full"))], || {
            let config = Config::from_env().unwrap();
            assert_eq!(config.stt_upload_max_tail_ms, None);
        });
        with_vars([("STT_UPLOAD_MAX_TAIL_MS", Some("nope"))], || {
            assert!(Config::from_env().is_err());
        });
    }

    #[test]
    fn speaker_enabled_defaults_true() {
        use temp_env::with_vars;
        // Clear ambient overrides so the assertion tracks the embedded config.
        with_vars([("SPEAKER_ENABLED", None::<&str>)], || {
            let config = Config::from_env().unwrap();
            assert!(config.speaker_enabled);
        });
    }

    #[test]
    fn speaker_enabled_false_via_env_zero() {
        use temp_env::with_vars;
        with_vars([("SPEAKER_ENABLED", Some("0"))], || {
            let config = Config::from_env().unwrap();
            assert!(!config.speaker_enabled);
        });
    }

    #[test]
    fn speaker_enabled_false_via_env_false() {
        use temp_env::with_vars;
        with_vars([("SPEAKER_ENABLED", Some("false"))], || {
            let config = Config::from_env().unwrap();
            assert!(!config.speaker_enabled);
        });
    }

    #[test]
    fn speaker_enabled_true_via_env_one() {
        use temp_env::with_vars;
        with_vars([("SPEAKER_ENABLED", Some("1"))], || {
            let config = Config::from_env().unwrap();
            assert!(config.speaker_enabled);
        });
    }

    #[test]
    fn speaker_enabled_true_via_env_true() {
        use temp_env::with_vars;
        with_vars([("SPEAKER_ENABLED", Some("true"))], || {
            let config = Config::from_env().unwrap();
            assert!(config.speaker_enabled);
        });
    }

    #[test]
    fn llm_extraction_max_tokens_from_env() {
        use temp_env::with_vars;
        with_vars([("LLM_EXTRACTION_MAX_TOKENS", Some("8192"))], || {
            let config = Config::from_env().unwrap();
            assert_eq!(config.llm_extraction_max_tokens, 8192);
        });
    }

    #[test]
    fn llm_sampling_params_from_env() {
        use temp_env::with_vars;
        with_vars(
            [
                ("LLM_TOP_P", Some("0.95")),
                ("LLM_TOP_K", Some("50")),
                ("LLM_MIN_P", Some("0.05")),
                ("LLM_PRESENCE_PENALTY", Some("0.5")),
                ("LLM_REPETITION_PENALTY", Some("1.2")),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!((config.llm_top_p - 0.95).abs() < 1e-6);
                assert_eq!(config.llm_top_k, 50);
                assert!((config.llm_min_p - 0.05).abs() < 1e-6);
                assert!((config.llm_presence_penalty - 0.5).abs() < 1e-6);
                assert!((config.llm_repetition_penalty - 1.2).abs() < 1e-6);
            },
        );
    }

    #[test]
    fn llm_sampling_params_defaults() {
        use temp_env::with_vars;
        // Unset the env override so the assertion tracks the embedded config.
        with_vars([("LLM_MODEL", None::<&str>)], || {
            let config = Config::from_env().unwrap();
            // Defaults from embedded seneschal.default.toml
            assert!((config.llm_top_p - 0.95).abs() < 1e-6);
            assert_eq!(config.llm_top_k, 20);
            assert!((config.llm_min_p - 0.0).abs() < 1e-6);
            assert!((config.llm_presence_penalty - 0.0).abs() < 1e-6);
            assert!((config.llm_repetition_penalty - 1.0).abs() < 1e-6);
            assert_eq!(config.llm_model, "local-model");
            assert!((config.llm_temperature - 1.0).abs() < 1e-6);
        });
    }

    // ── Deep Worker (issue #236) ───────────────────────────────────────────

    #[test]
    fn deep_worker_defaults_disabled() {
        use temp_env::with_vars;
        // Clear ambient overrides so the assertion tracks the embedded config.
        with_vars(
            [
                ("DEEP_WORKER_ENABLED", None::<&str>),
                ("DEEP_WORKER_THINKING_MODE", None),
                ("DEEP_WORKER_THINKING", None),
                ("DEEP_WORKER_MAX_ITERATIONS", None),
                ("DEEP_WORKER_TIMEOUT_MS", None),
                ("DEEP_WORKER_VISION_ENABLED", None),
                ("DEEP_WORKER_MAX_TOKENS", None),
                ("BUZZ_ENABLED", None),
                ("BUZZ_RELAY_URL", None),
                ("BUZZ_PRIVATE_KEY_ENV", None),
                ("BUZZ_ALLOW_INSECURE_WS", None),
                ("BUZZ_ALLOWED_SENDERS", None),
                ("BUZZ_CHANNELS", None),
                ("BUZZ_CATCH_UP_MAX_AGE_SECS", None),
                ("BUZZ_MAX_INBOUND_CONCURRENCY", None),
                ("BUZZ_RATE_LIMIT_PER_MINUTE", None),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!(!config.deep_worker_enabled);
                assert_eq!(config.deep_worker_thinking_mode, "external");
                assert!(config.deep_worker_thinking);
                assert_eq!(config.deep_worker_max_iterations, 10);
                assert_eq!(config.deep_worker_timeout_ms, 300_000);
                assert!(!config.deep_worker_vision_enabled);
                assert_eq!(config.deep_worker_max_tokens, 8192);
            },
        );
    }

    #[test]
    fn deep_worker_env_overrides() {
        use temp_env::with_vars;
        with_vars(
            [
                ("DEEP_WORKER_ENABLED", Some("1")),
                ("DEEP_WORKER_URL", Some("http://127.0.0.1:8006")),
                ("DEEP_WORKER_MODEL", Some("qwen3-dense")),
                ("DEEP_WORKER_API_KEY", Some("secret")),
                ("DEEP_WORKER_THINKING", Some("0")),
                ("DEEP_WORKER_THINKING_MODE", Some("inline")),
                ("DEEP_WORKER_MAX_TOKENS", Some("1024")),
                ("DEEP_WORKER_TEMPERATURE", Some("0.2")),
                ("DEEP_WORKER_TOP_P", Some("0.9")),
                ("DEEP_WORKER_TOP_K", Some("40")),
                ("DEEP_WORKER_MIN_P", Some("0.05")),
                ("DEEP_WORKER_PRESENCE_PENALTY", Some("0.5")),
                ("DEEP_WORKER_REPETITION_PENALTY", Some("1.1")),
                ("DEEP_WORKER_MAX_ITERATIONS", Some("6")),
                ("DEEP_WORKER_TIMEOUT_MS", Some("60000")),
                ("DEEP_WORKER_VISION_ENABLED", Some("true")),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!(config.deep_worker_enabled);
                assert_eq!(config.deep_worker_url, "http://127.0.0.1:8006");
                assert_eq!(config.deep_worker_model, "qwen3-dense");
                assert_eq!(config.deep_worker_api_key, "secret");
                assert!(!config.deep_worker_thinking);
                assert_eq!(config.deep_worker_thinking_mode, "inline");
                assert_eq!(config.deep_worker_max_tokens, 1024);
                assert!((config.deep_worker_temperature - 0.2).abs() < 1e-6);
                assert!((config.deep_worker_top_p - 0.9).abs() < 1e-6);
                assert_eq!(config.deep_worker_top_k, 40);
                assert!((config.deep_worker_min_p - 0.05).abs() < 1e-6);
                assert!((config.deep_worker_presence_penalty - 0.5).abs() < 1e-6);
                assert!((config.deep_worker_repetition_penalty - 1.1).abs() < 1e-6);
                assert_eq!(config.deep_worker_max_iterations, 6);
                assert_eq!(config.deep_worker_timeout_ms, 60_000);
                assert!(config.deep_worker_vision_enabled);
            },
        );
    }

    #[test]
    fn deep_worker_enabled_requires_endpoint() {
        use temp_env::with_vars;
        with_vars(
            [
                ("DEEP_WORKER_ENABLED", Some("1")),
                ("DEEP_WORKER_URL", Some("")),
                ("DEEP_WORKER_MODEL", Some("")),
            ],
            || {
                let err = Config::from_env().unwrap_err();
                assert!(err.to_string().contains("DEEP_WORKER_URL"));
            },
        );
    }

    #[test]
    fn deep_worker_invalid_thinking_mode_rejected() {
        use temp_env::with_vars;
        with_vars([("DEEP_WORKER_THINKING_MODE", Some("bogus"))], || {
            let err = Config::from_env().unwrap_err();
            assert!(err.to_string().contains("DEEP_WORKER_THINKING_MODE"));
        });
    }

    #[test]
    fn thinking_style_defaults_and_env() {
        use temp_env::with_vars;
        with_vars(
            [
                ("LLM_THINKING_STYLE", None::<&str>),
                ("DEEP_WORKER_THINKING_STYLE", None),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert_eq!(config.llm_thinking_style, "auto");
                assert_eq!(config.deep_worker_thinking_style, "auto");
            },
        );
        with_vars(
            [
                ("LLM_THINKING_STYLE", Some("EFFORT")),
                ("DEEP_WORKER_THINKING_STYLE", Some("Ollama")),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert_eq!(config.llm_thinking_style, "effort");
                assert_eq!(config.deep_worker_thinking_style, "ollama");
            },
        );
    }

    #[test]
    fn invalid_thinking_style_rejected() {
        use temp_env::with_vars;
        with_vars([("LLM_THINKING_STYLE", Some("telepatia"))], || {
            let err = Config::from_env().unwrap_err();
            assert!(err.to_string().contains("LLM_THINKING_STYLE"));
        });
        with_vars([("DEEP_WORKER_THINKING_STYLE", Some("magic"))], || {
            let err = Config::from_env().unwrap_err();
            assert!(err.to_string().contains("DEEP_WORKER_THINKING_STYLE"));
        });
    }

    #[test]
    fn thinking_with_tools_env() {
        use temp_env::with_vars;
        // Clear the ambient override so the first block tracks the default.
        with_vars([("LLM_THINKING_WITH_TOOLS", None::<&str>)], || {
            let config = Config::from_env().unwrap();
            assert!(!config.llm_thinking_with_tools);
        });
        with_vars([("LLM_THINKING_WITH_TOOLS", Some("1"))], || {
            let config = Config::from_env().unwrap();
            assert!(config.llm_thinking_with_tools);
        });
        with_vars([("LLM_THINKING_WITH_TOOLS", Some("false"))], || {
            let config = Config::from_env().unwrap();
            assert!(!config.llm_thinking_with_tools);
        });
    }

    #[test]
    fn deep_worker_disabled_with_empty_endpoint_is_valid() {
        use temp_env::with_vars;
        with_vars(
            [
                ("DEEP_WORKER_ENABLED", None::<&str>),
                ("DEEP_WORKER_URL", None),
                ("BUZZ_ENABLED", None),
                ("BUZZ_RELAY_URL", None),
                ("BUZZ_PRIVATE_KEY_ENV", None),
                ("BUZZ_ALLOW_INSECURE_WS", None),
                ("BUZZ_ALLOWED_SENDERS", None),
                ("BUZZ_CHANNELS", None),
                ("BUZZ_CATCH_UP_MAX_AGE_SECS", None),
                ("BUZZ_MAX_INBOUND_CONCURRENCY", None),
                ("BUZZ_RATE_LIMIT_PER_MINUTE", None),
            ],
            || {
                // Default state: disabled with empty endpoint — must not error.
                let config = Config::from_env().unwrap();
                assert!(!config.deep_worker_enabled);
                assert!(config.deep_worker_url.is_empty());
            },
        );
    }

    #[test]
    fn parse_wake_words_single() {
        assert_eq!(parse_wake_words("seneschal"), vec!["seneschal"]);
    }

    #[test]
    fn parse_wake_words_splits_and_trims() {
        assert_eq!(
            parse_wake_words("Seneschal, Senescal"),
            vec!["Seneschal".to_string(), "Senescal".to_string()]
        );
    }

    #[test]
    fn parse_wake_words_drops_empty_entries() {
        assert_eq!(
            parse_wake_words("seneschal,, ,senescal,"),
            vec!["seneschal".to_string(), "senescal".to_string()]
        );
    }

    #[test]
    fn parse_wake_words_dedupes_case_insensitively() {
        assert_eq!(
            parse_wake_words("seneschal, Seneschal, SENESCHAL"),
            vec!["seneschal".to_string()]
        );
    }

    #[test]
    fn parse_wake_words_blank_is_empty() {
        assert!(parse_wake_words("   ").is_empty());
    }

    #[test]
    fn wake_word_multiple_via_env() {
        use temp_env::with_vars;
        with_vars([("WAKE_WORD", Some("seneschal,senescal"))], || {
            let config = Config::from_env().unwrap();
            assert_eq!(
                config.wake_words(),
                vec!["seneschal".to_string(), "senescal".to_string()]
            );
            assert_eq!(config.primary_wake_word(), "seneschal");
            assert!(config.has_wake_word("SENESCAL, dime la hora"));
            assert!(config.has_wake_word("Seneschal, ¿qué hora es?"));
            assert!(!config.has_wake_word("hola, ¿cómo estás?"));
        });
    }

    #[test]
    fn wake_word_single_via_env_still_works() {
        use temp_env::with_vars;
        with_vars([("WAKE_WORD", Some("seneschal"))], || {
            let config = Config::from_env().unwrap();
            assert_eq!(config.wake_words(), vec!["seneschal".to_string()]);
            assert_eq!(config.primary_wake_word(), "seneschal");
            assert!(config.has_wake_word("Hey SENESCHAL"));
            assert!(!config.has_wake_word("good morning"));
        });
    }

    #[test]
    fn wake_word_empty_defaults_to_seneschal() {
        use temp_env::with_vars;
        with_vars([("WAKE_WORD", Some(""))], || {
            let config = Config::from_env().unwrap();
            assert_eq!(config.wake_word, "seneschal");
            assert_eq!(config.primary_wake_word(), "seneschal");
            assert!(config.has_wake_word("seneschal"));
        });
    }

    #[test]
    fn gpu_auto_defaults_true() {
        use temp_env::with_vars;
        // Clear the overrides so the assertion tracks the embedded config.
        with_vars(
            [
                ("GPU_AUTO", None::<&str>),
                ("VAD_GPU", None),
                ("PARAKEET_GPU", None),
                ("TTS_GPU", None),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!(config.gpu_auto);
                // The embedded default pins Silero VAD to CPU: with this
                // whisper.cpp build the VAD crashes on the GPU backends (see
                // seneschal.default.toml). Keep this in sync with that file.
                assert_eq!(config.vad_gpu.as_deref(), Some("cpu"));
                assert!(config.parakeet_gpu.is_none());
                assert!(config.tts_gpu.is_none());
            },
        );
    }

    #[test]
    fn gpu_env_overrides_are_applied() {
        use temp_env::with_vars;
        with_vars(
            [
                ("GPU_AUTO", Some("0")),
                ("VAD_GPU", Some("cpu")),
                ("PARAKEET_GPU", Some("0")),
                ("TTS_GPU", Some("1")),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!(!config.gpu_auto);
                assert_eq!(config.vad_gpu.as_deref(), Some("cpu"));
                assert_eq!(config.parakeet_gpu.as_deref(), Some("0"));
                assert_eq!(config.tts_gpu.as_deref(), Some("1"));
            },
        );
    }

    // ── Buzz config ───────────────────────────────────────────────────────────

    fn buzz_channel(alias: &str, subscribe: bool, send: bool) -> BuzzChannelConfig {
        BuzzChannelConfig {
            id: "00000000-0000-0000-0000-000000000001".into(),
            alias: alias.into(),
            subscribe,
            send,
        }
    }

    #[test]
    fn buzz_is_disabled_by_default() {
        let config = Config::embedded_defaults();
        assert!(!config.buzz_enabled);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn buzz_send_only_works_without_the_concierge() {
        let mut config = Config::embedded_defaults();
        config.buzz_enabled = true;
        config.buzz_relay_url = "wss://buzz.example.com".into();
        config.buzz_channels = vec![buzz_channel("releases", false, true)];
        config.validate().unwrap();
    }

    #[test]
    fn buzz_inbound_requires_allowlist_and_concierge() {
        let mut config = Config::embedded_defaults();
        config.buzz_enabled = true;
        config.buzz_relay_url = "wss://buzz.example.com".into();
        config.buzz_channels = vec![buzz_channel("general", true, false)];

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("BUZZ_ALLOWED_SENDERS"), "{err}");

        config.buzz_allowed_senders =
            vec!["0000000000000000000000000000000000000000000000000000000000000001".into()];
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("DEEP_WORKER_ENABLED"), "{err}");

        config.deep_worker_enabled = true;
        config.deep_worker_url = "http://127.0.0.1:8006".into();
        config.deep_worker_model = "worker".into();
        config.validate().unwrap();
    }

    #[test]
    fn buzz_rejects_plain_ws_except_loopback_or_explicit_override() {
        let mut config = Config::embedded_defaults();
        config.buzz_enabled = true;
        config.buzz_channels = vec![buzz_channel("releases", false, true)];
        config.buzz_relay_url = "ws://buzz.example.com".into();
        assert!(config.validate().is_err());

        config.buzz_relay_url = "ws://127.0.0.1:3000".into();
        config.validate().unwrap();

        config.buzz_relay_url = "ws://buzz.example.com".into();
        config.buzz_allow_insecure_ws = true;
        config.validate().unwrap();
    }

    #[test]
    fn buzz_rejects_bad_channels_and_duplicate_aliases() {
        let mut config = Config::embedded_defaults();
        config.buzz_channels = vec![buzz_channel("general", false, true)];
        config.buzz_channels[0].id = "not-a-uuid".into();
        assert!(config.validate().is_err());

        config.buzz_channels = vec![
            buzz_channel("General", false, true),
            BuzzChannelConfig {
                id: "00000000-0000-0000-0000-000000000002".into(),
                alias: "general".into(),
                subscribe: false,
                send: true,
            },
        ];
        assert!(config.validate().is_err());

        config.buzz_channels = vec![buzz_channel("bad alias", false, true)];
        assert!(config.validate().is_err());

        config.buzz_channels = vec![buzz_channel("inactive", false, false)];
        assert!(config.validate().is_err());
    }

    #[test]
    fn buzz_channels_env_parses_permissions() {
        let channels =
            parse_buzz_channels_env("general=00000000-0000-0000-0000-000000000001:rw, news=00000000-0000-0000-0000-000000000002:w").unwrap();
        assert_eq!(channels.len(), 2);
        assert!(channels[0].subscribe && channels[0].send);
        assert_eq!(channels[1].alias, "news");
        assert!(!channels[1].subscribe && channels[1].send);
        assert!(parse_buzz_channels_env("general:rw").is_err());
        assert!(parse_buzz_channels_env("general=uuid:x").is_err());
    }

    #[test]
    fn presentation_defaults_are_disabled_and_loopback_only() {
        use temp_env::with_vars;
        with_vars(
            [
                ("PRESENTATION_PORT", None::<&str>),
                ("PRESENTATION_HOST", None),
                ("PRESENTATION_ACCESS_TOKEN", None),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!(config.presentation_port.is_none());
                assert_eq!(config.presentation_host, "127.0.0.1");
                assert!(config.presentation_access_token.is_empty());
            },
        );
    }

    #[test]
    fn presentation_env_overrides_and_never_exposes_token_in_settings() {
        use temp_env::with_vars;
        let token = "0123456789abcdef0123456789abcdef";
        with_vars(
            [
                ("PRESENTATION_PORT", Some("9005")),
                ("PRESENTATION_HOST", Some("0.0.0.0")),
                ("PRESENTATION_ACCESS_TOKEN", Some(token)),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert_eq!(config.presentation_port, Some(9005));
                assert_eq!(config.presentation_host, "0.0.0.0");
                assert_eq!(config.presentation_access_token, token);
                let fields =
                    crate::settings::inspect_settings(&config, &std::collections::HashSet::new());
                let keys: Vec<&str> = fields.iter().map(|field| field.key).collect();
                assert!(keys.contains(&"presentation_port"));
                assert!(keys.contains(&"presentation_host"));
                assert!(!keys.contains(&"presentation_access_token"));
                assert!(!serde_json::to_string(&fields).unwrap().contains(token));
            },
        );
    }

    #[test]
    fn device_controls_defaults_and_validation() {
        use crate::device_controls::{DeviceButton, DeviceControlAction};
        let config = Config::embedded_defaults();
        assert!(config.device_controls_enabled);
        assert!(config.device_controls_device_filter.is_empty());
        assert_eq!(
            config
                .device_controls_bindings
                .binding(DeviceButton::MicMute),
            Some(&DeviceControlAction::ToggleInputMute)
        );
        assert_eq!(
            config.device_controls_bindings.binding(DeviceButton::Play),
            Some(&DeviceControlAction::ToggleMode)
        );
        assert_eq!(
            config
                .device_controls_bindings
                .binding(DeviceButton::PlayPause),
            Some(&DeviceControlAction::ToggleMode)
        );

        let mut invalid = config.clone();
        invalid.device_controls_device_filter = "bad\nfilter".into();
        assert!(invalid.validate().is_err());

        let mut valid = config.clone();
        valid
            .device_controls_bindings
            .set(DeviceButton::MicMute, DeviceControlAction::ToggleInputMute);
        valid.device_controls_bindings.set(
            DeviceButton::NextTrack,
            DeviceControlAction::NotifyAgent {
                message: Some("siguiente pista".into()),
            },
        );
        valid.validate().unwrap();
    }

    #[test]
    fn presentation_validation_requires_token_unique_port_and_valid_host() {
        let mut config = Config::embedded_defaults();
        config.presentation_port = Some(9005);
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("PRESENTATION_ACCESS_TOKEN"), "{error}");

        config.presentation_access_token = "too-short".into();
        assert!(config.validate().is_err());

        config.presentation_access_token = "0123456789abcdef0123456789abcdef".into();
        config.validate().unwrap();

        config.control_port = Some(9005);
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("different from CONTROL_PORT"), "{error}");

        config.control_port = None;
        config.presentation_host = "not-an-ip".into();
        assert!(config.validate().is_err());

        config.presentation_host = "127.0.0.1".into();
        config.presentation_port = Some(0);
        assert!(config.validate().is_err());
    }

    #[test]
    fn control_and_ws_defaults_are_loopback_and_disabled() {
        use temp_env::with_vars;
        with_vars(
            [
                ("CONTROL_PORT", None::<&str>),
                ("CONTROL_HOST", None),
                ("CONTROL_ACCESS_TOKEN", None),
                ("CONTROL_API_TOKEN", None),
                ("CONTROL_TOKEN", None),
                ("SENESCHAL_CONTROL_TOKEN", None),
                ("WS_PORT", None),
                ("WS_HOST", None),
                ("WS_ACCESS_TOKEN", None),
                ("REMOTE_ACCESS_TOKEN", None),
                ("REMOTE_WS_TOKEN", None),
                ("WS_TOKEN", None),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert!(config.control_port.is_none());
                assert_eq!(config.control_host, "127.0.0.1");
                assert!(config.control_access_token.is_empty());
                assert!(config.ws_port.is_none());
                assert_eq!(config.ws_host, "127.0.0.1");
                assert!(config.ws_access_token.is_empty());
                assert_eq!(config.ws_max_frame_bytes, 64 * 1024);
                assert_eq!(config.ws_max_message_bytes, 64 * 1024);
                assert_eq!(config.ws_preauth_timeout_secs, 5);
            },
        );
    }

    #[test]
    fn control_and_ws_require_clean_long_tokens_when_enabled() {
        let token = "0123456789abcdef0123456789abcdef";
        let mut config = Config::embedded_defaults();
        config.control_port = Some(9001);
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("CONTROL_ACCESS_TOKEN"), "{error}");
        config.control_access_token = "short".into();
        assert!(config.validate().is_err());
        config.control_access_token = token.into();
        config.validate().unwrap();

        config.control_port = None;
        config.ws_port = Some(9090);
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("WS_ACCESS_TOKEN"), "{error}");
        config.ws_access_token = format!(" {token}");
        assert!(config.validate().is_err());
        config.ws_access_token = token.into();
        config.validate().unwrap();

        config.ws_preauth_timeout_secs = 0;
        assert!(config.validate().is_err());
        config.ws_preauth_timeout_secs = 5;
        config.ws_max_message_bytes = 0;
        assert!(config.validate().is_err());
        config.ws_max_message_bytes = 64 * 1024;
        config.ws_host = "not-an-ip".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn control_and_ws_tokens_are_never_exposed_in_settings_or_env_snapshots() {
        use temp_env::with_vars;
        let token = "fedcba9876543210fedcba9876543210";
        with_vars(
            [
                ("CONTROL_PORT", Some("9001")),
                ("CONTROL_HOST", Some("0.0.0.0")),
                ("CONTROL_ACCESS_TOKEN", Some(token)),
                ("CONTROL_API_TOKEN", None),
                ("CONTROL_TOKEN", None),
                ("SENESCHAL_CONTROL_TOKEN", None),
                ("WS_PORT", Some("9090")),
                ("WS_HOST", Some("127.0.0.1")),
                ("WS_ACCESS_TOKEN", Some(token)),
                ("REMOTE_ACCESS_TOKEN", None),
                ("REMOTE_WS_TOKEN", None),
                ("WS_TOKEN", None),
                ("WS_ALLOWED_ORIGINS", Some("https://app.example")),
                (
                    "CONTROL_ALLOWED_HOSTS",
                    Some("seneschal.local, other.local"),
                ),
            ],
            || {
                let config = Config::from_env().unwrap();
                assert_eq!(config.control_port, Some(9001));
                assert_eq!(config.control_host, "0.0.0.0");
                assert_eq!(config.control_access_token, token);
                assert_eq!(config.ws_port, Some(9090));
                assert_eq!(config.ws_access_token, token);
                assert_eq!(
                    config.control_allowed_hosts,
                    vec!["seneschal.local", "other.local"]
                );
                assert_eq!(config.ws_allowed_origins, vec!["https://app.example"]);
                let fields =
                    crate::settings::inspect_settings(&config, &std::collections::HashSet::new());
                let keys: Vec<&str> = fields.iter().map(|field| field.key).collect();
                assert!(keys.contains(&"control_host"));
                assert!(keys.contains(&"ws_host"));
                assert!(keys.contains(&"ws_preauth_timeout_secs"));
                assert!(!keys.contains(&"control_access_token"));
                assert!(!keys.contains(&"ws_access_token"));
                assert!(!serde_json::to_string(&fields).unwrap().contains(token));
            },
        );
    }
}
