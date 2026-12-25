//! Transactional settings management with external approval.
//!
//! Agent-facing tools can *prepare* a change (diff + validation) and *apply* it
//! only after a trusted local surface approves the exact change id. The model
//! never receives an approval token it could mint itself: approval is a file
//! transition performed by `--approve-management` or the Control API.
//!
//! The service also keeps a bounded audit log and a TOML backup per applied
//! change. Rollback restores the file and reloads the in-memory configuration.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use seneschal_common::config::Config;
use seneschal_common::settings::{
    FieldError, SETTING_SPECS, SettingTier, SettingsPatch, active_config_path, config_value,
};

use crate::{SettingsService, apply_patch_to_config};

const APPROVAL_TTL_SECS: u64 = 15 * 60;
const AUDIT_LIMIT_BYTES: u64 = 256 * 1024;
const AUDIT_KEEP_LINES: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangeLine {
    pub field: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeRecord {
    pub id: String,
    pub created_at: u64,
    pub expires_at: u64,
    pub revision: u64,
    pub tier: SettingTier,
    pub patch: SettingsPatch,
    pub changes: Vec<ChangeLine>,
    pub approved: bool,
    pub applied: bool,
    pub rolled_back: bool,
    pub backup: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreparedChange {
    pub id: String,
    pub tier: SettingTier,
    pub changes: Vec<ChangeLine>,
    pub expires_in_secs: u64,
    pub restart_required: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApplyOutcome {
    pub id: String,
    pub tier: SettingTier,
    pub revision: u64,
    pub restart_required: bool,
}

#[derive(Clone)]
pub struct ManagementService {
    settings: Arc<SettingsService>,
    root: PathBuf,
}

impl ManagementService {
    pub fn new(settings: Arc<SettingsService>) -> Result<Self> {
        let root = management_root_for(settings.config_path())?;
        std::fs::create_dir_all(&root)
            .with_context(|| format!("Failed to create {}", root.display()))?;
        Ok(Self { settings, root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn prepare(&self, patch: SettingsPatch) -> Result<PreparedChange, Vec<FieldError>> {
        if patch.llm_api_key.is_some() {
            return Err(vec![FieldError {
                field: "llm_api_key",
                message: "Las credenciales no se gestionan desde el agente. Usa Settings o el archivo local."
                    .to_string(),
            }]);
        }

        let validation = self.settings.validate(&patch).await;
        if !validation.ok {
            return Err(validation.errors);
        }

        let current = self.settings.config().await;
        let snapshot = self.settings.snapshot().await;
        let mut candidate = current.clone();
        apply_patch_to_config(&mut candidate, &patch);
        let changes = diff_configs(&current, &candidate);
        if changes.is_empty() {
            return Err(vec![FieldError {
                field: "config",
                message: "El parche no cambia ningún campo permitido.".to_string(),
            }]);
        }

        let tier = validation.tier.unwrap_or(SettingTier::Hot);
        let now = now_secs();
        let id = format!("chg_{}", uuid::Uuid::new_v4().simple());
        let record = ChangeRecord {
            id: id.clone(),
            created_at: now,
            expires_at: now + APPROVAL_TTL_SECS,
            revision: snapshot.revision,
            tier,
            patch,
            changes: changes.clone(),
            approved: false,
            applied: false,
            rolled_back: false,
            backup: None,
        };
        write_record(&self.root, &record).map_err(|error| {
            vec![FieldError {
                field: "config",
                message: format!("No se pudo guardar el cambio pendiente: {error:#}"),
            }]
        })?;
        self.audit("prepare", &record, "pending");

        Ok(PreparedChange {
            id,
            tier,
            changes,
            expires_in_secs: APPROVAL_TTL_SECS,
            restart_required: tier == SettingTier::Restart,
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<ChangeRecord>, String> {
        read_record(&self.root, id)
    }

    pub fn list(&self) -> Result<Vec<ChangeRecord>, String> {
        list_records(&self.root)
    }

    /// Approve one pending change. Only trusted surfaces call this; it is
    /// deliberately not exposed as an agent tool.
    pub fn approve(&self, id: &str) -> Result<ChangeRecord, String> {
        let mut record =
            read_record(&self.root, id)?.ok_or_else(|| format!("No existe el cambio '{id}'."))?;
        ensure_pending(&record)?;
        record.approved = true;
        write_record(&self.root, &record).map_err(|error| format!("{error:#}"))?;
        self.audit("approve", &record, "approved");
        Ok(record)
    }

    pub async fn apply(&self, id: &str) -> Result<ApplyOutcome, String> {
        let mut record =
            read_record(&self.root, id)?.ok_or_else(|| format!("No existe el cambio '{id}'."))?;
        ensure_pending(&record)?;
        if !record.approved {
            return Err(format!(
                "El cambio '{id}' no está aprobado. Apruébalo con `seneschal --approve-management {id}` o POST /control/management/{id}/approve."
            ));
        }
        let snapshot = self.settings.snapshot().await;
        if snapshot.revision != record.revision {
            return Err(
                "La configuración cambió desde que se preparó el cambio. Vuelve a prepararlo."
                    .to_string(),
            );
        }

        let backup = backup_config(self.settings.config_path(), &self.root, &record.id)
            .map_err(|error| format!("{error:#}"))?;
        let response = match self.settings.apply(&record.patch).await {
            Ok(response) => response,
            Err(errors) => {
                return Err(format_field_errors(&errors));
            }
        };
        record.applied = true;
        record.backup = backup.map(|path| path.display().to_string());
        write_record(&self.root, &record).map_err(|error| format!("{error:#}"))?;
        self.audit("apply", &record, "applied");
        info!(target: "management", change_id = %record.id, tier = ?record.tier, "settings change applied");

        Ok(ApplyOutcome {
            id: record.id,
            tier: response.tier,
            revision: response.revision,
            restart_required: response.tier == SettingTier::Restart,
        })
    }

    pub async fn rollback(&self, id: &str) -> Result<ApplyOutcome, String> {
        let mut record =
            read_record(&self.root, id)?.ok_or_else(|| format!("No existe el cambio '{id}'."))?;
        if !record.applied {
            return Err(format!("El cambio '{id}' no se ha aplicado."));
        }
        if record.rolled_back {
            return Err(format!("El cambio '{id}' ya se revirtió."));
        }
        let backup = record
            .backup
            .as_ref()
            .ok_or_else(|| "No hay copia de seguridad para este cambio.".to_string())?;
        let backup_text = std::fs::read_to_string(backup)
            .with_context(|| format!("No se pudo leer la copia {backup}"))
            .map_err(|error| format!("{error:#}"))?;
        write_atomic(self.settings.config_path(), &backup_text, false)
            .map_err(|error| format!("{error:#}"))?;

        let config = Config::from_env().map_err(|error| format!("{error:#}"))?;
        self.settings
            .reload_from_config(config)
            .await
            .map_err(|error| error.message)?;

        record.rolled_back = true;
        write_record(&self.root, &record).map_err(|error| format!("{error:#}"))?;
        self.audit("rollback", &record, "rolled_back");

        Ok(ApplyOutcome {
            id: record.id,
            tier: record.tier,
            revision: self.settings.snapshot().await.revision,
            restart_required: record.tier == SettingTier::Restart,
        })
    }

    fn audit(&self, action: &str, record: &ChangeRecord, result: &str) {
        let entry = serde_json::json!({
            "at": now_secs(),
            "action": action,
            "id": record.id,
            "tier": record.tier,
            "fields": record.changes.iter().map(|line| line.field.as_str()).collect::<Vec<_>>(),
            "result": result,
        });
        if let Err(error) = append_audit(&self.root, &entry) {
            warn!(target: "management", "Failed to append audit entry: {error:#}");
        }
    }
}

/// Approve a pending change from a trusted local surface.
pub fn approve_pending(id: &str) -> Result<ChangeRecord, String> {
    let root = management_root()?;
    let mut record =
        read_record(&root, id)?.ok_or_else(|| format!("No existe el cambio '{id}'."))?;
    ensure_pending(&record)?;
    record.approved = true;
    write_record(&root, &record).map_err(|error| format!("{error:#}"))?;
    append_audit(
        &root,
        &serde_json::json!({
            "at": now_secs(),
            "action": "approve_cli",
            "id": record.id,
            "tier": record.tier,
            "result": "approved",
        }),
    )
    .map_err(|error| format!("{error:#}"))?;
    Ok(record)
}

pub fn list_pending() -> Result<Vec<ChangeRecord>, String> {
    let root = management_root()?;
    list_records(&root)
}

fn management_root_for(config_path: &Path) -> Result<PathBuf> {
    let parent = config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(parent.join("management"))
}

fn management_root() -> Result<PathBuf, String> {
    let path = active_config_path().map_err(|error| format!("{error:#}"))?;
    management_root_for(&path).map_err(|error| format!("{error:#}"))
}

fn record_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !id.starts_with("chg_")
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err("Identificador de cambio inválido.".to_string());
    }
    Ok(root.join("pending").join(format!("{id}.json")))
}

fn write_record(root: &Path, record: &ChangeRecord) -> Result<()> {
    let path = record_path(root, &record.id).map_err(anyhow::Error::msg)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(record)?;
    write_atomic(&path, &text, true)
}

fn read_record(root: &Path, id: &str) -> Result<Option<ChangeRecord>, String> {
    let path = record_path(root, id)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("No se pudo leer {}: {error}", path.display())),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("Registro de cambio inválido: {error}"))
}

fn list_records(root: &Path) -> Result<Vec<ChangeRecord>, String> {
    let dir = root.join("pending");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("No se pudo leer {}: {error}", dir.display())),
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match serde_json::from_str::<ChangeRecord>(&text) {
            Ok(record) => records.push(record),
            Err(error) => {
                warn!(target: "management", "Ignoring invalid pending record {}: {error}", path.display())
            }
        }
    }
    records.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(records)
}

fn ensure_pending(record: &ChangeRecord) -> Result<(), String> {
    if record.applied {
        return Err(format!("El cambio '{}' ya se aplicó.", record.id));
    }
    if record.rolled_back {
        return Err(format!("El cambio '{}' ya se revirtió.", record.id));
    }
    if now_secs() > record.expires_at {
        return Err(format!(
            "El cambio '{}' caducó. Vuelve a prepararlo.",
            record.id
        ));
    }
    Ok(())
}

fn backup_config(config_path: &Path, root: &Path, id: &str) -> Result<Option<PathBuf>> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Failed to read the active config for backup"),
    };
    let dir = root.join("backups");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}-{id}.toml", now_secs()));
    write_atomic(&path, &text, true)?;
    Ok(Some(path))
}

