//! MCP inventory and staged configuration changes.
//!
//! This first slice manages the `[[mcp_servers]]` table with external approval
//! and a handshake probe before persisting. The running process still loads MCP
//! servers at startup, so a successful apply reports `restart_required`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use seneschal_common::tools::Tool;
use seneschal_mcp::mcp::McpClient;

use crate::self_help::RuntimeCapabilities;

/// Static concierge prompt guidance for the MCP management tool.
pub const MCP_WORKER_GUIDANCE: &str = "\n\n## MCP\n\
     Usa `seneschal_mcp` para inventariar y preparar cambios de servidores MCP. \
     No puedes aprobar: el usuario usa `seneschal --approve-mcp <id>`. Un apply \
     hace handshake y exige reinicio; nunca afirmes que el servidor está activo \
     hasta que el proceso se haya reiniciado.\n";

const APPROVAL_TTL_SECS: u64 = 15 * 60;
const PROBE_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerDraft {
    pub name: String,
    pub command: Option<String>,
    pub url: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpInventoryEntry {
    pub name: String,
    pub transport: String,
    pub timeout_secs: u64,
    pub scope: String,
    pub tools: Vec<String>,
    pub env_override: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAction {
    Upsert,
    Remove,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpChangeRecord {
    pub id: String,
    pub action: McpAction,
    pub draft: Option<McpServerDraft>,
    pub remove_name: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
    pub approved: bool,
    pub applied: bool,
    pub rolled_back: bool,
    pub backup: Option<String>,
    pub probe_tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreparedMcpChange {
    pub id: String,
    pub action: McpAction,
    pub name: String,
    pub transport: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct McpApplyOutcome {
    pub id: String,
    pub name: String,
    pub tools: Vec<String>,
    pub restart_required: bool,
}

#[derive(Clone)]
pub struct McpService {
    config_path: PathBuf,
    management_root: PathBuf,
    concierge: bool,
}

impl McpService {
    pub fn from_env(concierge: bool) -> Result<Self, String> {
        let config_path = seneschal_common::settings::active_config_path()
            .map_err(|error| format!("{error:#}"))?;
        let parent = config_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Ok(Self {
            config_path,
            management_root: parent.join("management").join("mcp"),
            concierge,
        })
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Configured servers plus the tools the current process registered.
    pub fn inventory(&self, capabilities: &RuntimeCapabilities) -> Vec<McpInventoryEntry> {
        let env_override = env_override();
        capabilities
            .mcp_servers
            .iter()
            .map(|server| McpInventoryEntry {
                name: server.name.clone(),
                transport: server.transport.clone(),
                timeout_secs: server.timeout_secs,
                scope: if self.concierge {
                    "workshop".to_string()
                } else {
                    "voice".to_string()
                },
                tools: server.tools.clone(),
                env_override,
            })
            .collect()
    }

    pub fn prepare_upsert(&self, draft: McpServerDraft) -> Result<PreparedMcpChange, String> {
        validate_draft(&draft)?;
        if env_override() {
            return Err(
                "MCPS o MCP_COMMAND están definidos en el entorno; ganan sobre el TOML y un cambio persistido no tendría efecto."
                    .to_string(),
            );
        }
        let transport = if draft.url.is_some() { "http" } else { "stdio" };
        self.prepare(McpAction::Upsert, Some(draft), None, transport)
    }

    pub fn prepare_remove(&self, name: &str) -> Result<PreparedMcpChange, String> {
        if env_override() {
            return Err(
                "MCPS o MCP_COMMAND están definidos en el entorno; no se puede eliminar un servidor desde el TOML."
                    .to_string(),
            );
        }
        if name.trim().is_empty() {
            return Err("Falta el nombre del servidor MCP.".to_string());
        }
        self.prepare(McpAction::Remove, None, Some(name.to_string()), "-")
    }

    fn prepare(
        &self,
        action: McpAction,
        draft: Option<McpServerDraft>,
        remove_name: Option<String>,
        transport: &str,
    ) -> Result<PreparedMcpChange, String> {
        let now = now_secs();
        let id = format!("mcp_{}", uuid::Uuid::new_v4().simple());
        let name = draft
            .as_ref()
            .map(|draft| draft.name.clone())
            .or_else(|| remove_name.clone())
            .unwrap_or_default();
        let record = McpChangeRecord {
            id: id.clone(),
            action,
            draft,
            remove_name,
            created_at: now,
            expires_at: now + APPROVAL_TTL_SECS,
            approved: false,
            applied: false,
            rolled_back: false,
            backup: None,
            probe_tools: Vec::new(),
        };
        write_record(&self.management_root, &record)?;
        append_audit(
            &self.management_root,
            &serde_json::json!({
                "at": now,
                "action": "prepare",
                "id": id,
                "mcp": name,
                "change": action,
            }),
        );
        Ok(PreparedMcpChange {
            id,
            action,
            name,
            transport: transport.to_string(),
            expires_in_secs: APPROVAL_TTL_SECS,
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<McpChangeRecord>, String> {
        read_record(&self.management_root, id)
    }

    pub fn pending(&self) -> Result<Vec<McpChangeRecord>, String> {
        list_records(&self.management_root)
    }

    pub async fn apply(&self, id: &str) -> Result<McpApplyOutcome, String> {
        let mut record = read_record(&self.management_root, id)?
            .ok_or_else(|| format!("No existe el cambio MCP '{id}'."))?;
        ensure_pending(&record)?;
        if !record.approved {
            return Err(format!(
                "El cambio '{id}' no está aprobado. Usa `seneschal --approve-mcp {id}`."
            ));
        }

        let mut probe_tools = Vec::new();
        if let Some(draft) = &record.draft {
            probe_tools = probe_server(draft).await?;
        }

        let backup = backup_config(&self.config_path, &self.management_root, &record.id)?;
        let mut document = read_document(&self.config_path)?;
        match record.action {
            McpAction::Upsert => {
                let draft = record
                    .draft
                    .as_ref()
                    .ok_or_else(|| "El registro no contiene el servidor.".to_string())?;
                upsert_server(&mut document, draft)?;
            }
            McpAction::Remove => {
                let name = record
                    .remove_name
                    .as_deref()
                    .ok_or_else(|| "El registro no contiene el nombre a eliminar.".to_string())?;
                remove_server(&mut document, name)?;
            }
        }
        write_atomic(&self.config_path, &document.to_string())?;

        record.applied = true;
        record.backup = backup.map(|path| path.display().to_string());
        record.probe_tools = probe_tools.clone();
        write_record(&self.management_root, &record)?;
        append_audit(
            &self.management_root,
            &serde_json::json!({
                "at": now_secs(),
                "action": "apply",
                "id": record.id,
                "mcp": record.remove_name.clone().or_else(|| record.draft.as_ref().map(|draft| draft.name.clone())),
                "tools": probe_tools,
            }),
        );
        let name = record
            .remove_name
            .clone()
            .or_else(|| record.draft.as_ref().map(|draft| draft.name.clone()))
            .unwrap_or_default();
        Ok(McpApplyOutcome {
            id: record.id,
            name,
            tools: probe_tools,
            restart_required: true,
        })
    }

    pub fn rollback(&self, id: &str) -> Result<(), String> {
        let mut record = read_record(&self.management_root, id)?
            .ok_or_else(|| format!("No existe el cambio MCP '{id}'."))?;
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
        let text = std::fs::read_to_string(backup)
            .map_err(|error| format!("No se pudo leer la copia {backup}: {error}"))?;
        write_atomic(&self.config_path, &text)?;
        record.rolled_back = true;
        write_record(&self.management_root, &record)?;
        append_audit(
            &self.management_root,
            &serde_json::json!({
                "at": now_secs(),
                "action": "rollback",
                "id": record.id,
            }),
        );
        Ok(())
    }
}

/// Approve a staged MCP change from a trusted local surface.
pub fn approve_pending(id: &str) -> Result<McpChangeRecord, String> {
    let service = McpService::from_env(false)?;
    let mut record = read_record(&service.management_root, id)?
        .ok_or_else(|| format!("No existe el cambio MCP '{id}'."))?;
    ensure_pending(&record)?;
    record.approved = true;
    write_record(&service.management_root, &record)?;
    append_audit(
        &service.management_root,
        &serde_json::json!({
            "at": now_secs(),
            "action": "approve_cli",
            "id": record.id,
        }),
    );
    Ok(record)
}

fn validate_draft(draft: &McpServerDraft) -> Result<(), String> {
    if draft.name.trim().is_empty() {
        return Err("El servidor necesita un nombre.".to_string());
    }
    if !draft
        .name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("El nombre solo admite letras, números, guiones y guiones bajos.".to_string());
    }
    match (&draft.command, &draft.url) {
        (Some(command), None) if !command.trim().is_empty() => {}
        (None, Some(url)) if url.starts_with("http://") || url.starts_with("https://") => {}
        _ => {
            return Err(
                "Configura exactamente un transporte: `command` no vacío o `url` http(s)."
                    .to_string(),
            );
        }
    }
    if draft.timeout_secs == 0 {
        return Err("El timeout debe ser mayor que cero.".to_string());
    }
    Ok(())
}

async fn probe_server(draft: &McpServerDraft) -> Result<Vec<String>, String> {
    let result = if let Some(url) = &draft.url {
        McpClient::connect_http(url, PROBE_TIMEOUT_SECS, None, None).await
    } else {
        McpClient::spawn_and_init_with_handler(
            draft.command.as_deref().unwrap_or_default(),
            PROBE_TIMEOUT_SECS,
            None,
            None,
        )
        .await
    };
    match result {
        Ok((client, tools)) => {
            let names: Vec<String> = tools.into_iter().map(|tool| tool.name).collect();
            let _ = client.disconnect().await;
            Ok(names)
        }
        Err(error) => Err(format!(
            "El handshake MCP falló; no se ha persistido el cambio: {error}"
        )),
    }
}

fn env_override() -> bool {
    std::env::var("MCPS").is_ok() || std::env::var("MCP_COMMAND").is_ok()
}

fn read_document(path: &Path) -> Result<toml_edit::DocumentMut, String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("El TOML activo no se pudo parsear: {error}"))
}

fn upsert_server(
    document: &mut toml_edit::DocumentMut,
    draft: &McpServerDraft,
) -> Result<(), String> {
    if !document.contains_key("mcp_servers") {
        document["mcp_servers"] = toml_edit::ArrayOfTables::new().into();
    }
    let tables = document["mcp_servers"]
        .as_array_of_tables_mut()
        .ok_or_else(|| "`mcp_servers` no es un array de tablas.".to_string())?;
    let mut table = toml_edit::Table::new();
    table["name"] = toml_edit::value(draft.name.clone());
    if let Some(command) = &draft.command {
        table["command"] = toml_edit::value(command.clone());
    }
    if let Some(url) = &draft.url {
        table["url"] = toml_edit::value(url.clone());
    }
    table["tool_timeout_secs"] = toml_edit::value(draft.timeout_secs as i64);

    let existing_index = tables.iter().position(|existing| {
        existing
            .get("name")
            .and_then(|name| name.as_str())
            .map(|name| name == draft.name)
            .unwrap_or(false)
    });
    if let Some(index) = existing_index {
        tables.remove(index);
    }
    tables.push(table);
    Ok(())
}

fn remove_server(document: &mut toml_edit::DocumentMut, name: &str) -> Result<(), String> {
    let Some(tables) = document["mcp_servers"].as_array_of_tables_mut() else {
        return Err("`mcp_servers` no es un array de tablas.".to_string());
    };
    let Some(index) = tables.iter().position(|table| {
        table
            .get("name")
            .and_then(|name| name.as_str())
            .map(|value| value == name)
            .unwrap_or(false)
    }) else {
        return Err(format!("No hay un servidor MCP llamado '{name}'."));
    };
    tables.remove(index);
    Ok(())
}

fn backup_config(path: &Path, root: &Path, id: &str) -> Result<Option<PathBuf>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("No se pudo leer la configuración: {error}")),
    };
    let dir = root.join("backups");
    std::fs::create_dir_all(&dir).map_err(|error| format!("{error}"))?;
    let backup = dir.join(format!("{}-{id}.toml", now_secs()));
    write_atomic(&backup, &text)?;
    Ok(Some(backup))
}

fn record_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !id.starts_with("mcp_")
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err("Identificador MCP inválido.".to_string());
    }
    Ok(root.join("pending").join(format!("{id}.json")))
}

fn write_record(root: &Path, record: &McpChangeRecord) -> Result<(), String> {
    let path = record_path(root, &record.id)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{error}"))?;
    }
    let text = serde_json::to_string_pretty(record).map_err(|error| format!("{error}"))?;
    write_atomic(&path, &text)
}

