//! Voice tools for timers, reminders, alarms, scheduled job management and
//! quick notes/tasks.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use seneschal_common::db::{JobKind, NewScheduledJob, Recurrence};
use seneschal_common::tools::{Tool, ToolRegistry};

use crate::parse::{format_local, parse_due_at_ms, parse_duration_ms};
use crate::{Scheduler, format_job_line, validate_schedule_inputs};

const DEFAULT_SNOOZE_MS: i64 = 5 * 60 * 1000;

fn parse_args(args: &str) -> Result<Value, String> {
    if args.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(args).map_err(|error| format!("Argumentos inválidos: {error}"))
}

fn text_arg(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(|v| v.as_str())
            && !text.trim().is_empty()
        {
            return Some(text.trim().to_string());
        }
    }
    None
}

fn duration_arg(value: &Value) -> Result<Option<i64>, String> {
    if let Some(secs) = value
        .get("duration_secs")
        .and_then(|v| v.as_f64())
        .or_else(|| {
            value
                .get("duration_secs")
                .and_then(|v| v.as_i64())
                .map(|v| v as f64)
        })
    {
        if secs <= 0.0 {
            return Err("La duración debe ser mayor que cero.".to_string());
        }
        return Ok(Some((secs * 1000.0).round() as i64));
    }
    if let Some(minutes) = value.get("minutes").and_then(|v| v.as_f64()) {
        if minutes <= 0.0 {
            return Err("La duración debe ser mayor que cero.".to_string());
        }
        return Ok(Some((minutes * 60_000.0).round() as i64));
    }
    let raw = text_arg(value, &["duration", "delay", "after", "in", "cuando"]);
    match raw {
        Some(raw) => Ok(Some(parse_duration_ms(&raw)?)),
        None => Ok(None),
    }
}

fn recurrence_arg(value: &Value) -> Result<Recurrence, String> {
    match value.get("recurrence") {
        None | Some(Value::Null) => Ok(Recurrence::Once),
        Some(Value::String(raw)) => Recurrence::parse(raw),
        Some(other) => serde_json::from_value::<Recurrence>(other.clone())
            .map_err(|error| format!("Recurrencia inválida: {error}")),
    }
}

fn timezone_arg(value: &Value, scheduler: &Scheduler) -> String {
    text_arg(value, &["timezone", "tz"]).unwrap_or_else(|| scheduler.timezone().to_string())
}

fn idempotency_arg(value: &Value) -> Option<String> {
    text_arg(value, &["idempotency_key", "dedupe_key"])
}

async fn create_scheduled(
    scheduler: &Scheduler,
    kind: JobKind,
    value: &Value,
    default_text: &str,
    due_at: i64,
) -> String {
    let timezone = timezone_arg(value, scheduler);
    let recurrence = match recurrence_arg(value) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = validate_schedule_inputs(&timezone, &recurrence) {
        return error;
    }
    let text = text_arg(value, &["text", "title", "message", "label"])
        .unwrap_or_else(|| default_text.to_string());
    let force = value
        .get("force")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let payload = json!({
        "text": text,
        "force": force,
        "source": "voice",
    });
    let job = NewScheduledJob::new(kind, payload, due_at, timezone, recurrence)
        .with_idempotency_key(idempotency_arg(value));
    match scheduler.create_job(job).await {
        Ok((stored, created)) => {
            let when = format_local(stored.due_at, &stored.timezone);
            if created {
                format!(
                    "{} programado (id={}): \"{}\" a las {}.",
                    kind_label(kind),
                    stored.id,
                    stored.display_text(),
                    when
                )
            } else {
                format!(
                    "Trabajo ya existente con esa clave (id={}): \"{}\" a las {}.",
                    stored.id,
                    stored.display_text(),
                    when
                )
            }
        }
        Err(error) => format!("No se pudo programar: {error:#}"),
    }
}

fn kind_label(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Timer => "Temporizador",
        JobKind::Reminder => "Recordatorio",
        JobKind::Alarm => "Alarma",
        JobKind::Task => "Tarea",
    }
}

