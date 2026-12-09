//! Assisted creation of local plugin feature packs.
//!
//! The model can prepare a `plugin.toml` (plus an optional sibling
//! `config.toml`), but a trusted local surface must approve it. Applying writes
//! the directory, adds its path to the TOML `plugins` array and reloads the
//! catalogue. Activation is a separate `switch_plugin` step.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use seneschal_common::tools::Tool;
use seneschal_plugins::{PluginManager, PluginManifest};

use crate::self_help::RuntimeCapabilities;

/// Static concierge prompt guidance for plugin creation.
pub const PLUGIN_WORKER_GUIDANCE: &str = "\n\n## PLUGINS\n\
     Usa `plugin_manage` para listar y preparar feature packs locales. Un \
     feature pack puede añadir prompt, MCP y agentes; no lo crees sin mostrar el \
     manifiesto y pedir aprobación. El usuario aprueba con `seneschal \
     --approve-plugin <id>`. Después de crearlo, actívalo con `switch_plugin`. \
     Los plugins con permisos o prompt.mode=replace requieren autorización \
     explícita del proceso.\n";

const APPROVAL_TTL_SECS: u64 = 15 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginCreateRecord {
    pub id: String,
    pub name: String,
    pub manifest: String,
    pub config: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
    pub approved: bool,
    pub applied: bool,
    pub rolled_back: bool,
    pub backup: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreparedPlugin {
    pub id: String,
    pub name: String,
    pub path: String,
    pub expires_in_secs: u64,
}

#[derive(Clone)]
pub struct PluginService {
    manager: PluginManager,
    root: PathBuf,
    config_path: PathBuf,
    management_root: PathBuf,
}

impl PluginService {
    pub fn from_env(manager: PluginManager) -> Result<Self, String> {
        let config_path = seneschal_common::settings::active_config_path()
            .map_err(|error| format!("{error:#}"))?;
        let config_parent = config_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let root = std::env::var_os("SENESCHAL_PLUGINS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| config_parent.join("plugins"));
        let management_root = config_parent.join("management").join("plugins");
        std::fs::create_dir_all(&root).map_err(|error| format!("{error}"))?;
        std::fs::create_dir_all(&management_root).map_err(|error| format!("{error}"))?;
        Ok(Self {
            manager,
            root,
            config_path,
            management_root,
        })
    }

    pub fn list(&self) -> Vec<(String, String, bool)> {
        let active = self.manager.get_active();
        let mut names = self.manager.list_available();
        names.sort();
        names
            .into_iter()
            .map(|name| {
                let description = self
                    .manager
                    .get_manifest(&name)
                    .map(|manifest| manifest.description)
                    .unwrap_or_default();
                let is_active = active.as_deref() == Some(name.as_str());
                (name, description, is_active)
            })
            .collect()
    }

    pub fn prepare_create(
        &self,
        name: &str,
        manifest_toml: &str,
        config_toml: Option<&str>,
    ) -> Result<PreparedPlugin, String> {
        validate_name(name)?;
        if self.manager.get_manifest(name).is_some() || self.root.join(name).exists() {
            return Err(format!("El plugin '{name}' ya existe."));
        }
        let manifest = PluginManifest::from_str(manifest_toml)
            .map_err(|error| format!("Manifiesto inválido: {error}"))?;
        if manifest.name != name {
            return Err(
                "El `name` del manifiesto debe coincidir con el nombre del plugin.".to_string(),
            );
        }
        seneschal_plugins::validate_for_activation(&manifest)?;
        if let Some(config) = config_toml {
            let _: toml::Value =
                toml::from_str(config).map_err(|error| format!("config.toml inválido: {error}"))?;
        }
        let now = now_secs();
        let id = format!("plg_{}", uuid::Uuid::new_v4().simple());
        let record = PluginCreateRecord {
            id: id.clone(),
            name: name.to_string(),
            manifest: manifest_toml.to_string(),
            config: config_toml.map(str::to_string),
            created_at: now,
            expires_at: now + APPROVAL_TTL_SECS,
            approved: false,
            applied: false,
            rolled_back: false,
            backup: None,
        };
        write_record(&self.management_root, &record)?;
        Ok(PreparedPlugin {
            id,
            name: name.to_string(),
            path: self.root.join(name).display().to_string(),
            expires_in_secs: APPROVAL_TTL_SECS,
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<PluginCreateRecord>, String> {
        read_record(&self.management_root, id)
    }

    pub fn pending(&self) -> Result<Vec<PluginCreateRecord>, String> {
        list_records(&self.management_root)
    }

    pub fn apply(&self, id: &str) -> Result<PreparedPlugin, String> {
        let mut record = read_record(&self.management_root, id)?
            .ok_or_else(|| format!("No existe el cambio de plugin '{id}'."))?;
        ensure_pending(&record)?;
        if !record.approved {
            return Err(format!(
                "El cambio '{id}' no está aprobado. Usa `seneschal --approve-plugin {id}`."
            ));
        }
        let dir = self.root.join(&record.name);
        if dir.exists() {
            return Err(format!("El directorio {} ya existe.", dir.display()));
        }
        let backup = backup_config(&self.config_path, &self.management_root, &record.id)?;
        std::fs::create_dir_all(&dir).map_err(|error| format!("{error}"))?;
        write_atomic(&dir.join("plugin.toml"), &record.manifest)?;
        if let Some(config) = &record.config {
            write_atomic(&dir.join("config.toml"), config)?;
        }
        append_plugin_path(&self.config_path, &dir)?;
        self.manager.reload(std::slice::from_ref(&dir));
        record.applied = true;
        record.backup = backup.map(|path| path.display().to_string());
        write_record(&self.management_root, &record)?;
        Ok(PreparedPlugin {
            id: record.id,
            name: record.name,
            path: dir.display().to_string(),
            expires_in_secs: 0,
        })
    }

    pub fn rollback(&self, id: &str) -> Result<(), String> {
        let mut record = read_record(&self.management_root, id)?
            .ok_or_else(|| format!("No existe el cambio de plugin '{id}'."))?;
        if !record.applied {
            return Err(format!("El cambio '{id}' no se ha aplicado."));
        }
        if record.rolled_back {
            return Err(format!("El cambio '{id}' ya se revirtió."));
        }
        let dir = self.root.join(&record.name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|error| format!("{error}"))?;
        }
        if let Some(backup) = &record.backup {
            let text = std::fs::read_to_string(backup).map_err(|error| format!("{error}"))?;
            write_atomic(&self.config_path, &text)?;
        }
        record.rolled_back = true;
        write_record(&self.management_root, &record)?;
        Ok(())
    }
}

/// Approve a staged plugin creation from a trusted local surface.
pub fn approve_pending(id: &str) -> Result<PluginCreateRecord, String> {
    let config_path =
        seneschal_common::settings::active_config_path().map_err(|error| format!("{error:#}"))?;
    let parent = config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = parent.join("management").join("plugins");
    let mut record =
        read_record(&root, id)?.ok_or_else(|| format!("No existe el cambio de plugin '{id}'."))?;
    ensure_pending(&record)?;
    record.approved = true;
    write_record(&root, &record)?;
    Ok(record)
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("El nombre debe tener entre 1 y 64 caracteres.".to_string());
    }
    if !name.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
    }) {
        return Err("El nombre solo admite minúsculas, números y guiones.".to_string());
    }
    Ok(())
}

fn append_plugin_path(config_path: &Path, plugin_dir: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(config_path).unwrap_or_default();
    let mut document = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("TOML inválido: {error}"))?;
    if !document.contains_key("plugins") {
        document["plugins"] = toml_edit::Array::new().into();
    }
    let array = document["plugins"]
        .as_array_mut()
        .ok_or_else(|| "`plugins` no es un array.".to_string())?;
    let path = plugin_dir.display().to_string();
    if !array
        .iter()
        .any(|value| value.as_str() == Some(path.as_str()))
    {
        array.push(path);
    }
    write_atomic(config_path, &document.to_string())
}