fn read_record(root: &Path, id: &str) -> Result<Option<McpChangeRecord>, String> {
    let path = record_path(root, id)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("No se pudo leer {}: {error}", path.display())),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("Registro MCP inválido: {error}"))
}

fn list_records(root: &Path) -> Result<Vec<McpChangeRecord>, String> {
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
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(record) = serde_json::from_str::<McpChangeRecord>(&text)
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

fn ensure_pending(record: &McpChangeRecord) -> Result<(), String> {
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

fn append_audit(root: &Path, entry: &serde_json::Value) {
    use std::io::Write;
    let path = root.join("audit.jsonl");
    let line = match serde_json::to_string(entry) {
        Ok(line) => line,
        Err(_) => return,
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{line}");
    }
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
        .unwrap_or_else(|| "config.toml".to_string());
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
pub struct McpManageTool {
    service: Arc<McpService>,
    capabilities: Arc<RwLock<RuntimeCapabilities>>,
}

impl McpManageTool {
    pub fn new(service: Arc<McpService>, capabilities: Arc<RwLock<RuntimeCapabilities>>) -> Self {
        Self {
            service,
            capabilities,
        }
    }

    fn render_inventory(&self) -> String {
        let capabilities = self
            .capabilities
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let entries = self.service.inventory(&capabilities);
        if entries.is_empty() {
            return "No hay servidores MCP configurados.".to_string();
        }
        let mut output = String::from("[MCP CONFIGURADOS]\n");
        for entry in entries {
            output.push_str(&format!(
                "- {} ({}; timeout {}s; scope {}; override entorno={}; herramientas: {})\n",
                entry.name,
                entry.transport,
                entry.timeout_secs,
                entry.scope,
                entry.env_override,
                if entry.tools.is_empty() {
                    "ninguna".to_string()
                } else {
                    entry.tools.join(", ")
                }
            ));
        }
        output
    }
}

#[async_trait]
impl Tool for McpManageTool {
    fn name(&self) -> &str {
        "seneschal_mcp"
    }

    fn description(&self) -> &str {
        "Gestiona servidores MCP con inventario y cambios aprobados. Acciones: list, \
         prepare_upsert (name, command|url, timeout_secs), prepare_remove (name), status, \
         list_pending, apply y rollback. El modelo no puede aprobar: el usuario usa \
         `seneschal --approve-mcp <id>`. Un apply realiza handshake y exige reinicio."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "prepare_upsert", "prepare_remove", "status", "list_pending", "apply", "rollback"]
                },
                "name": {"type": "string"},
                "command": {"type": "string"},
                "url": {"type": "string"},
                "timeout_secs": {"type": "integer"},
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
            "list" => self.render_inventory(),
            "prepare_upsert" => {
                let name = parsed
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                let command = parsed
                    .get("command")
                    .and_then(|value| value.as_str())
                    .map(|value| value.to_string());
                let url = parsed
                    .get("url")
                    .and_then(|value| value.as_str())
                    .map(|value| value.to_string());
                let timeout_secs = parsed
                    .get("timeout_secs")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(30);
                let draft = McpServerDraft {
                    name,
                    command,
                    url,
                    timeout_secs,
                };
                match self.service.prepare_upsert(draft) {
                    Ok(prepared) => render_prepared(&prepared),
                    Err(error) => format!("Cambio MCP rechazado: {error}"),
                }
            }
            "prepare_remove" => {
                let name = parsed
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                match self.service.prepare_remove(name) {
                    Ok(prepared) => render_prepared(&prepared),
                    Err(error) => format!("Cambio MCP rechazado: {error}"),
                }
            }
            "apply" => match self.service.apply(change_id).await {
                Ok(outcome) => format!(
                    "Servidor MCP '{}' persistido. Handshake OK: {} herramienta(s) [{}]. \
                     Reinicia Seneschal para activarlo.",
                    outcome.name,
                    outcome.tools.len(),
                    outcome.tools.join(", ")
                ),
                Err(error) => format!("No se pudo aplicar: {error}"),
            },
            "rollback" => match self.service.rollback(change_id) {
                Ok(()) => "Cambio MCP revertido. Reinicia para volver a la configuración anterior."
                    .to_string(),
                Err(error) => format!("No se pudo revertir: {error}"),
            },
            "status" => match self.service.get(change_id) {
                Ok(Some(record)) => format!(
                    "Cambio {}: acción={:?}, aprobado={}, aplicado={}, revertido={}, herramientas={:?}.",
                    record.id,
                    record.action,
                    record.approved,
                    record.applied,
                    record.rolled_back,
                    record.probe_tools
                ),
                Ok(None) => format!("No existe el cambio MCP '{change_id}'."),
                Err(error) => error,
            },
            "list_pending" => match self.service.pending() {
                Ok(records) if records.is_empty() => "No hay cambios MCP pendientes.".to_string(),
                Ok(records) => {
                    let mut output = String::from("[CAMBIOS MCP PENDIENTES]\n");
                    for record in records.iter().take(10) {
                        output.push_str(&format!(
                            "- {} {:?} aprobado={} aplicado={}\n",
                            record.id, record.action, record.approved, record.applied
                        ));
                    }
                    output
                }
                Err(error) => error,
            },
            "approve" => "La aprobación no está disponible para el modelo. Usa \
                 `seneschal --approve-mcp <id>`."
                .to_string(),
            other => format!("Acción desconocida '{other}'."),
        }
    }
}

