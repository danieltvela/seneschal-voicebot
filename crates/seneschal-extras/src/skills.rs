//! Native skills: on-demand instruction documents with staged writes.
//!
//! Skills use the Agent Skills `SKILL.md` shape (name + description
//! frontmatter). The concierge gets a compact index from `skill_list` and loads
//! a document only through `skill_view`. Writes are prepared, approved on a
//! trusted local surface, then applied by `skill_manage`; the model cannot
//! approve its own skill changes.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tracing::warn;

use seneschal_common::tools::Tool;

use crate::self_help::RuntimeCapabilities;

/// Static concierge prompt guidance; the tools are registered only when a
/// skills directory is available.
pub const SKILLS_WORKER_GUIDANCE: &str = "\n\n## SKILLS NATIVAS\n\
     Cuando una tarea requiera un procedimiento que no esté en el prompt, usa \
     `skill_list` para ver el índice y `skill_view` para cargar solo la skill \
     relevante. Para crear o modificar skills usa `skill_manage`: prepare el \
     cambio y pide al usuario que lo apruebe con `seneschal --approve-skill \
     <id>`; no puedes aprobar tus propios cambios. No ejecutes scripts de una \
     skill automáticamente.\n";

const MAX_SKILL_CHARS: usize = 24_000;
const MAX_READ_CHARS: usize = 16_000;
const APPROVAL_TTL_SECS: u64 = 15 * 60;
const ALLOWED_DIRS: &[&str] = &["references", "templates", "scripts", "assets", "examples"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub dir: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillAction {
    Create,
    Update,
    Delete,
    WriteFile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillChangeRecord {
    pub id: String,
    pub action: SkillAction,
    pub skill: String,
    pub file_path: String,
    pub new_content: Option<String>,
    pub old_content: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
    pub approved: bool,
    pub applied: bool,
    pub rolled_back: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreparedSkillChange {
    pub id: String,
    pub action: SkillAction,
    pub skill: String,
    pub file_path: String,
    pub chars: usize,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone)]
pub struct SkillService {
    root: PathBuf,
}

impl SkillService {
    pub fn from_env() -> Result<Self> {
        let root = match std::env::var_os("SENESCHAL_SKILLS_DIR") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => {
                let data = dirs::data_dir().context("No data directory for skills")?;
                data.join(if cfg!(target_os = "macos") {
                    "Seneschal"
                } else {
                    "seneschal"
                })
                .join("skills")
            }
        };
        Self::with_root(root)
    }

    pub fn with_root(root: PathBuf) -> Result<Self> {
        let service = Self { root };
        std::fs::create_dir_all(service.management_root())?;
        Ok(service)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Compact index for the concierge. Invalid skills are skipped.
    pub fn list(&self) -> Vec<SkillSummary> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };
        let mut skills = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(dir) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if dir.starts_with('.') {
                continue;
            }
            let skill_file = path.join("SKILL.md");
            let Ok(content) = std::fs::read_to_string(&skill_file) else {
                continue;
            };
            match parse_frontmatter(&content) {
                Ok((name, description)) => skills.push(SkillSummary {
                    name,
                    description,
                    dir: dir.to_string(),
                }),
                Err(error) => warn!(target: "skills", "Skipping {}: {error}", skill_file.display()),
            }
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        skills
    }

    pub fn view(&self, skill: &str, file_path: Option<&str>) -> Result<String, String> {
        let summary = self
            .find(skill)
            .ok_or_else(|| format!("No existe la skill '{skill}'."))?;
        let base = self.root.join(&summary.dir);
        let target = match file_path.filter(|path| !path.trim().is_empty()) {
            Some(path) => safe_child_path(&base, path)?,
            None => base.join("SKILL.md"),
        };
        let text = std::fs::read_to_string(&target)
            .map_err(|error| format!("No se pudo leer {}: {error}", target.display()))?;
        let text = truncate_chars(&text, MAX_READ_CHARS);
        Ok(format!(
            "[SKILL: {} — {}]\n\n{}",
            summary.name,
            summary.description,
            text.trim_end()
        ))
    }

    pub fn prepare_create(&self, content: &str) -> Result<PreparedSkillChange, String> {
        let (name, _) = parse_frontmatter(content)?;
        if self.find(&name).is_some() {
            return Err(format!(
                "La skill '{name}' ya existe. Usa action=update para modificarla."
            ));
        }
        self.prepare(SkillAction::Create, &name, "SKILL.md", content, None)
    }

    pub fn prepare_update(
        &self,
        skill: &str,
        content: &str,
    ) -> Result<PreparedSkillChange, String> {
        let (name, _) = parse_frontmatter(content)?;
        let summary = self
            .find(skill)
            .ok_or_else(|| format!("No existe la skill '{skill}'."))?;
        if name != summary.name && name != summary.dir {
            return Err(
                "El frontmatter `name` debe coincidir con la skill que se actualiza.".to_string(),
            );
        }
        let old = std::fs::read_to_string(self.root.join(&summary.dir).join("SKILL.md")).ok();
        self.prepare(SkillAction::Update, &summary.name, "SKILL.md", content, old)
    }

    pub fn prepare_delete(&self, skill: &str) -> Result<PreparedSkillChange, String> {
        let summary = self
            .find(skill)
            .ok_or_else(|| format!("No existe la skill '{skill}'."))?;
        let old = std::fs::read_to_string(self.root.join(&summary.dir).join("SKILL.md")).ok();
        self.prepare(SkillAction::Delete, &summary.name, "SKILL.md", "", old)
    }

    pub fn prepare_file(
        &self,
        skill: &str,
        file_path: &str,
        content: &str,
    ) -> Result<PreparedSkillChange, String> {
        let summary = self
            .find(skill)
            .ok_or_else(|| format!("No existe la skill '{skill}'."))?;
        validate_bounded(content)?;
        let _ = safe_child_path(&self.root.join(&summary.dir), file_path)?;
        let old =
            std::fs::read_to_string(safe_child_path(&self.root.join(&summary.dir), file_path)?)
                .ok();
        self.prepare(
            SkillAction::WriteFile,
            &summary.name,
            file_path,
            content,
            old,
        )
    }

    fn prepare(
        &self,
        action: SkillAction,
        skill: &str,
        file_path: &str,
        content: &str,
        old_content: Option<String>,
    ) -> Result<PreparedSkillChange, String> {
        validate_skill_name(skill)?;
        let now = now_secs();
        let id = format!("skl_{}", uuid::Uuid::new_v4().simple());
        let record = SkillChangeRecord {
            id: id.clone(),
            action,
            skill: skill.to_string(),
            file_path: file_path.to_string(),
            new_content: if action == SkillAction::Delete {
                None
            } else {
                Some(content.to_string())
            },
            old_content,
            created_at: now,
            expires_at: now + APPROVAL_TTL_SECS,
            approved: false,
            applied: false,
            rolled_back: false,
        };
        write_record(&self.management_root(), &record)?;
        append_audit(
            &self.management_root(),
            &serde_json::json!({
                "at": now,
                "action": "prepare",
                "id": id,
                "skill": skill,
                "change": action,
            }),
        );
        Ok(PreparedSkillChange {
            id,
            action,
            skill: skill.to_string(),
            file_path: file_path.to_string(),
            chars: content.chars().count(),
            expires_in_secs: APPROVAL_TTL_SECS,
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<SkillChangeRecord>, String> {
        read_record(&self.management_root(), id)
    }

    pub fn pending(&self) -> Result<Vec<SkillChangeRecord>, String> {
        list_records(&self.management_root())
    }

    pub fn apply(&self, id: &str) -> Result<SkillChangeRecord, String> {
        let mut record = read_record(&self.management_root(), id)?
            .ok_or_else(|| format!("No existe el cambio de skill '{id}'."))?;
        ensure_pending(&record)?;
        if !record.approved {
            return Err(format!(
                "El cambio '{id}' no está aprobado. Usa `seneschal --approve-skill {id}`."
            ));
        }
        let base = self.root.join(&record.skill);
        if !base.starts_with(&self.root) {
            return Err("La ruta de la skill escapa del directorio raíz.".to_string());
        }
        match record.action {
            SkillAction::Create | SkillAction::Update => {
                std::fs::create_dir_all(&base)
                    .map_err(|error| format!("No se pudo crear {}: {error}", base.display()))?;
                let content = record.new_content.as_deref().unwrap_or_default();
                write_atomic(&base.join("SKILL.md"), content)?;
            }
            SkillAction::WriteFile => {
                let target = safe_child_path(&base, &record.file_path)?;
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        format!("No se pudo crear {}: {error}", parent.display())
                    })?;
                }
                write_atomic(&target, record.new_content.as_deref().unwrap_or_default())?;
            }
            SkillAction::Delete => {
                if base.exists() {
                    std::fs::remove_dir_all(&base).map_err(|error| {
                        format!("No se pudo borrar {}: {error}", base.display())
                    })?;
                }
            }
        }
        record.applied = true;
        write_record(&self.management_root(), &record)?;
        append_audit(
            &self.management_root(),
            &serde_json::json!({
                "at": now_secs(),
                "action": "apply",
                "id": record.id,
                "skill": record.skill,
                "change": record.action,
            }),
        );
        Ok(record)
    }

    pub fn rollback(&self, id: &str) -> Result<SkillChangeRecord, String> {
        let mut record = read_record(&self.management_root(), id)?
            .ok_or_else(|| format!("No existe el cambio de skill '{id}'."))?;
        if !record.applied {
            return Err(format!("El cambio '{id}' no se ha aplicado."));
        }
        if record.rolled_back {
            return Err(format!("El cambio '{id}' ya se revirtió."));
        }
        let base = self.root.join(&record.skill);
        match record.action {
            SkillAction::Create => {
                if base.exists() {
                    std::fs::remove_dir_all(&base).map_err(|error| {
                        format!("No se pudo borrar {}: {error}", base.display())
                    })?;
                }
            }
            SkillAction::Update => {
                if let Some(old) = &record.old_content {
                    write_atomic(&base.join("SKILL.md"), old)?;
                }
            }
            SkillAction::WriteFile => {
                let target = safe_child_path(&base, &record.file_path)?;
                match &record.old_content {
                    Some(old) => write_atomic(&target, old)?,
                    None => {
                        let _ = std::fs::remove_file(&target);
                    }
                }
            }
            SkillAction::Delete => {
                if let Some(old) = &record.old_content {
                    std::fs::create_dir_all(&base)
                        .map_err(|error| format!("No se pudo crear {}: {error}", base.display()))?;
                    write_atomic(&base.join("SKILL.md"), old)?;
                }
            }
        }
        record.rolled_back = true;
        write_record(&self.management_root(), &record)?;
        append_audit(
            &self.management_root(),
            &serde_json::json!({
                "at": now_secs(),
                "action": "rollback",
                "id": record.id,
                "skill": record.skill,
            }),
        );
        Ok(record)
    }

    fn find(&self, name: &str) -> Option<SkillSummary> {
        self.list()
            .into_iter()
            .find(|skill| skill.name == name || skill.dir == name)
    }

    fn management_root(&self) -> PathBuf {
        self.root.join(".management")
    }
}

