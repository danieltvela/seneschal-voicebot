//! Read-only diagnostics for `seneschal_doctor`.
//!
//! The tool never mutates configuration. It combines a static inspection of
//! the effective `Config` with optional HTTP health probes and audio-device
//! enumeration, then reports structured checks without credentials.

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;

use seneschal_common::config::Config;
use seneschal_common::settings::{SETTING_SPECS, active_config_path};
use seneschal_common::tools::Tool;
use seneschal_core::audio::audio_capture::AudioCapture;
use seneschal_core::tts::TtsEngine;

use crate::self_help::{RuntimeCapabilities, safe_endpoint};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticStatus {
    Ok,
    Warning,
    Error,
    Skipped,
}

impl DiagnosticStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warning => "AVISO",
            Self::Error => "ERROR",
            Self::Skipped => "OMITIDO",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub area: &'static str,
    pub status: DiagnosticStatus,
    pub message: String,
    pub hint: Option<String>,
}

impl Diagnostic {
    fn ok(area: &'static str, message: impl Into<String>) -> Self {
        Self {
            area,
            status: DiagnosticStatus::Ok,
            message: message.into(),
            hint: None,
        }
    }

    fn warning(area: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            area,
            status: DiagnosticStatus::Warning,
            message: message.into(),
            hint: Some(hint.into()),
        }
    }

    fn error(area: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            area,
            status: DiagnosticStatus::Error,
            message: message.into(),
            hint: Some(hint.into()),
        }
    }

    fn skipped(area: &'static str, message: impl Into<String>) -> Self {
        Self {
            area,
            status: DiagnosticStatus::Skipped,
            message: message.into(),
            hint: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorReport {
    pub checks: Vec<Diagnostic>,
}

/// One actionable step derived from a non-OK doctor check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuidedFix {
    pub area: &'static str,
    pub problem: String,
    pub action: String,
}

impl DoctorReport {
    /// Explicit guided-fix list for every warning/error that carries a hint.
    pub fn guided_fixes(&self) -> Vec<GuidedFix> {
        self.checks
            .iter()
            .filter(|check| {
                matches!(
                    check.status,
                    DiagnosticStatus::Warning | DiagnosticStatus::Error
                )
            })
            .filter_map(|check| {
                check.hint.as_ref().map(|action| GuidedFix {
                    area: check.area,
                    problem: check.message.clone(),
                    action: action.clone(),
                })
            })
            .collect()
    }

    pub fn errors(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == DiagnosticStatus::Error)
            .count()
    }

    pub fn warnings(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == DiagnosticStatus::Warning)
            .count()
    }

    pub fn oks(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == DiagnosticStatus::Ok)
            .count()
    }

    pub fn render(&self) -> String {
        let mut output = String::from("[DIAGNÓSTICO DE SENESCHAL]\n");
        output.push_str(&format!(
            "Resumen: {} correcto(s), {} aviso(s), {} error(es), {} omitido(s)\n\n",
            self.oks(),
            self.warnings(),
            self.errors(),
            self.checks
                .iter()
                .filter(|check| check.status == DiagnosticStatus::Skipped)
                .count(),
        ));
        for check in &self.checks {
            output.push_str(&format!(
                "[{}] {}: {}\n",
                check.status.label(),
                check.area,
                check.message
            ));
            if let Some(hint) = &check.hint {
                output.push_str(&format!("  Pista: {hint}\n"));
            }
        }
        let fixes = self.guided_fixes();
        if !fixes.is_empty() {
            output.push_str("\nCorrecciones guiadas:\n");
            for (index, fix) in fixes.iter().enumerate() {
                output.push_str(&format!(
                    "{}. [{}] {} — {}\n",
                    index + 1,
                    fix.area,
                    fix.problem,
                    fix.action
                ));
            }
        }
        output.push_str(
            "\nDiagnóstico de solo lectura. No se ha modificado ningún ajuste. \
             Las credenciales nunca se muestran.",
        );
        output
    }
}