fn render_prepared(prepared: &PreparedMcpChange) -> String {
    format!(
        "[CAMBIO MCP PREPARADO — NO APLICADO]\nID: {}\nAcción: {:?}\nServidor: {}\nTransporte: {}\n\n\
         Aprobación requerida: `seneschal --approve-mcp {}` (caduca en {} s). \
         Después usa action=apply. El apply hará un handshake y exigirá reinicio.",
        prepared.id,
        prepared.action,
        prepared.name,
        prepared.transport,
        prepared.id,
        prepared.expires_in_secs
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> McpServerDraft {
        McpServerDraft {
            name: "demo".into(),
            command: Some("bunx demo-mcp".into()),
            url: None,
            timeout_secs: 30,
        }
    }

    #[test]
    fn validates_exactly_one_transport() {
        assert!(validate_draft(&draft()).is_ok());
        assert!(
            validate_draft(&McpServerDraft {
                url: Some("http://localhost:1".into()),
                ..draft()
            })
            .is_err()
        );
        assert!(
            validate_draft(&McpServerDraft {
                command: None,
                ..draft()
            })
            .is_err()
        );
    }

    #[test]
    fn upsert_and_remove_preserve_other_tables() {
        let mut document = "# keep\nunknown = 1\n"
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        upsert_server(&mut document, &draft()).unwrap();
        let text = document.to_string();
        assert!(text.contains("# keep"));
        assert!(text.contains("[[mcp_servers]]"));
        assert!(text.contains("name = \"demo\""));

        remove_server(&mut document, "demo").unwrap();
        assert!(!document.to_string().contains("name = \"demo\""));
    }

    #[test]
    fn prepared_change_requires_approval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seneschal.pro.toml");
        std::fs::write(&path, "").unwrap();
        let service = McpService {
            config_path: path,
            management_root: dir.path().join("management").join("mcp"),
            concierge: true,
        };
        let prepared = service.prepare_upsert(draft()).unwrap();
        assert!(prepared.id.starts_with("mcp_"));
        let error = service.pending().unwrap();
        assert_eq!(error.len(), 1);
    }

    #[test]
    fn record_ids_cannot_traverse_paths() {
        assert!(record_path(Path::new("/tmp"), "../../etc/passwd").is_err());
        assert!(record_path(Path::new("/tmp"), "mcp_abc").is_ok());
    }
}