fn action_schema(kind_extra: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "text": {"type": "string", "description": "Texto que se dirá al vencer."},
            "title": {"type": "string", "description": "Alias de text."},
            "duration": {"type": "string", "description": "Duración natural, p. ej. '5 minutos', '1h 30m', 'half an hour'."},
            "duration_secs": {"type": "number", "description": "Duración exacta en segundos."},
            "minutes": {"type": "number", "description": "Duración en minutos."},
            "when": {"type": "string", "description": "Fecha/hora natural o ISO, p. ej. 'mañana a las 9', '2026-03-29T09:00:00'."},
            "due_at": {"type": "string", "description": "Fecha/hora ISO o RFC3339."},
            "delay": {"type": "string", "description": "Retraso natural, p. ej. '10 minutes'."},
            "timezone": {"type": "string", "description": "Zona horaria IANA; por defecto la configurada."},
            "recurrence": {"type": "string", "description": "once, hourly, daily, weekdays, weekly, monthly o 'every N minutes'."},
            "idempotency_key": {"type": "string", "description": "Clave para evitar duplicados."},
            "force": {"type": "boolean", "description": "Ignora las horas de silencio."}
        },
        "required": if kind_extra.is_empty() { json!([]) } else { json!([kind_extra]) },
        "additionalProperties": false
    })
}

/// Timer: fires after a relative duration.
pub struct SetTimerTool {
    scheduler: Arc<Scheduler>,
}

impl SetTimerTool {
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        Self { scheduler }
    }
}

#[async_trait]
impl Tool for SetTimerTool {
    fn name(&self) -> &str {
        "set_timer"
    }

    fn description(&self) -> &str {
        "Programa un temporizador que suena tras una duración (\"5 minutos\", \"1h 30m\", \"30 segundos\"). \
         Úsalo para «ponme un temporizador de...», «avísame en...»."
    }

    fn parameters(&self) -> Value {
        action_schema("duration")
    }

    async fn run(&self, args: &str) -> String {
        let value = match parse_args(args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        let duration_ms = match duration_arg(&value) {
            Ok(Some(ms)) => ms,
            Ok(None) => return "Falta la duración del temporizador.".to_string(),
            Err(error) => return error,
        };
        let due_at = self.scheduler.now_ms().saturating_add(duration_ms);
        create_scheduled(
            &self.scheduler,
            JobKind::Timer,
            &value,
            "Temporizador",
            due_at,
        )
        .await
    }
}

/// Reminder/alarm: fires at an absolute due time (possibly recurring).
pub struct SetReminderTool {
    scheduler: Arc<Scheduler>,
    kind: JobKind,
}

impl SetReminderTool {
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        Self {
            scheduler,
            kind: JobKind::Reminder,
        }
    }
}

pub struct SetAlarmTool {
    scheduler: Arc<Scheduler>,
}

impl SetAlarmTool {
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        Self { scheduler }
    }
}

fn resolve_due(scheduler: &Scheduler, value: &Value, timezone: &str) -> Result<i64, String> {
    let now_ms = scheduler.now_ms();
    if let Some(raw) = text_arg(value, &["due_at", "when", "at", "time"]) {
        return parse_due_at_ms(&raw, timezone, now_ms);
    }
    if let Some(raw_due) = value.get("due_at").and_then(|v| v.as_i64()) {
        return Ok(if raw_due > 1_000_000_000_000 {
            raw_due
        } else {
            raw_due * 1_000
        });
    }
    if let Some(duration_ms) = duration_arg(value)? {
        return Ok(now_ms.saturating_add(duration_ms));
    }
    Err("Falta cuándo: usa `when`, `due_at` o `delay`.".to_string())
}

async fn run_scheduled_reminder(scheduler: &Scheduler, kind: JobKind, value: &Value) -> String {
    let timezone = timezone_arg(value, scheduler);
    let due_at = match resolve_due(scheduler, value, &timezone) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let default_text = match kind {
        JobKind::Alarm => "Alarma",
        JobKind::Task => "Tarea",
        _ => "Recordatorio",
    };
    create_scheduled(scheduler, kind, value, default_text, due_at).await
}

#[async_trait]
impl Tool for SetReminderTool {
    fn name(&self) -> &str {
        "set_reminder"
    }

    fn description(&self) -> &str {
        "Crea un recordatorio durable para una fecha/hora (\"mañana a las 9\", \"2026-03-29 09:00\", \
         \"in 2 hours\") con recurrencia opcional (daily, weekdays, weekly, monthly, every N minutes). \
         Úsalo para «recuérdame...», «remind me to...»."
    }

    fn parameters(&self) -> Value {
        action_schema("text")
    }