/// Tool exposed to the voice model and the concierge.
pub struct DoctorTool {
    config: Arc<RwLock<Config>>,
    capabilities: Arc<RwLock<RuntimeCapabilities>>,
}

impl DoctorTool {
    pub fn new(
        config: Arc<RwLock<Config>>,
        capabilities: Arc<RwLock<RuntimeCapabilities>>,
    ) -> Self {
        Self {
            config,
            capabilities,
        }
    }
}

#[async_trait]
impl Tool for DoctorTool {
    fn name(&self) -> &str {
        "seneschal_doctor"
    }

    fn description(&self) -> &str {
        "Comprueba el estado de Seneschal sin modificar nada: archivo de configuración, \
         overrides de entorno, endpoints LLM/STT/TTS/concierge, modelos requeridos, \
         dispositivos de audio, especialistas y MCP. Úsala cuando el usuario pregunte por \
         qué algo no funciona o pida un diagnóstico. No inventes causas: usa los resultados."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "probe_endpoints": {
                    "type": "boolean",
                    "description": "Comprobar por HTTP los endpoints configurados. Por defecto true; usa false si el usuario pide un diagnóstico sin red."
                }
            },
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let probe = serde_json::from_str::<serde_json::Value>(args)
            .ok()
            .and_then(|value| value.get("probe_endpoints").and_then(|v| v.as_bool()))
            .unwrap_or(true);

        let config = self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let capabilities = self
            .capabilities
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        let mut checks = static_checks(&config, &capabilities);
        checks.push(audio_check(config.audio_input_device.as_deref(), true));
        checks.push(audio_check(config.audio_output_device.as_deref(), false));

        if probe {
            let (llm, stt, tts, worker) = tokio::join!(
                probe_models("llm", &config.llm_url, &config.llm_api_key),
                probe_models("stt", &config.stt_url, &config.stt_api_key),
                async {
                    if config.tts_provider == "openai" {
                        probe_models("tts", &config.openai_tts_url, "").await
                    } else {
                        Diagnostic::skipped(
                            "tts",
                            format!(
                                "El proveedor '{}' no expone /v1/models; no se comprueba por HTTP.",
                                config.tts_provider
                            ),
                        )
                    }
                },
                async {
                    if config.deep_worker_enabled {
                        probe_models(
                            "concierge",
                            &config.deep_worker_url,
                            &config.deep_worker_api_key,
                        )
                        .await
                    } else {
                        Diagnostic::skipped("concierge", "El concierge está desactivado.")
                    }
                },
            );
            checks.push(llm);
            checks.push(stt);
            checks.push(tts);
            checks.push(worker);
        } else {
            checks.push(Diagnostic::skipped(
                "endpoints",
                "Comprobación HTTP omitida por petición (probe_endpoints=false).",
            ));
        }

        DoctorReport { checks }.render()
    }
}

/// Full read-only diagnostic used by `seneschal --doctor` (issue #54).
pub async fn run_cli(config: &Config, probe: bool) -> String {
    let capabilities = RuntimeCapabilities::default();
    let mut checks = static_checks(config, &capabilities);
    checks.push(audio_check(config.audio_input_device.as_deref(), true));
    checks.push(audio_check(config.audio_output_device.as_deref(), false));
    if probe {
        let (llm, stt, tts, worker) = tokio::join!(
            probe_models("llm", &config.llm_url, &config.llm_api_key),
            probe_models("stt", &config.stt_url, &config.stt_api_key),
            async {
                if config.tts_provider == "openai" {
                    probe_models("tts", &config.openai_tts_url, "").await
                } else {
                    Diagnostic::skipped(
                        "tts",
                        format!(
                            "El proveedor '{}' no expone /v1/models; no se comprueba por HTTP.",
                            config.tts_provider
                        ),
                    )
                }
            },
            async {
                if config.deep_worker_enabled {
                    probe_models(
                        "concierge",
                        &config.deep_worker_url,
                        &config.deep_worker_api_key,
                    )
                    .await
                } else {
                    Diagnostic::skipped("concierge", "El concierge está desactivado.")
                }
            },
        );
        checks.push(llm);
        checks.push(stt);
        checks.push(tts);
        checks.push(worker);
    } else {
        checks.push(Diagnostic::skipped(
            "endpoints",
            "Comprobación HTTP omitida por petición (--doctor-no-probe).",
        ));
    }
    DoctorReport { checks }.render()
}