/// Approve a staged skill change from a trusted local surface.
pub fn approve_pending(id: &str) -> Result<SkillChangeRecord, String> {
    let service = SkillService::from_env().map_err(|error| format!("{error:#}"))?;
    let mut record = read_record(&service.management_root(), id)?
        .ok_or_else(|| format!("No existe el cambio de skill '{id}'."))?;
    ensure_pending(&record)?;
    record.approved = true;
    write_record(&service.management_root(), &record)?;
    append_audit(
        &service.management_root(),
        &serde_json::json!({
            "at": now_secs(),
            "action": "approve_cli",
            "id": record.id,
            "skill": record.skill,
        }),
    );
    Ok(record)
}

#[derive(Clone)]
pub struct SkillListTool {
    service: Arc<SkillService>,
}

impl SkillListTool {
    pub fn new(service: Arc<SkillService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl Tool for SkillListTool {
    fn name(&self) -> &str {
        "skill_list"
    }

    fn description(&self) -> &str {
        "Lista las skills nativas disponibles con su descripción. Úsala cuando necesites una \
         capacidad o procedimiento que no esté en el prompt. Después carga solo la skill \
         relevante con skill_view; no cargues todas."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn run(&self, _args: &str) -> String {
        let skills = self.service.list();
        if skills.is_empty() {
            return "No hay skills nativas instaladas.".to_string();
        }
        let mut output = format!("[SKILLS DISPONIBLES: {}]\n", skills.len());
        for skill in &skills {
            output.push_str(&format!("- {}: {}\n", skill.name, skill.description));
        }
        output.push_str("\nUsa skill_view con el nombre para cargar una skill completa.");
        output
    }
}

#[derive(Clone)]
pub struct SkillViewTool {
    service: Arc<SkillService>,
}

impl SkillViewTool {
    pub fn new(service: Arc<SkillService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl Tool for SkillViewTool {
    fn name(&self) -> &str {
        "skill_view"
    }

    fn description(&self) -> &str {
        "Carga el contenido completo de una skill nativa, o uno de sus archivos de referencia \
         bajo references/, templates/, scripts/, assets/ o examples/. No ejecuta scripts."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Nombre de la skill."},
                "file_path": {"type": "string", "description": "Archivo opcional, relativo a la skill."}
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let parsed: serde_json::Value = match serde_json::from_str(args) {
            Ok(value) => value,
            Err(error) => return format!("Argumentos inválidos: {error}"),
        };
        let name = parsed
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let file_path = parsed.get("file_path").and_then(|value| value.as_str());
        self.service
            .view(name, file_path)
            .unwrap_or_else(|error| format!("No se pudo cargar la skill: {error}"))
    }
}

#[derive(Clone)]
pub struct SkillManageTool {
    service: Arc<SkillService>,
    capabilities: Arc<RwLock<RuntimeCapabilities>>,
}

impl SkillManageTool {
    pub fn new(service: Arc<SkillService>, capabilities: Arc<RwLock<RuntimeCapabilities>>) -> Self {
        Self {
            service,
            capabilities,
        }
    }

    fn refresh_capabilities(&self) {
        let names = self
            .service
            .list()
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        if let Ok(mut capabilities) = self.capabilities.write() {
            capabilities.skills_native = true;
            capabilities.skills = names;
        }
    }
}

#[async_trait]
impl Tool for SkillManageTool {
    fn name(&self) -> &str {
        "skill_manage"
    }

    fn description(&self) -> &str {
        "Prepara, aplica o revierte skills nativas. Acciones: create/update/delete/write_file \
         preparan un cambio pendiente; status/list_pending consultan; apply aplica uno ya \
         aprobado; rollback lo revierte. No puedes aprobar tus propios cambios: el usuario \
         usa `seneschal --approve-skill <id>`."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "update", "delete", "write_file", "apply", "rollback", "status", "list_pending"],
                    "description": "Acción de gestión de skills."
                },
                "name": {"type": "string", "description": "Nombre de la skill."},
                "content": {"type": "string", "description": "Contenido completo para create/update, o del archivo para write_file."},
                "file_path": {"type": "string", "description": "Ruta relativa para write_file."},
                "change_id": {"type": "string", "description": "Identificador del cambio pendiente."}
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
        let name = parsed
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let content = parsed
            .get("content")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let file_path = parsed
            .get("file_path")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let change_id = parsed
            .get("change_id")
            .and_then(|value| value.as_str())
            .unwrap_or("");

        match action {
            "create" => match self.service.prepare_create(content) {
                Ok(prepared) => render_prepared(&prepared),
                Err(error) => format!("Skill rechazada: {error}"),
            },
            "update" => match self.service.prepare_update(name, content) {
                Ok(prepared) => render_prepared(&prepared),
                Err(error) => format!("Skill rechazada: {error}"),
            },
            "delete" => match self.service.prepare_delete(name) {
                Ok(prepared) => render_prepared(&prepared),
                Err(error) => format!("Skill rechazada: {error}"),
            },
            "write_file" => match self.service.prepare_file(name, file_path, content) {
                Ok(prepared) => render_prepared(&prepared),
                Err(error) => format!("Skill rechazada: {error}"),
            },
            "apply" => match self.service.apply(change_id) {
                Ok(record) => {
                    self.refresh_capabilities();
                    format!(
                        "Skill '{}' {} aplicada. Usa skill_list/skill_view para verla.",
                        record.skill,
                        match record.action {
                            SkillAction::Create => "creada",
                            SkillAction::Update => "actualizada",
                            SkillAction::Delete => "borrada",
                            SkillAction::WriteFile => "modificada",
                        }
                    )
                }
                Err(error) => format!("No se pudo aplicar: {error}"),
            },
            "rollback" => match self.service.rollback(change_id) {
                Ok(record) => {
                    self.refresh_capabilities();
                    format!("Cambio de skill '{}' revertido.", record.skill)
                }
                Err(error) => format!("No se pudo revertir: {error}"),
            },
            "status" => match self.service.get(change_id) {
                Ok(Some(record)) => render_record(&record),
                Ok(None) => format!("No existe el cambio de skill '{change_id}'."),
                Err(error) => error,
            },
            "list_pending" => match self.service.pending() {
                Ok(records) => render_pending(&records),
                Err(error) => error,
            },
            "approve" => "La aprobación no está disponible para el modelo. Usa \
                 `seneschal --approve-skill <id>`."
                .to_string(),
            other => format!("Acción desconocida '{other}'."),
        }
    }
}

fn render_prepared(prepared: &PreparedSkillChange) -> String {
    format!(
        "[CAMBIO DE SKILL PREPARADO — NO APLICADO]\nID: {}\nAcción: {:?}\nSkill: {}\nArchivo: {}\nCaracteres: {}\n\n\
         Aprobación requerida: `seneschal --approve-skill {}` (caduca en {} s). \
         Después usa action=apply con el change_id. No inventes la aprobación.",
        prepared.id,
        prepared.action,
        prepared.skill,
        prepared.file_path,
        prepared.chars,
        prepared.id,
        prepared.expires_in_secs
    )
}

fn render_record(record: &SkillChangeRecord) -> String {
    format!(
        "Cambio {}: skill={}, acción={:?}, aprobado={}, aplicado={}, revertido={}.",
        record.id, record.skill, record.action, record.approved, record.applied, record.rolled_back
    )
}

fn render_pending(records: &[SkillChangeRecord]) -> String {
    if records.is_empty() {
        return "No hay cambios de skill pendientes.".to_string();
    }
    let mut output = String::from("[CAMBIOS DE SKILL PENDIENTES]\n");
    for record in records.iter().take(10) {
        output.push_str(&format!(
            "- {} {:?} {} aprobado={} aplicado={}\n",
            record.id, record.action, record.skill, record.approved, record.applied
        ));
    }
    output
}

fn parse_frontmatter(content: &str) -> Result<(String, String), String> {
    validate_bounded(content)?;
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err("SKILL.md debe empezar con frontmatter `---`.".to_string());
    }
    let mut name = None;
    let mut description = None;
    let mut closed = false;
    for line in lines {
        let line = line.trim();
        if line == "---" {
            closed = true;
            break;
        }
        if let Some(value) = line.strip_prefix("name:") {
            name = Some(unquote(value.trim()));
        } else if let Some(value) = line.strip_prefix("description:") {
            description = Some(unquote(value.trim()));
        }
    }
    if !closed {
        return Err("Falta la línea de cierre `---` del frontmatter.".to_string());
    }
    let name = name.unwrap_or_default();
    validate_skill_name(&name)?;
    let description = description.unwrap_or_default();
    if description.is_empty() {
        return Err("La skill necesita una `description` no vacía.".to_string());
    }
    if description.chars().count() > 1024 {
        return Err("La descripción supera 1024 caracteres.".to_string());
    }
    let body = content.split("---").nth(2).unwrap_or("").trim();
    if body.is_empty() {
        return Err("El cuerpo de la skill está vacío.".to_string());
    }
    Ok((name, description))
}

fn validate_skill_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("El nombre debe tener entre 1 y 64 caracteres.".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(
            "El nombre solo admite minúsculas, números y guiones (formato Agent Skills)."
                .to_string(),
        );
    }
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return Err("El nombre no puede empezar/terminar con guion ni contener `--`.".to_string());
    }
    Ok(())
}