    async fn run(&self, args: &str) -> String {
        let value = match parse_args(args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        if text_arg(&value, &["text", "title", "message"]).is_none() {
            return "Falta el texto del recordatorio.".to_string();
        }
        run_scheduled_reminder(&self.scheduler, self.kind, &value).await
    }
}

#[async_trait]
impl Tool for SetAlarmTool {
    fn name(&self) -> &str {
        "set_alarm"
    }

    fn description(&self) -> &str {
        "Crea una alarma durable (suena aunque estén activas las horas de silencio). \
         Acepta 'when'/'due_at' o 'delay' y recurrencia opcional (daily, weekdays...). \
         Úsalo para «ponme una alarma a las 7», «wake me up at 7»."
    }

    fn parameters(&self) -> Value {
        action_schema("text")
    }

    async fn run(&self, args: &str) -> String {
        let value = match parse_args(args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        run_scheduled_reminder(&self.scheduler, JobKind::Alarm, &value).await
    }
}

/// List pending (or all) scheduled jobs.
pub struct ListScheduledJobsTool {
    scheduler: Arc<Scheduler>,
}

impl ListScheduledJobsTool {
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        Self { scheduler }
    }
}

#[async_trait]
impl Tool for ListScheduledJobsTool {
    fn name(&self) -> &str {
        "list_scheduled_jobs"
    }

    fn description(&self) -> &str {
        "Lista temporizadores, recordatorios, alarmas y tareas programadas. \
         Con include_all=true incluye los ya disparados o cancelados."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "include_all": {"type": "boolean", "description": "Incluye trabajos disparados o cancelados."},
                "kind": {"type": "string", "description": "Filtra por timer, reminder, alarm o task."}
            },
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let value = match parse_args(args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        let include_all = value
            .get("include_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let kind_filter = text_arg(&value, &["kind"])
            .map(|raw| JobKind::parse(&raw))
            .transpose();
        let kind_filter = match kind_filter {
            Ok(value) => value,
            Err(error) => return error,
        };
        match self.scheduler.db().list_scheduled_jobs(include_all).await {
            Ok(jobs) => {
                let jobs: Vec<_> = jobs
                    .into_iter()
                    .filter(|job| kind_filter.is_none_or(|kind| job.kind == kind))
                    .collect();
                if jobs.is_empty() {
                    return "No hay trabajos programados.".to_string();
                }
                jobs.iter()
                    .map(format_job_line)
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            Err(error) => format!("No se pudieron listar los trabajos: {error:#}"),
        }
    }
}

/// Snooze a pending job.
pub struct SnoozeJobTool {
    scheduler: Arc<Scheduler>,
}

impl SnoozeJobTool {
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        Self { scheduler }
    }
}

#[async_trait]
impl Tool for SnoozeJobTool {
    fn name(&self) -> &str {
        "snooze_job"
    }

    fn description(&self) -> &str {
        "Pospone un temporizador, recordatorio o alarma existente. \
         Acepta `id` y opcionalmente `duration`/`minutes` (por defecto 5 minutos)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "ID del trabajo (o su idempotency_key)."},
                "duration": {"type": "string", "description": "Nuevo retraso natural, p. ej. '10 minutes'."},
                "minutes": {"type": "number", "description": "Minutos a posponer."}
            },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let value = match parse_args(args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        let Some(id) = text_arg(&value, &["id"]) else {
            return "Falta `id` para posponer.".to_string();
        };
        let delay_ms = match duration_arg(&value) {
            Ok(Some(ms)) => ms,
            Ok(None) => DEFAULT_SNOOZE_MS,
            Err(error) => return error,
        };
        let new_due = self.scheduler.now_ms().saturating_add(delay_ms);
        match self
            .scheduler
            .db()
            .snooze_scheduled_job(&id, new_due, self.scheduler.now_ms())
            .await
        {
            Ok(Some(job)) => format!(
                "Pospuesto {} hasta {}.",
                job.id,
                format_local(job.due_at, &job.timezone)
            ),
            Ok(None) => format!("No existe el trabajo '{id}'."),
            Err(error) => format!("No se pudo posponer: {error:#}"),
        }
    }
}

/// Cancel a pending job.
pub struct CancelJobTool {
    scheduler: Arc<Scheduler>,
}

impl CancelJobTool {
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        Self { scheduler }
    }
}

#[async_trait]
impl Tool for CancelJobTool {
    fn name(&self) -> &str {
        "cancel_job"
    }