/// Static checks that never touch the network or audio devices.
pub fn static_checks(config: &Config, capabilities: &RuntimeCapabilities) -> Vec<Diagnostic> {
    let mut checks = Vec::new();

    match active_config_path() {
        Ok(path) => {
            if path.is_file() {
                checks.push(Diagnostic::ok(
                    "config_file",
                    format!("Archivo activo: {}", path.display()),
                ));
            } else if std::env::var("SENECHAL_CONFIG_FILE").is_ok() {
                checks.push(Diagnostic::error(
                    "config_file",
                    format!(
                        "SENECHAL_CONFIG_FILE apunta a {} pero el archivo no existe.",
                        path.display()
                    ),
                    "Crea el archivo o corrige SENECHAL_CONFIG_FILE.",
                ));
            } else {
                checks.push(Diagnostic::warning(
                    "config_file",
                    format!(
                        "No existe {}; se usan los valores embebidos.",
                        path.display()
                    ),
                    "El escritorio puede crear un TOML mínimo al ejecutar el onboarding.",
                ));
            }
        }
        Err(error) => checks.push(Diagnostic::error(
            "config_file",
            format!("No se pudo resolver el archivo de configuración: {error}"),
            "Revisa SENECHAL_CONFIG_FILE y SENECHAL_ENV.",
        )),
    }

    let overrides: Vec<&str> = SETTING_SPECS
        .iter()
        .filter(|spec| std::env::var(spec.env_var).is_ok())
        .map(|spec| spec.env_var)
        .collect();
    if overrides.is_empty() {
        checks.push(Diagnostic::ok(
            "environment",
            "Ningún campo del allowlist está fijado por variables de entorno.",
        ));
    } else {
        checks.push(Diagnostic::warning(
            "environment",
            format!(
                "{} campo(s) bloqueados por entorno: {}.",
                overrides.len(),
                overrides.join(", ")
            ),
            "El entorno gana sobre el TOML; un cambio desde Settings no tendría efecto.",
        ));
    }

    if !config.device_controls_enabled {
        checks.push(Diagnostic::skipped(
            "device_controls",
            "Controles de dispositivo desactivados (DEVICE_CONTROLS_ENABLED=0).",
        ));
    } else if !capabilities.device_controls.monitor_active {
        let message = capabilities
            .device_controls
            .error
            .clone()
            .unwrap_or_else(|| {
                "El monitor de controles de dispositivo no está activo.".to_string()
            });
        checks.push(Diagnostic::warning(
            "device_controls",
            message,
            "En Linux comprueba el acceso a /dev/input/event* (udev uaccess o grupo input) y usa --list-device-controls.",
        ));
    } else if capabilities.device_controls.devices.is_empty() {
        checks.push(Diagnostic::warning(
            "device_controls",
            "El monitor de controles está activo pero no detecta dispositivos de audio con botones estándar.",
            "Prueba --list-device-controls y ajusta DEVICE_CONTROLS_DEVICE_FILTER si tu dispositivo usa otro HID.",
        ));
    } else {
        checks.push(Diagnostic::ok(
            "device_controls",
            format!(
                "Controles de dispositivo activos: {} dispositivo(s) ({}) con {} binding(s).",
                capabilities.device_controls.devices.len(),
                capabilities.device_controls.devices.join(", "),
                capabilities.device_controls.bindings.len()
            ),
        ));
    }

    if config.llm_url.trim().is_empty() || config.llm_model.trim().is_empty() {
        checks.push(Diagnostic::error(
            "llm",
            "El LLM de voz no tiene URL o modelo.",
            "Configura LLM_URL y LLM_MODEL.",
        ));
    } else {
        checks.push(Diagnostic::ok(
            "llm",
            format!(
                "LLM configurado: modelo={} endpoint={}.",
                config.llm_model,
                safe_endpoint(&config.llm_url)
            ),
        ));
    }

    if config.stt_provider.trim().is_empty() {
        checks.push(Diagnostic::error(
            "stt",
            "STT_PROVIDER está vacío.",
            "Usa nemotron o un proveedor legacy disponible en esta compilación.",
        ));
    } else {
        checks.push(Diagnostic::ok(
            "stt",
            format!(
                "STT configurado: proveedor={} modelo={} endpoint={}.",
                config.stt_provider,
                config.stt_model,
                safe_endpoint(&config.stt_url)
            ),
        ));
    }

    let tts_supported = TtsEngine::supported_providers();
    if tts_supported.contains(&config.tts_provider.as_str()) {
        checks.push(Diagnostic::ok(
            "tts",
            format!(
                "TTS compilado y configurado: {} (voz={}).",
                config.tts_provider,
                tts_voice(config)
            ),
        ));
    } else {
        checks.push(Diagnostic::error(
            "tts",
            format!(
                "El proveedor TTS '{}' no está disponible en esta compilación.",
                config.tts_provider
            ),
            format!(
                "Proveedores compilados: {}.",
                if tts_supported.is_empty() {
                    "ninguno".to_string()
                } else {
                    tts_supported.join(", ")
                }
            ),
        ));
    }
    match config.tts_provider.as_str() {
        "kokoro" => {
            checks.push(path_check(
                "kokoro_model",
                &config.kokoro_model,
                "El modelo Kokoro no existe en la ruta configurada.",
            ));
            checks.push(path_check(
                "kokoro_voices",
                &config.kokoro_voices,
                "El bundle de voces Kokoro no existe en la ruta configurada.",
            ));
        }
        "phonon" => {
            checks.push(path_check(
                "phonon_model_dir",
                &config.phonon_model_dir,
                "El checkpoint Phonon no existe en la ruta configurada.",
            ));
            if !config.phonon_voice_catalog.trim().is_empty() {
                checks.push(path_check(
                    "phonon_voice_catalog",
                    &config.phonon_voice_catalog,
                    "El catálogo de voces Phonon no existe en la ruta configurada.",
                ));
            }
        }
        "openai" if config.openai_tts_url.trim().is_empty() => {
            checks.push(Diagnostic::error(
                "openai_tts",
                "OPENAI_TTS_URL está vacío.",
                "Configura la URL del servicio OpenAI-compatible de TTS.",
            ));
        }
        _ => {}
    }

    if config.vad_model.trim().is_empty() {
        checks.push(Diagnostic::warning(
            "vad_model",
            "VAD_MODEL está vacío; se usará el fallback de amplitud.",
            "Configura el modelo Silero para una segmentación fiable.",
        ));
    } else {
        checks.push(path_check(
            "vad_model",
            &config.vad_model,
            "El modelo VAD no existe en la ruta configurada; se usará el fallback.",
        ));
    }

    match config.stt_provider.as_str() {
        "whisper" => checks.push(path_check(
            "whisper_model",
            &config.whisper_model,
            "El modelo Whisper no existe en la ruta configurada.",
        )),
        "parakeet" => {
            if let Some(dir) = &config.parakeet_model_dir {
                if !Path::new(dir).is_dir() {
                    checks.push(Diagnostic::error(
                        "parakeet_model_dir",
                        format!("El directorio Parakeet no existe: {dir}."),
                        "Descarga el modelo ONNX o corrige PARAKEET_MODEL_DIR.",
                    ));
                } else {
                    checks.push(Diagnostic::ok(
                        "parakeet_model_dir",
                        format!("Directorio Parakeet presente: {dir}."),
                    ));
                }
            } else {
                checks.push(Diagnostic::error(
                    "parakeet_model_dir",
                    "El proveedor Parakeet requiere PARAKEET_MODEL_DIR.",
                    "Configura el directorio del modelo ONNX.",
                ));
            }
        }
        _ => {}
    }

    if config.deep_worker_enabled {
        if config.deep_worker_url.trim().is_empty() || config.deep_worker_model.trim().is_empty() {
            checks.push(Diagnostic::error(
                "concierge",
                "El concierge está activado pero le falta URL o modelo.",
                "Configura DEEP_WORKER_URL y DEEP_WORKER_MODEL.",
            ));
        } else {
            checks.push(Diagnostic::ok(
                "concierge",
                format!(
                    "Concierge configurado: modelo={} endpoint={}.",
                    config.deep_worker_model,
                    safe_endpoint(&config.deep_worker_url)
                ),
            ));
        }
    } else {
        checks.push(Diagnostic::skipped(
            "concierge",
            "Concierge desactivado (DEEP_WORKER_ENABLED=0).",
        ));
    }

    let prompt_file = prompt_file_exists(config);
    if prompt_file {
        checks.push(Diagnostic::ok(
            "system_prompt",
            "SENESCHAL.md presente en el directorio de trabajo o de configuración.",
        ));
    } else {
        checks.push(Diagnostic::warning(
            "system_prompt",
            "No se encontró SENESCHAL.md; se usa el prompt del TOML o LLM_SYSTEM_PROMPT.",
            "Crea SENESCHAL.md para controlar la personalidad base.",
        ));
    }

    if capabilities.agents.is_empty() {
        checks.push(Diagnostic::skipped(
            "specialists",
            "No hay especialistas externos configurados.",
        ));
    } else {
        let unavailable: Vec<&str> = capabilities
            .agents
            .iter()
            .filter(|agent| !agent.available)
            .map(|agent| agent.name.as_str())
            .collect();
        if unavailable.is_empty() {
            checks.push(Diagnostic::ok(
                "specialists",
                format!(
                    "{} especialista(s) configurados sin requisitos pendientes.",
                    capabilities.agents.len()
                ),
            ));
        } else {
            checks.push(Diagnostic::warning(
                "specialists",
                format!(
                    "Especialistas no operativos en este entorno: {}.",
                    unavailable.join(", ")
                ),
                "Para Herdr, ejecuta Seneschal dentro de Herdr (HERDR_ENV=1) y comprueba PATH.",
            ));
        }
    }

    if capabilities.mcp_servers.is_empty() {
        checks.push(Diagnostic::skipped(
            "mcp",
            "No hay servidores MCP configurados.",
        ));
    } else {
        for server in &capabilities.mcp_servers {
            if server.tools.is_empty() {
                let hint = if capabilities.deep_worker.is_some() {
                    "En modo concierge los MCP base no se copian al pool nativo y pertenecen al taller."
                } else {
                    "El servidor no registró herramientas; revisa el comando, la URL y los logs."
                };
                checks.push(Diagnostic::warning(
                    "mcp",
                    format!(
                        "'{}' ({}) configurado sin herramientas registradas.",
                        server.name, server.transport
                    ),
                    hint,
                ));
            } else {
                checks.push(Diagnostic::ok(
                    "mcp",
                    format!(
                        "'{}' ({}) con {} herramienta(s): {}.",
                        server.name,
                        server.transport,
                        server.tools.len(),
                        server.tools.join(", ")
                    ),
                ));
            }
        }
    }

    checks
}