fn validate_bounded(content: &str) -> Result<(), String> {
    if content.chars().count() > MAX_SKILL_CHARS {
        return Err(format!(
            "El contenido supera el límite de {MAX_SKILL_CHARS} caracteres."
        ));
    }
    Ok(())
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches(|character| character == '"' || character == '\'')
        .to_string()
}

fn safe_child_path(base: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if path.is_absolute() {
        return Err("La ruta debe ser relativa a la skill.".to_string());
    }
    let mut components = path.components();
    let Some(Component::Normal(first)) = components.next() else {
        return Err("Ruta de archivo inválida.".to_string());
    };
    if !ALLOWED_DIRS.contains(&first.to_string_lossy().as_ref()) {
        return Err(format!(
            "Solo se permiten archivos bajo {}.",
            ALLOWED_DIRS.join(", ")
        ));
    }
    if components.any(|component| !matches!(component, Component::Normal(_))) {
        return Err("La ruta contiene componentes no permitidos.".to_string());
    }
    Ok(base.join(path))
}

fn record_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !id.starts_with("skl_")
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err("Identificador de skill inválido.".to_string());
    }
    Ok(root.join("pending").join(format!("{id}.json")))
}

fn write_record(root: &Path, record: &SkillChangeRecord) -> Result<(), String> {
    let path = record_path(root, &record.id)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{error}"))?;
    }
    let text = serde_json::to_string_pretty(record).map_err(|error| format!("{error}"))?;
    write_atomic(&path, &text)
}