fn diff_configs(before: &Config, after: &Config) -> Vec<ChangeLine> {
    SETTING_SPECS
        .iter()
        .filter_map(|spec| {
            let old = config_value(before, spec.key);
            let new = config_value(after, spec.key);
            (old != new).then(|| ChangeLine {
                field: spec.key.to_string(),
                from: display_value(&old),
                to: display_value(&new),
            })
        })
        .collect()
}

fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "-".to_string(),
        Value::String(text) if text.is_empty() => "(vacío)".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn format_field_errors(errors: &[FieldError]) -> String {
    errors
        .iter()
        .map(|error| format!("{}: {}", error.field, error.message))
        .collect::<Vec<_>>()
        .join("; ")
}

fn append_audit(root: &Path, entry: &Value) -> Result<()> {
    let path = root.join("audit.jsonl");
    let line = serde_json::to_string(entry)?;
    use std::io::Write;
    std::fs::create_dir_all(root)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(file, "{line}")?;
    trim_audit(&path)?;
    Ok(())
}

fn trim_audit(path: &Path) -> Result<()> {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Ok(());
    };
    if metadata.len() <= AUDIT_LIMIT_BYTES {
        return Ok(());
    }
    let text = std::fs::read_to_string(path)?;
    let lines: Vec<&str> = text.lines().collect();
    let tail = &lines[lines.len().saturating_sub(AUDIT_KEEP_LINES)..];
    write_atomic(path, &format!("{}\n", tail.join("\n")), true)?;
    Ok(())
}