fn path_check(area: &'static str, path: &str, missing_message: &str) -> Diagnostic {
    if path.trim().is_empty() {
        return Diagnostic::warning(
            area,
            format!("{area} no está configurado."),
            "Configura una ruta válida.",
        );
    }
    if Path::new(path).exists() {
        Diagnostic::ok(area, format!("Archivo presente: {path}."))
    } else {
        Diagnostic::warning(
            area,
            missing_message,
            "Revisa la ruta o descarga el modelo.",
        )
    }
}

fn prompt_file_exists(config: &Config) -> bool {
    let local = std::env::current_dir()
        .map(|dir| dir.join("SENESCHAL.md").is_file())
        .unwrap_or(false);
    local
        || config
            .config_dir
            .as_ref()
            .map(|dir| dir.join("SENESCHAL.md").is_file())
            .unwrap_or(false)
}

fn tts_voice(config: &Config) -> String {
    match config.tts_provider.as_str() {
        "avspeech" => config.avspeech_voice.clone(),
        "kokoro" => config.kokoro_voice.clone(),
        "phonon" => config.phonon_voice.clone(),
        "openai" => config.openai_tts_voice.clone(),
        _ => String::new(),
    }
}

fn audio_check(selector: Option<&str>, input: bool) -> Diagnostic {
    let area = if input { "audio_input" } else { "audio_output" };
    let inventory = match AudioCapture::enumerate_devices() {
        Ok(inventory) => inventory,
        Err(error) => {
            return Diagnostic::warning(
                area,
                format!("No se pudieron enumerar los dispositivos de audio: {error}"),
                "Revisa los permisos del sistema y las dependencias de audio.",
            );
        }
    };
    let devices = if input {
        &inventory.inputs
    } else {
        &inventory.outputs
    };
    if devices.is_empty() {
        return Diagnostic::error(
            area,
            "No hay dispositivos de audio de este tipo.",
            "Conecta o habilita un dispositivo y vuelve a intentarlo.",
        );
    }
    let available: Vec<&str> = devices
        .iter()
        .map(|device| device.selector.as_str())
        .collect();
    match selector.filter(|value| !value.trim().is_empty()) {
        Some(selector) if device_matches(selector, devices) => {
            Diagnostic::ok(area, format!("Dispositivo disponible: {selector}."))
        }
        Some(selector) => Diagnostic::error(
            area,
            format!("El dispositivo configurado '{selector}' no coincide con ninguno."),
            format!("Disponibles: {}.", available.join(", ")),
        ),
        None => {
            let has_default = devices.iter().any(|device| device.is_default);
            if has_default {
                Diagnostic::ok(
                    area,
                    "Sin selección explícita; hay un dispositivo por defecto.",
                )
            } else {
                Diagnostic::warning(
                    area,
                    "Sin selección explícita y sin dispositivo por defecto.",
                    format!("Disponibles: {}.", available.join(", ")),
                )
            }
        }
    }
}