fn backup_config(path: &Path, root: &Path, id: &str) -> Result<Option<PathBuf>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{error}")),
    };
    let dir = root.join("backups");
    std::fs::create_dir_all(&dir).map_err(|error| format!("{error}"))?;
    let path = dir.join(format!("{}-{id}.toml", now_secs()));
    write_atomic(&path, &text)?;
    Ok(Some(path))
}

fn record_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !id.starts_with("plg_")
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err("Identificador de plugin inválido.".to_string());
    }
    Ok(root.join(format!("{id}.json")))
}

fn write_record(root: &Path, record: &PluginCreateRecord) -> Result<(), String> {
    let path = record_path(root, &record.id)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{error}"))?;
    }
    let text = serde_json::to_string_pretty(record).map_err(|error| format!("{error}"))?;
    write_atomic(&path, &text)
}

fn read_record(root: &Path, id: &str) -> Result<Option<PluginCreateRecord>, String> {
    let path = record_path(root, id)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{error}")),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("Registro de plugin inválido: {error}"))
}

fn list_records(root: &Path) -> Result<Vec<PluginCreateRecord>, String> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{error}")),
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<PluginCreateRecord>(&text)
        {
            records.push(record);
        }
    }
    records.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(records)
}

fn ensure_pending(record: &PluginCreateRecord) -> Result<(), String> {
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

fn write_atomic(path: &Path, contents: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| format!("{error}"))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plugin".to_string());
    let temp = parent.join(format!(".{file_name}.tmp.{}", now_secs()));
    std::fs::write(&temp, contents).map_err(|error| format!("{error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temp, path).map_err(|error| format!("{error}"))?;
    Ok(())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct PluginManageTool {
    service: Arc<PluginService>,
    capabilities: Arc<RwLock<RuntimeCapabilities>>,
}

impl PluginManageTool {
    pub fn new(
        service: Arc<PluginService>,
        capabilities: Arc<RwLock<RuntimeCapabilities>>,
    ) -> Self {
        Self {
            service,
            capabilities,
        }
    }

    fn refresh_capabilities(&self) {
        let mut plugins = self.service.manager.list_available();
        plugins.sort();
        if let Ok(mut capabilities) = self.capabilities.write() {
            capabilities.plugins = plugins;
        }
    }
}

#[async_trait]
impl Tool for PluginManageTool {
    fn name(&self) -> &str {
        "plugin_manage"
    }

    fn description(&self) -> &str {
        "Gestiona feature packs locales. Acciones: list, prepare_create (name, manifest, \
         config opcional), status, list_pending, apply y rollback. El modelo no puede \
         aprobar: el usuario usa `seneschal --approve-plugin <id>`. Tras aplicar, activa \
         el plugin con switch_plugin."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "prepare_create", "status", "list_pending", "apply", "rollback"]
                },
                "name": {"type": "string"},
                "manifest": {"type": "string", "description": "Contenido completo de plugin.toml."},
                "config": {"type": "string", "description": "Contenido opcional de config.toml."},
                "change_id": {"type": "string"}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let parsed: serde_json::Value = match serde_json::from_str(args) {
            Ok(value) => value,
            Err(error) => return format!("Argumentos inválidos: {error}"),
        };
        let action = parsed
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let change_id = parsed
            .get("change_id")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        match action {
            "list" => {
                let plugins = self.service.list();
                if plugins.is_empty() {
                    return "No hay plugins disponibles.".to_string();
                }
                let mut output = String::from("[PLUGINS DISPONIBLES]\n");
                for (name, description, active) in plugins {
                    output.push_str(&format!(
                        "- {}: {}{}\n",
                        name,
                        description,
                        if active { " (activo)" } else { "" }
                    ));
                }
                output
            }
            "prepare_create" => {
                let name = parsed
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let manifest = parsed
                    .get("manifest")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let config = parsed.get("config").and_then(|value| value.as_str());
                match self.service.prepare_create(name, manifest, config) {
                    Ok(prepared) => format!(
                        "[PLUGIN PREPARADO — NO CREADO]\nID: {}\nNombre: {}\nRuta: {}\n\n\
                         Aprobación requerida: `seneschal --approve-plugin {}` (caduca en {} s). \
                         Después usa action=apply y luego switch_plugin para activarlo.",
                        prepared.id,
                        prepared.name,
                        prepared.path,
                        prepared.id,
                        prepared.expires_in_secs
                    ),
                    Err(error) => format!("Plugin rechazado: {error}"),
                }
            }
            "apply" => match self.service.apply(change_id) {
                Ok(prepared) => {
                    self.refresh_capabilities();
                    format!(
                        "Plugin '{}' creado en {}. Actívalo con switch_plugin('{}').",
                        prepared.name, prepared.path, prepared.name
                    )
                }
                Err(error) => format!("No se pudo aplicar: {error}"),
            },
            "rollback" => match self.service.rollback(change_id) {
                Ok(()) => {
                    self.refresh_capabilities();
                    "Plugin revertido y eliminado del catálogo. Los cambios de activación requieren reinicio."
                        .to_string()
                }
                Err(error) => format!("No se pudo revertir: {error}"),
            },
            "status" => match self.service.get(change_id) {
                Ok(Some(record)) => format!(
                    "Cambio {}: plugin={}, aprobado={}, aplicado={}, revertido={}.",
                    record.id, record.name, record.approved, record.applied, record.rolled_back
                ),
                Ok(None) => format!("No existe el cambio de plugin '{change_id}'."),
                Err(error) => error,
            },
            "list_pending" => match self.service.pending() {
                Ok(records) if records.is_empty() => {
                    "No hay cambios de plugin pendientes.".to_string()
                }
                Ok(records) => {
                    let mut output = String::from("[CAMBIOS DE PLUGIN PENDIENTES]\n");
                    for record in records.iter().take(10) {
                        output.push_str(&format!(
                            "- {} {} aprobado={} aplicado={}\n",
                            record.id, record.name, record.approved, record.applied
                        ));
                    }
                    output
                }
                Err(error) => error,
            },
            "approve" => "La aprobación no está disponible para el modelo. Usa \
                 `seneschal --approve-plugin <id>`."
                .to_string(),
            other => format!("Acción desconocida '{other}'."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_slug_and_manifest_name() {
        assert!(validate_name("focus").is_ok());
        assert!(validate_name("../escape").is_err());
        assert!(validate_name("Focus").is_err());
    }

    #[test]
    fn prepared_plugin_requires_approval_and_applies() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("seneschal.pro.toml");
        std::fs::write(&config, "# keep\n").unwrap();
        let config_str = config.to_string_lossy().into_owned();
        temp_env::with_var("SENECHAL_CONFIG_FILE", Some(config_str.as_str()), || {
            let manager = PluginManager::new(&[]);
            let service = PluginService::from_env(manager.clone()).unwrap();
            let manifest = "name = \"focus\"\nassistant_name = \"Focus\"\ndescription = \"Focus pack\"\nversion = \"1\"\n[prompt]\nmode = \"append\"\ncontent = \"Sé breve.\"\n";
            let prepared = service.prepare_create("focus", manifest, None).unwrap();
            assert!(service.apply(&prepared.id).is_err());
            approve_pending(&prepared.id).unwrap();
            service.apply(&prepared.id).unwrap();
            assert!(service.list().iter().any(|(name, _, _)| name == "focus"));
            let text = std::fs::read_to_string(&config).unwrap();
            assert!(text.contains("plugins = ["));
            service.rollback(&prepared.id).unwrap();
            assert!(!service.root.join("focus").exists());
        });
    }
}