fn write_atomic(path: &Path, contents: &str, private: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "management".to_string());
    let temp = parent.join(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        now_secs()
    ));
    std::fs::write(&temp, contents)?;
    if private {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
        }
    }
    std::fs::rename(&temp, path)?;
    Ok(())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Keys exposed by the management tool, for documentation/tests.
pub fn manageable_keys() -> HashSet<&'static str> {
    SETTING_SPECS.iter().map(|spec| spec.key).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_env_lock;
    use seneschal_common::settings::HotSettings;
    use seneschal_core::audio::output::AudioOutput;
    use seneschal_core::tts::TtsEngine;
    use seneschal_core::tts::mock_tts::MockTts;
    use tokio::sync::{RwLock, mpsc};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn service(_path: &Path) -> Arc<SettingsService> {
        let (hot_tx, _hot_rx) = mpsc::channel(4);
        let tts = Arc::new(RwLock::new(TtsEngine::Mock(MockTts::new().0)));
        let output = Arc::new(AudioOutput::null());
        let hot = Arc::new(std::sync::Mutex::new(HotSettings {
            language: "es".to_string(),
            wake_word: "seneschal".to_string(),
        }));
        Arc::new(
            SettingsService::new(Config::embedded_defaults(), tts, output, hot, hot_tx).unwrap(),
        )
    }

    fn with_temp_config<T>(f: impl FnOnce(&Path) -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seneschal.pro.toml");
        std::fs::write(&path, "output_volume = 0.5\n").unwrap();
        let path_str = path.to_string_lossy().into_owned();
        let _guard = config_env_lock().lock().unwrap();
        temp_env::with_var("SENECHAL_CONFIG_FILE", Some(path_str.as_str()), || f(&path))
    }

    #[test]
    fn prepare_builds_a_diff_and_requires_approval() {
        with_temp_config(|path| {
            let runtime = runtime();
            runtime.block_on(async {
                let service = service(path);
                let management = ManagementService::new(Arc::clone(&service)).unwrap();
                let patch: SettingsPatch =
                    serde_json::from_value(serde_json::json!({ "output_volume": 0.25 })).unwrap();
                let prepared = management.prepare(patch).await.unwrap();
                assert_eq!(prepared.tier, SettingTier::Hot);
                assert_eq!(prepared.changes[0].field, "output_volume");
                assert!(!prepared.restart_required);

                let outcome = management.apply(&prepared.id).await.unwrap_err();
                assert!(outcome.contains("no está aprobado"));
            });
        });
    }

    #[test]
    fn approved_change_applies_and_rolls_back() {
        with_temp_config(|path| {
            let runtime = runtime();
            runtime.block_on(async {
                let service = service(path);
                let management = ManagementService::new(Arc::clone(&service)).unwrap();
                let patch: SettingsPatch =
                    serde_json::from_value(serde_json::json!({ "output_volume": 0.25 })).unwrap();
                let prepared = management.prepare(patch).await.unwrap();
                management.approve(&prepared.id).unwrap();
                let outcome = management.apply(&prepared.id).await.unwrap();
                assert_eq!(outcome.tier, SettingTier::Hot);
                assert_eq!(service.config().await.output_volume, 0.25);

                let rollback = management.rollback(&prepared.id).await.unwrap();
                assert_eq!(rollback.tier, SettingTier::Hot);
                assert_eq!(service.config().await.output_volume, 0.5);
                assert_eq!(
                    std::fs::read_to_string(path).unwrap(),
                    "output_volume = 0.5\n"
                );
            });
        });
    }

    #[test]
    fn presentation_restart_change_requires_approval_and_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seneschal.pro.toml");
        let original = "output_volume = 0.5\n";
        std::fs::write(&path, original).unwrap();
        let path_str = path.to_string_lossy().into_owned();
        let _guard = config_env_lock().lock().unwrap();
        temp_env::with_vars(
            [
                ("SENECHAL_CONFIG_FILE", Some(path_str.as_str())),
                ("PRESENTATION_PORT", None),
                ("PRESENTATION_HOST", None),
                ("PRESENTATION_ACCESS_TOKEN", None),
            ],
            || {
                runtime().block_on(async {
                    let mut config = Config::embedded_defaults();
                    config.presentation_access_token =
                        "0123456789abcdef0123456789abcdef".to_string();
                    let (hot_tx, _hot_rx) = mpsc::channel(4);
                    let tts = Arc::new(RwLock::new(TtsEngine::Mock(MockTts::new().0)));
                    let output = Arc::new(AudioOutput::null());
                    let hot = Arc::new(std::sync::Mutex::new(HotSettings {
                        language: "es".to_string(),
                        wake_word: "seneschal".to_string(),
                    }));
                    let settings =
                        Arc::new(SettingsService::new(config, tts, output, hot, hot_tx).unwrap());
                    let management = ManagementService::new(Arc::clone(&settings)).unwrap();
                    let patch: SettingsPatch = serde_json::from_value(serde_json::json!({
                        "presentation_port": 9005,
                        "presentation_host": "0.0.0.0"
                    }))
                    .unwrap();

                    let prepared = management.prepare(patch).await.unwrap();
                    assert_eq!(prepared.tier, SettingTier::Restart);
                    assert!(prepared.restart_required);
                    assert!(
                        prepared
                            .changes
                            .iter()
                            .any(|change| change.field == "presentation_port")
                    );
                    let error = management.apply(&prepared.id).await.unwrap_err();
                    assert!(error.contains("no está aprobado"), "{error}");

                    management.approve(&prepared.id).unwrap();
                    let outcome = management.apply(&prepared.id).await.unwrap();
                    assert!(outcome.restart_required);
                    assert_eq!(settings.config().await.presentation_port, Some(9005));
                    let persisted = std::fs::read_to_string(&path).unwrap();
                    assert!(persisted.contains("presentation_port = 9005"));
                    assert!(
                        !serde_json::to_string(&settings.snapshot().await)
                            .unwrap()
                            .contains("0123456789abcdef0123456789abcdef")
                    );

                    management.rollback(&prepared.id).await.unwrap();
                    assert_eq!(settings.config().await.presentation_port, None);
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
                });
            },
        );
    }

    #[test]
    fn credentials_are_rejected_before_a_record_is_written() {
        with_temp_config(|path| {
            let runtime = runtime();
            runtime.block_on(async {
                let service = service(path);
                let management = ManagementService::new(Arc::clone(&service)).unwrap();
                let patch: SettingsPatch =
                    serde_json::from_value(serde_json::json!({ "llm_api_key": "secret" })).unwrap();
                let errors = management.prepare(patch).await.unwrap_err();
                assert!(errors.iter().any(|error| error.field == "llm_api_key"));
                assert!(management.list().unwrap().is_empty());
            });
        });
    }

    #[test]
    fn approval_survives_the_prepare_process() {
        with_temp_config(|_path| {
            let runtime = runtime();
            runtime.block_on(async {
                let service = service(_path);
                let management = ManagementService::new(Arc::clone(&service)).unwrap();
                let patch: SettingsPatch =
                    serde_json::from_value(serde_json::json!({ "language": "en" })).unwrap();
                let prepared = management.prepare(patch).await.unwrap();
                let approved = approve_pending(&prepared.id).unwrap();
                assert!(approved.approved);
                assert_eq!(
                    management.get(&prepared.id).unwrap().unwrap().id,
                    prepared.id
                );
            });
        });
    }

    #[test]
    fn record_ids_cannot_traverse_paths() {
        let root = Path::new("/tmp/does-not-matter");
        assert!(record_path(root, "../etc/passwd").is_err());
        assert!(record_path(root, "chg_abc").is_ok());
    }
}