fn device_matches(
    selector: &str,
    devices: &[seneschal_core::audio::audio_capture::AudioDeviceInfo],
) -> bool {
    let (name, index) = match selector.rsplit_once('#') {
        Some((name, raw_index)) => match raw_index.parse::<usize>() {
            Ok(index) => (name, index),
            Err(_) => (selector, 0),
        },
        None => (selector, 0),
    };
    let normalized = name.trim().to_lowercase();
    devices
        .iter()
        .filter(|device| device.name.to_lowercase().contains(&normalized))
        .nth(index)
        .is_some()
}

fn models_endpoint(base_url: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    if base_url.ends_with("/v1") {
        format!("{base_url}/models")
    } else {
        format!("{base_url}/v1/models")
    }
}

async fn probe_models(area: &'static str, base_url: &str, api_key: &str) -> Diagnostic {
    let base_url = base_url.trim();
    if base_url.is_empty() {
        return Diagnostic::error(
            area,
            "El endpoint está vacío.",
            "Configura la URL del servicio.",
        );
    }
    let endpoint = models_endpoint(base_url);

    let client = match reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() {
        Ok(client) => client,
        Err(error) => {
            return Diagnostic::warning(
                area,
                format!("No se pudo crear el cliente HTTP: {error}"),
                "Revisa la instalación TLS/HTTP.",
            );
        }
    };
    let mut request = client.get(&endpoint);
    if !api_key.trim().is_empty() {
        request = request.bearer_auth(api_key.trim());
    }

    match request.send().await {
        Ok(response) if response.status().is_success() => Diagnostic::ok(
            area,
            format!(
                "El endpoint {} responde a /v1/models.",
                safe_endpoint(base_url)
            ),
        ),
        Ok(response) if matches!(response.status().as_u16(), 401 | 403) => Diagnostic::warning(
            area,
            format!(
                "El endpoint {} responde, pero rechaza la credencial ({}).",
                safe_endpoint(base_url),
                response.status().as_u16()
            ),
            "Revisa la API key configurada.",
        ),
        Ok(response) => Diagnostic::warning(
            area,
            format!(
                "El endpoint {} respondió con estado {}.",
                safe_endpoint(base_url),
                response.status().as_u16()
            ),
            "Comprueba que el servicio sea compatible con /v1/models.",
        ),
        Err(_) => Diagnostic::error(
            area,
            format!(
                "No se pudo conectar con el endpoint {}.",
                safe_endpoint(base_url)
            ),
            "Comprueba que el servicio esté arrancado, la URL y la red.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::self_help::{McpSnapshot, ProviderSnapshot};

    fn config() -> Config {
        let mut config = Config::embedded_defaults();
        config.llm_url = "http://127.0.0.1:8000".into();
        config.llm_model = "qwen3".into();
        config.stt_provider = "nemotron".into();
        config.stt_url = "http://127.0.0.1:8026".into();
        config.stt_model = "nemotron-3.5".into();
        config.tts_provider = "openai".into();
        config.openai_tts_url = "http://127.0.0.1:8025".into();
        config
    }

    fn capabilities() -> RuntimeCapabilities {
        RuntimeCapabilities {
            agents: vec![crate::self_help::AgentSnapshot {
                name: "pi".into(),
                mode: "herdr".into(),
                description: "taller".into(),
                available: false,
            }],
            mcp_servers: vec![McpSnapshot {
                name: "apple".into(),
                transport: "stdio".into(),
                timeout_secs: 30,
                tools: vec![],
            }],
            ..RuntimeCapabilities::default()
        }
    }

    #[test]
    fn models_endpoint_avoids_duplicate_v1() {
        assert_eq!(
            models_endpoint("http://127.0.0.1:8000"),
            "http://127.0.0.1:8000/v1/models"
        );
        assert_eq!(
            models_endpoint("http://127.0.0.1:8000/v1"),
            "http://127.0.0.1:8000/v1/models"
        );
        assert_eq!(
            models_endpoint("http://127.0.0.1:8000/"),
            "http://127.0.0.1:8000/v1/models"
        );
    }

    #[test]
    fn static_checks_never_render_credentials() {
        let mut config = config();
        config.llm_api_key = "sk-secret-value".into();
        let report = DoctorReport {
            checks: static_checks(&config, &capabilities()),
        };
        let rendered = report.render();
        assert!(!rendered.contains("sk-secret-value"));
        assert!(rendered.contains("DIAGNÓSTICO"));
        assert!(rendered.contains("pi"));
    }

    #[test]
    fn unavailable_herdr_specialist_is_a_warning() {
        let checks = static_checks(&config(), &capabilities());
        assert!(
            checks
                .iter()
                .any(|check| check.area == "specialists"
                    && check.status == DiagnosticStatus::Warning)
        );
    }

    #[test]
    fn mcp_without_tools_is_reported() {
        let checks = static_checks(&config(), &capabilities());
        assert!(
            checks
                .iter()
                .any(|check| check.area == "mcp" && check.status == DiagnosticStatus::Warning)
        );
    }

    #[test]
    fn report_renders_guided_fixes_for_warnings_and_errors() {
        let mut config = config();
        config.tts_provider = "unavailable".into();
        let report = DoctorReport {
            checks: static_checks(&config, &capabilities()),
        };
        let fixes = report.guided_fixes();
        assert!(!fixes.is_empty());
        assert!(fixes.iter().any(|fix| fix.area == "tts"));
        let rendered = report.render();
        assert!(rendered.contains("Correcciones guiadas:"));
        assert!(rendered.contains("Proveedores compilados"));
    }

    #[test]
    fn provider_snapshot_is_not_required_for_static_checks() {
        let caps = RuntimeCapabilities {
            llm: ProviderSnapshot::default(),
            ..RuntimeCapabilities::default()
        };
        let checks = static_checks(&config(), &caps);
        assert!(checks.iter().any(|check| check.area == "llm"));
    }
}