    fn description(&self) -> &str {
        "Cancela un temporizador, recordatorio, alarma o tarea programada por `id` \
         o por su idempotency_key."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "ID del trabajo o idempotency_key."}
            },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let value = match parse_args(args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        let Some(id) = text_arg(&value, &["id"]) else {
            return "Falta `id` para cancelar.".to_string();
        };
        match self
            .scheduler
            .db()
            .cancel_scheduled_job(&id, self.scheduler.now_ms())
            .await
        {
            Ok(Some(job)) => format!("Cancelado {} ({}).", job.id, job.display_text()),
            Ok(None) => format!("No existe el trabajo '{id}'."),
            Err(error) => format!("No se pudo cancelar: {error:#}"),
        }
    }
}

/// Quick notes / tasks in SQLite (no scheduling required).
pub struct QuickNotesTool {
    scheduler: Arc<Scheduler>,
}

impl QuickNotesTool {
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        Self { scheduler }
    }
}

#[async_trait]
impl Tool for QuickNotesTool {
    fn name(&self) -> &str {
        "quick_notes"
    }

    fn description(&self) -> &str {
        "Notas y tareas rápidas durables. Acciones: add (text), list, complete (id), \
         delete (id) y clear (borra completadas). Úsalo para «apunta que...», \
         «añade a mi lista...», «take a note»."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["add", "list", "complete", "delete", "clear", "open"]
                },
                "text": {"type": "string", "description": "Contenido de la nota (action=add)."},
                "content": {"type": "string", "description": "Alias de text."},
                "id": {"type": "integer", "description": "ID de la nota."},
                "include_done": {"type": "boolean", "description": "Incluye notas completadas en list."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let value = match parse_args(args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        let action = text_arg(&value, &["action"]).unwrap_or_else(|| "list".to_string());
        let now = self.scheduler.now_ms();
        let db = self.scheduler.db();
        match action.as_str() {
            "add" => {
                let Some(content) = text_arg(&value, &["text", "content"]) else {
                    return "Falta `text` para añadir una nota.".to_string();
                };
                match db.add_quick_note(&content, now).await {
                    Ok(note) => format!("Nota {} guardada: {}.", note.id, note.content),
                    Err(error) => format!("No se pudo guardar la nota: {error:#}"),
                }
            }
            "list" | "open" => {
                let include_done = value
                    .get("include_done")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match db.list_quick_notes(include_done).await {
                    Ok(notes) if notes.is_empty() => "No hay notas pendientes.".to_string(),
                    Ok(notes) => notes
                        .iter()
                        .map(|note| {
                            format!(
                                "[{}] {}{}",
                                note.id,
                                note.content,
                                if note.done { " (hecha)" } else { "" }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(error) => format!("No se pudieron listar las notas: {error:#}"),
                }
            }
            "complete" => {
                let Some(id) = value.get("id").and_then(|v| v.as_i64()) else {
                    return "Falta `id` para completar la nota.".to_string();
                };
                match db.set_quick_note_done(id, true, now).await {
                    Ok(Some(note)) => format!("Nota {} completada.", note.id),
                    Ok(None) => format!("No existe la nota {id}."),
                    Err(error) => format!("No se pudo completar: {error:#}"),
                }
            }
            "delete" => {
                let Some(id) = value.get("id").and_then(|v| v.as_i64()) else {
                    return "Falta `id` para borrar la nota.".to_string();
                };
                match db.delete_quick_note(id).await {
                    Ok(true) => format!("Nota {id} eliminada."),
                    Ok(false) => format!("No existe la nota {id}."),
                    Err(error) => format!("No se pudo borrar: {error:#}"),
                }
            }
            "clear" => match db.clear_completed_quick_notes().await {
                Ok(count) => format!("{count} nota(s) completada(s) eliminada(s)."),
                Err(error) => format!("No se pudieron limpiar: {error:#}"),
            },
            other => format!("Acción desconocida '{other}'."),
        }
    }
}

/// Register every scheduler tool in a voice or concierge registry.
pub fn register_tools(registry: &mut ToolRegistry, scheduler: Arc<Scheduler>) {
    registry.register(SetTimerTool::new(Arc::clone(&scheduler)));
    registry.register(SetReminderTool::new(Arc::clone(&scheduler)));
    registry.register(SetAlarmTool::new(Arc::clone(&scheduler)));
    registry.register(ListScheduledJobsTool::new(Arc::clone(&scheduler)));
    registry.register(SnoozeJobTool::new(Arc::clone(&scheduler)));
    registry.register(CancelJobTool::new(Arc::clone(&scheduler)));
    registry.register(QuickNotesTool::new(Arc::clone(&scheduler)));
}