fn read_record(root: &Path, id: &str) -> Result<Option<SkillChangeRecord>, String> {
    let path = record_path(root, id)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("No se pudo leer {}: {error}", path.display())),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("Registro de skill inválido: {error}"))
}

fn list_records(root: &Path) -> Result<Vec<SkillChangeRecord>, String> {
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
            && let Ok(record) = serde_json::from_str::<SkillChangeRecord>(&text)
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

fn ensure_pending(record: &SkillChangeRecord) -> Result<(), String> {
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
        .unwrap_or_else(|| "skill".to_string());
    let temp = parent.join(format!(".{file_name}.tmp.{}", now_secs()));
    std::fs::write(&temp, contents).map_err(|error| format!("{error}"))?;
    std::fs::rename(&temp, path).map_err(|error| format!("{error}"))?;
    Ok(())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push_str("\n\n[Contenido truncado]");
    truncated
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> (SkillService, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (
            SkillService::with_root(dir.path().join("skills")).unwrap(),
            dir,
        )
    }

    const SKILL: &str = "---\nname: pdf-tools\ndescription: Extract text from PDF files.\n---\n\n# PDF tools\n\nUse pdftotext.\n";

    #[test]
    fn create_requires_approval_then_lists_and_views() {
        let (service, _dir) = service();
        let prepared = service.prepare_create(SKILL).unwrap();
        assert!(service.list().is_empty());
        assert!(
            service
                .apply(&prepared.id)
                .unwrap_err()
                .contains("no está aprobado")
        );

        let service2 = service.clone();
        // Approval uses the global root, so exercise the record directly.
        let mut record = service2.get(&prepared.id).unwrap().unwrap();
        record.approved = true;
        write_record(&service2.management_root(), &record).unwrap();
        service2.apply(&prepared.id).unwrap();
        let skills = service2.list();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "pdf-tools");
        let view = service2.view("pdf-tools", None).unwrap();
        assert!(view.contains("pdftotext"));
    }

    #[test]
    fn supports_reference_files_and_rejects_traversal() {
        let (service, _dir) = service();
        let prepared = service.prepare_create(SKILL).unwrap();
        let mut record = service.get(&prepared.id).unwrap().unwrap();
        record.approved = true;
        write_record(&service.management_root(), &record).unwrap();
        service.apply(&prepared.id).unwrap();

        let file = service
            .prepare_file("pdf-tools", "references/formats.md", "# Formats\n")
            .unwrap();
        let mut record = service.get(&file.id).unwrap().unwrap();
        record.approved = true;
        write_record(&service.management_root(), &record).unwrap();
        service.apply(&file.id).unwrap();
        assert!(
            service
                .view("pdf-tools", Some("references/formats.md"))
                .unwrap()
                .contains("Formats")
        );

        assert!(
            service
                .prepare_file("pdf-tools", "../escape.md", "x")
                .is_err()
        );
        assert!(
            service
                .prepare_file("pdf-tools", "/etc/passwd", "x")
                .is_err()
        );
    }

    #[test]
    fn invalid_frontmatter_is_rejected() {
        let (service, _dir) = service();
        assert!(service.prepare_create("no frontmatter").is_err());
        assert!(
            service
                .prepare_create("---\nname: Bad Name\ndescription: x\n---\nbody")
                .is_err()
        );
        assert!(
            service
                .prepare_create("---\nname: ok\ndescription: \n---\nbody")
                .is_err()
        );
    }

    #[test]
    fn rollback_removes_a_created_skill() {
        let (service, _dir) = service();
        let prepared = service.prepare_create(SKILL).unwrap();
        let mut record = service.get(&prepared.id).unwrap().unwrap();
        record.approved = true;
        write_record(&service.management_root(), &record).unwrap();
        service.apply(&prepared.id).unwrap();
        assert_eq!(service.list().len(), 1);
        service.rollback(&prepared.id).unwrap();
        assert!(service.list().is_empty());
    }
}
