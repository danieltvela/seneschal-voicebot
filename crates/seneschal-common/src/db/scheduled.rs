//! Durable scheduled jobs (timers, reminders, alarms) and quick notes.
//!
//! The scheduler owns the lifecycle; this module contains the shared data
//! model and the SQLite persistence operations used by both the scheduler loop
//! and the voice tools.

use std::str::FromStr;

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use super::database::Database;

/// Clock-independent schedule kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Timer,
    Reminder,
    Alarm,
    Task,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timer => "timer",
            Self::Reminder => "reminder",
            Self::Alarm => "alarm",
            Self::Task => "task",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "timer" | "temporizador" => Ok(Self::Timer),
            "reminder" | "recordatorio" => Ok(Self::Reminder),
            "alarm" | "alarma" => Ok(Self::Alarm),
            "task" | "tarea" => Ok(Self::Task),
            other => Err(format!(
                "Tipo de trabajo desconocido '{other}'; usa timer, reminder, alarm o task."
            )),
        }
    }

    /// Timers and alarms are urgent and still fire during quiet hours; other
    /// kinds are deferred to the end of the quiet window.
    pub fn bypasses_quiet_hours(self) -> bool {
        matches!(self, Self::Timer | Self::Alarm)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Firing,
    Fired,
    Cancelled,
    Failed,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Firing => "firing",
            Self::Fired => "fired",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "firing" => Ok(Self::Firing),
            "fired" => Ok(Self::Fired),
            "cancelled" | "canceled" => Ok(Self::Cancelled),
            "failed" => Ok(Self::Failed),
            other => Err(format!("Estado de trabajo desconocido '{other}'.")),
        }
    }
}

/// Recurrence rule. The wall-clock local time of the original `due_at` is
/// preserved for calendar rules across DST transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Recurrence {
    Once,
    EveryMinutes { minutes: u32 },
    Hourly,
    Daily,
    Weekdays,
    Weekly,
    Monthly,
}

impl Default for Recurrence {
    fn default() -> Self {
        Self::Once
    }
}

impl Recurrence {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let text = raw.trim().to_ascii_lowercase();
        if text.is_empty() || text == "once" || text == "una vez" || text == "none" {
            return Ok(Self::Once);
        }
        if text.starts_with('{') {
            return serde_json::from_str::<Self>(&text)
                .map_err(|error| format!("Recurrencia JSON inválida: {error}"));
        }
        match text.as_str() {
            "hourly" | "cada hora" | "cada_hora" => Ok(Self::Hourly),
            "daily" | "every day" | "everyday" | "cada dia" | "cada día" | "diario" | "diaria" => {
                Ok(Self::Daily)
            }
            "weekdays" | "every weekday" | "dias laborables" | "días laborables"
            | "entre semana" | "laborables" => Ok(Self::Weekdays),
            "weekly" | "every week" | "cada semana" | "semanal" => Ok(Self::Weekly),
            "monthly" | "every month" | "cada mes" | "mensual" => Ok(Self::Monthly),
            other => {
                // Natural interval forms: "every 15 minutes", "cada 10 minutos",
                // "every 2 hours", "cada 2 horas".
                let tokens: Vec<&str> = other.split_whitespace().collect();
                if let Some(number_pos) =
                    tokens.iter().position(|token| token.parse::<u32>().is_ok())
                {
                    let count: u32 = tokens[number_pos].parse().unwrap_or(0);
                    let rest = tokens[number_pos..].join(" ");
                    if count > 0 && rest.contains("min") {
                        return Ok(Self::EveryMinutes { minutes: count });
                    }
                    if count > 0 && (rest.contains("hour") || rest.contains("hora")) {
                        return Ok(Self::EveryMinutes {
                            minutes: count.saturating_mul(60),
                        });
                    }
                }
                Err(format!(
                    "Recurrencia desconocida '{raw}'; usa once, hourly, daily, weekdays, weekly, monthly o 'every N minutes'."
                ))
            }
        }
    }

    /// Compute the next occurrence strictly after `now_ms` from the scheduled
    /// `due_at_ms`. For interval rules, missed slots during daemon downtime are
    /// skipped without bursting; for calendar rules the local wall-clock time
    /// in `timezone` is preserved across DST transitions.
    pub fn next_due_after(
        &self,
        due_at_ms: i64,
        now_ms: i64,
        timezone: &str,
    ) -> Result<Option<i64>, String> {
        match self {
            Self::Once => Ok(None),
            Self::EveryMinutes { minutes } => {
                let step = i64::from(*minutes) * 60_000;
                if step <= 0 {
                    return Err("La recurrencia debe ser mayor que cero.".to_string());
                }
                let mut next = due_at_ms.saturating_add(step);
                if next <= now_ms {
                    let overdue = now_ms - next;
                    let jumps = overdue / step + 1;
                    next = next.saturating_add(jumps.saturating_mul(step));
                }
                Ok(Some(next))
            }
            Self::Hourly => {
                let step = 3_600_000i64;
                let mut next = due_at_ms.saturating_add(step);
                if next <= now_ms {
                    let overdue = now_ms - next;
                    let jumps = overdue / step + 1;
                    next = next.saturating_add(jumps.saturating_mul(step));
                }
                Ok(Some(next))
            }
            Self::Daily | Self::Weekdays | Self::Weekly | Self::Monthly => {
                let tz = parse_timezone(timezone)?;
                let due_local = Utc
                    .timestamp_millis_opt(due_at_ms)
                    .single()
                    .ok_or_else(|| "Marca de tiempo inválida.".to_string())?
                    .with_timezone(&tz);
                let time = due_local.time();
                let mut date = due_local.date_naive();

                for _ in 0..200_000 {
                    date = match self {
                        Self::Daily => match date.succ_opt() {
                            Some(next) => next,
                            None => return Err("Fecha fuera de rango.".to_string()),
                        },
                        Self::Weekdays => loop {
                            match date.succ_opt() {
                                Some(next) => {
                                    date = next;
                                    if date.weekday().num_days_from_monday() < 5 {
                                        break date;
                                    }
                                }
                                None => return Err("Fecha fuera de rango.".to_string()),
                            }
                        },
                        Self::Weekly => match date.checked_add_days(chrono::Days::new(7)) {
                            Some(next) => next,
                            None => return Err("Fecha fuera de rango.".to_string()),
                        },
                        Self::Monthly => add_months_clamped(date, 1)?,
                        _ => unreachable!(),
                    };
                    let naive = NaiveDateTime::new(date, time);
                    let candidate = local_to_utc_ms(tz, naive)?;
                    if candidate > now_ms {
                        return Ok(Some(candidate));
                    }
                }
                Err("No se pudo calcular la siguiente ocurrencia.".to_string())
            }
        }
    }
}

/// Parse an IANA timezone identifier (the `chrono-tz` database).
pub fn parse_timezone(raw: &str) -> Result<Tz, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Tz::UTC);
    }
    Tz::from_str(trimmed).map_err(|_| {
        format!(
            "Zona horaria inválida '{raw}'; usa un identificador IANA como UTC o Europe/Madrid."
        )
    })
}

/// Convert a local wall-clock datetime to UTC epoch milliseconds, handling
/// DST gaps (advance to the next valid minute) and overlaps (earliest).
pub fn local_to_utc_ms(tz: Tz, naive: NaiveDateTime) -> Result<i64, String> {
    match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => Ok(dt.timestamp_millis()),
        chrono::LocalResult::Ambiguous(earliest, _latest) => Ok(earliest.timestamp_millis()),
        chrono::LocalResult::None => {
            // Spring-forward gap: advance minute by minute until the local
            // wall-clock time exists again.
            let mut probe = naive;
            for _ in 0..240 {
                probe += Duration::minutes(1);
                match tz.from_local_datetime(&probe) {
                    chrono::LocalResult::Single(dt) => return Ok(dt.timestamp_millis()),
                    chrono::LocalResult::Ambiguous(earliest, _) => {
                        return Ok(earliest.timestamp_millis());
                    }
                    chrono::LocalResult::None => {}
                }
            }
            Err("Hora local inexistente por cambio de horario.".to_string())
        }
    }
}

fn add_months_clamped(date: NaiveDate, months: u32) -> Result<NaiveDate, String> {
    let total = date.year() * 12 + date.month0() as i32 + months as i32;
    let year = total.div_euclid(12);
    let month0 = total.rem_euclid(12);
    let month = month0 as u32 + 1;
    let first_next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .ok_or_else(|| "Fecha fuera de rango.".to_string())?;
    let last_day = (first_next - Duration::days(1)).day();
    let day = date.day().min(last_day);
    NaiveDate::from_ymd_opt(year, month, day).ok_or_else(|| "Fecha fuera de rango.".to_string())
}

/// A durable scheduled job row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledJob {
    pub id: String,
    pub kind: JobKind,
    pub payload: serde_json::Value,
    /// UTC epoch milliseconds.
    pub due_at: i64,
    pub timezone: String,
    pub recurrence: Recurrence,
    pub status: JobStatus,
    pub idempotency_key: Option<String>,
    pub last_fired_at: Option<i64>,
    pub delivery_count: u32,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ScheduledJob {
    /// Best human-facing label stored in the JSON payload.
    pub fn display_text(&self) -> String {
        for key in ["text", "title", "message", "label"] {
            if let Some(value) = self.payload.get(key).and_then(|v| v.as_str())
                && !value.trim().is_empty()
            {
                return value.trim().to_string();
            }
        }
        match self.kind {
            JobKind::Timer => "Temporizador".to_string(),
            JobKind::Reminder => "Recordatorio".to_string(),
            JobKind::Alarm => "Alarma".to_string(),
            JobKind::Task => "Tarea".to_string(),
        }
    }

    pub fn due_datetime(&self) -> Option<DateTime<Utc>> {
        Utc.timestamp_millis_opt(self.due_at).single()
    }
}

/// Input for creating a new scheduled job.
#[derive(Debug, Clone)]
pub struct NewScheduledJob {
    pub kind: JobKind,
    pub payload: serde_json::Value,
    pub due_at: i64,
    pub timezone: String,
    pub recurrence: Recurrence,
    pub idempotency_key: Option<String>,
}

impl NewScheduledJob {
    pub fn new(
        kind: JobKind,
        payload: serde_json::Value,
        due_at: i64,
        timezone: impl Into<String>,
        recurrence: Recurrence,
    ) -> Self {
        Self {
            kind,
            payload,
            due_at,
            timezone: timezone.into(),
            recurrence,
            idempotency_key: None,
        }
    }

    pub fn with_idempotency_key(mut self, key: Option<String>) -> Self {
        self.idempotency_key = key.filter(|value| !value.trim().is_empty());
        self
    }
}

/// One quick note/task row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickNote {
    pub id: i64,
    pub content: String,
    pub done: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

fn parse_job_row(row: &sqlx::sqlite::SqliteRow) -> Result<ScheduledJob> {
    let kind_raw: String = row.try_get("kind")?;
    let status_raw: String = row.try_get("status")?;
    let payload_raw: String = row.try_get("payload")?;
    let recurrence_raw: String = row.try_get("recurrence")?;
    Ok(ScheduledJob {
        id: row.try_get("id")?,
        kind: JobKind::parse(&kind_raw).map_err(anyhow::Error::msg)?,
        payload: serde_json::from_str(&payload_raw)
            .context("Invalid scheduled job payload JSON")?,
        due_at: row.try_get("due_at")?,
        timezone: row.try_get("timezone")?,
        recurrence: serde_json::from_str(&recurrence_raw)
            .context("Invalid scheduled job recurrence JSON")?,
        status: JobStatus::parse(&status_raw).map_err(anyhow::Error::msg)?,
        idempotency_key: row.try_get("idempotency_key")?,
        last_fired_at: row.try_get("last_fired_at")?,
        delivery_count: row.try_get::<i64, _>("delivery_count")?.max(0) as u32,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

impl Database {
    /// Insert a new scheduled job. When `idempotency_key` matches an existing
    /// row the existing job is returned with `false` (deduplicated).
    pub async fn insert_scheduled_job(
        &self,
        job: &NewScheduledJob,
        now_ms: i64,
    ) -> Result<(ScheduledJob, bool)> {
        let id = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(&job.payload)?;
        let recurrence = serde_json::to_string(&job.recurrence)?;
        let inserted = sqlx::query(
            "INSERT INTO scheduled_jobs
                (id, kind, payload, due_at, timezone, recurrence, status,
                 idempotency_key, last_fired_at, delivery_count, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, 'pending', ?, NULL, 0, ?, ?)
             ON CONFLICT(idempotency_key) DO NOTHING",
        )
        .bind(&id)
        .bind(job.kind.as_str())
        .bind(&payload)
        .bind(job.due_at)
        .bind(&job.timezone)
        .bind(&recurrence)
        .bind(&job.idempotency_key)
        .bind(now_ms)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;

        if inserted.rows_affected() == 1 {
            let stored = self
                .get_scheduled_job(&id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Inserted scheduled job disappeared"))?;
            return Ok((stored, true));
        }

        if let Some(key) = &job.idempotency_key
            && let Some(existing) = self.find_scheduled_job_by_key(key).await?
        {
            return Ok((existing, false));
        }
        Err(anyhow::anyhow!(
            "Failed to insert scheduled job (idempotency conflict without existing row)"
        ))
    }

    pub async fn get_scheduled_job(&self, id: &str) -> Result<Option<ScheduledJob>> {
        let row = sqlx::query("SELECT * FROM scheduled_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(parse_job_row).transpose()
    }

    pub async fn find_scheduled_job_by_key(&self, key: &str) -> Result<Option<ScheduledJob>> {
        let row = sqlx::query("SELECT * FROM scheduled_jobs WHERE idempotency_key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(parse_job_row).transpose()
    }

    /// List scheduled jobs ordered by due time. `include_all=false` returns
    /// only pending/firing jobs; `include_all=true` includes fired/cancelled.
    pub async fn list_scheduled_jobs(&self, include_all: bool) -> Result<Vec<ScheduledJob>> {
        let rows = if include_all {
            sqlx::query("SELECT * FROM scheduled_jobs ORDER BY due_at ASC, created_at ASC, id ASC")
                .fetch_all(&self.pool)
                .await?
        } else {
            sqlx::query(
                "SELECT * FROM scheduled_jobs
                 WHERE status IN ('pending', 'firing')
                 ORDER BY due_at ASC, created_at ASC, id ASC",
            )
            .fetch_all(&self.pool)
            .await?
        };
        rows.iter().map(parse_job_row).collect()
    }

    /// Atomically claim due pending jobs. The `pending → firing` transition is
    /// conditional, so concurrent schedulers can never claim the same job.
    pub async fn claim_due_jobs(&self, now_ms: i64, limit: usize) -> Result<Vec<ScheduledJob>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM scheduled_jobs
             WHERE status = 'pending' AND due_at <= ?
             ORDER BY due_at ASC, id ASC
             LIMIT ?",
        )
        .bind(now_ms)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;

        let mut claimed = Vec::new();
        for id in ids {
            let result = sqlx::query(
                "UPDATE scheduled_jobs
                 SET status = 'firing', updated_at = ?
                 WHERE id = ? AND status = 'pending' AND due_at <= ?",
            )
            .bind(now_ms)
            .bind(&id)
            .bind(now_ms)
            .execute(&self.pool)
            .await?;
            if result.rows_affected() == 1
                && let Some(job) = self.get_scheduled_job(&id).await?
            {
                claimed.push(job);
            }
        }
        Ok(claimed)
    }

    /// Restart recovery: return any in-flight (`firing`) rows to `pending` so
    /// they are delivered once by the new scheduler process.
    pub async fn recover_stale_scheduled_jobs(&self, now_ms: i64) -> Result<u64> {
        let result = sqlx::query(
            "UPDATE scheduled_jobs SET status = 'pending', updated_at = ?
             WHERE status = 'firing'",
        )
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Complete a claimed job. Recurring jobs become pending again at
    /// `next_due_ms`; one-shot jobs become `fired`.
    pub async fn finish_scheduled_job(
        &self,
        id: &str,
        fired_at_ms: i64,
        next_due_ms: Option<i64>,
        next_recurrence: Option<&Recurrence>,
    ) -> Result<()> {
        if let Some(next_due) = next_due_ms {
            let recurrence = serde_json::to_string(next_recurrence.unwrap_or(&Recurrence::Once))?;
            sqlx::query(
                "UPDATE scheduled_jobs
                 SET status = 'pending', due_at = ?, recurrence = ?,
                     last_fired_at = ?, delivery_count = delivery_count + 1,
                     updated_at = ?
                 WHERE id = ? AND status = 'firing'",
            )
            .bind(next_due)
            .bind(recurrence)
            .bind(fired_at_ms)
            .bind(fired_at_ms)
            .bind(id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query(
                "UPDATE scheduled_jobs
                 SET status = 'fired', last_fired_at = ?,
                     delivery_count = delivery_count + 1, updated_at = ?
                 WHERE id = ? AND status = 'firing'",
            )
            .bind(fired_at_ms)
            .bind(fired_at_ms)
            .bind(id)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// Return a claimed job to the pending queue after a failed delivery.
    pub async fn release_scheduled_job_claim(&self, id: &str, now_ms: i64) -> Result<()> {
        sqlx::query(
            "UPDATE scheduled_jobs SET status = 'pending', updated_at = ?
             WHERE id = ? AND status = 'firing'",
        )
        .bind(now_ms)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Move a pending (or claimed) job to a new due time.
    pub async fn snooze_scheduled_job(
        &self,
        id_or_key: &str,
        new_due_ms: i64,
        now_ms: i64,
    ) -> Result<Option<ScheduledJob>> {
        let Some(job) = self.resolve_job(id_or_key).await? else {
            return Ok(None);
        };
        sqlx::query(
            "UPDATE scheduled_jobs
             SET status = 'pending', due_at = ?, updated_at = ?
             WHERE id = ? AND status IN ('pending', 'firing')",
        )
        .bind(new_due_ms)
        .bind(now_ms)
        .bind(&job.id)
        .execute(&self.pool)
        .await?;
        self.get_scheduled_job(&job.id).await
    }

    /// Cancel a job by id or idempotency key.
    pub async fn cancel_scheduled_job(
        &self,
        id_or_key: &str,
        now_ms: i64,
    ) -> Result<Option<ScheduledJob>> {
        let Some(job) = self.resolve_job(id_or_key).await? else {
            return Ok(None);
        };
        sqlx::query(
            "UPDATE scheduled_jobs
             SET status = 'cancelled', updated_at = ?
             WHERE id = ? AND status IN ('pending', 'firing')",
        )
        .bind(now_ms)
        .bind(&job.id)
        .execute(&self.pool)
        .await?;
        self.get_scheduled_job(&job.id).await
    }

    async fn resolve_job(&self, id_or_key: &str) -> Result<Option<ScheduledJob>> {
        if let Some(job) = self.get_scheduled_job(id_or_key).await? {
            return Ok(Some(job));
        }
        self.find_scheduled_job_by_key(id_or_key).await
    }

    // ── Quick notes / tasks ────────────────────────────────────────────────

    pub async fn add_quick_note(&self, content: &str, now_ms: i64) -> Result<QuickNote> {
        let result = sqlx::query(
            "INSERT INTO quick_notes (content, done, created_at, updated_at)
             VALUES (?, 0, ?, ?)",
        )
        .bind(content)
        .bind(now_ms)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        let id = result.last_insert_rowid();
        self.get_quick_note(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Inserted quick note disappeared"))
    }

    pub async fn get_quick_note(&self, id: i64) -> Result<Option<QuickNote>> {
        let row = sqlx::query("SELECT * FROM quick_notes WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(QuickNote {
            id: row.try_get("id")?,
            content: row.try_get("content")?,
            done: row.try_get::<i64, _>("done")? != 0,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        }))
    }

    pub async fn list_quick_notes(&self, include_done: bool) -> Result<Vec<QuickNote>> {
        let rows = if include_done {
            sqlx::query("SELECT * FROM quick_notes ORDER BY done ASC, created_at ASC, id ASC")
                .fetch_all(&self.pool)
                .await?
        } else {
            sqlx::query("SELECT * FROM quick_notes WHERE done = 0 ORDER BY created_at ASC, id ASC")
                .fetch_all(&self.pool)
                .await?
        };
        let mut notes = Vec::with_capacity(rows.len());
        for row in rows {
            notes.push(QuickNote {
                id: row.try_get("id")?,
                content: row.try_get("content")?,
                done: row.try_get::<i64, _>("done")? != 0,
                created_at: row.try_get("created_at")?,
                updated_at: row.try_get("updated_at")?,
            });
        }
        Ok(notes)
    }

    pub async fn set_quick_note_done(
        &self,
        id: i64,
        done: bool,
        now_ms: i64,
    ) -> Result<Option<QuickNote>> {
        sqlx::query("UPDATE quick_notes SET done = ?, updated_at = ? WHERE id = ?")
            .bind(if done { 1 } else { 0 })
            .bind(now_ms)
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.get_quick_note(id).await
    }

    pub async fn delete_quick_note(&self, id: i64) -> Result<bool> {
        let result = sqlx::query("DELETE FROM quick_notes WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn clear_completed_quick_notes(&self) -> Result<u64> {
        let result = sqlx::query("DELETE FROM quick_notes WHERE done = 1")
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};

    #[test]
    fn recurrence_parses_spanish_and_english() {
        assert_eq!(Recurrence::parse("once").unwrap(), Recurrence::Once);
        assert_eq!(Recurrence::parse("cada día").unwrap(), Recurrence::Daily);
        assert_eq!(Recurrence::parse("weekdays").unwrap(), Recurrence::Weekdays);
        assert_eq!(
            Recurrence::parse("every 15 minutes").unwrap(),
            Recurrence::EveryMinutes { minutes: 15 }
        );
        assert_eq!(
            Recurrence::parse("cada 2 horas").unwrap(),
            Recurrence::EveryMinutes { minutes: 120 }
        );
    }

    #[test]
    fn daily_preserves_local_time_across_spring_forward() {
        // Europe/Madrid: 2026-03-29 02:00 CET -> 03:00 CEST.
        // 09:00 local is 08:00 UTC before and 07:00 UTC after.
        let due = TimeZone::with_ymd_and_hms(&Tz::Europe__Madrid, 2026, 3, 28, 9, 0, 0)
            .unwrap()
            .timestamp_millis();
        let now = TimeZone::with_ymd_and_hms(&Tz::Europe__Madrid, 2026, 3, 28, 9, 0, 1)
            .unwrap()
            .timestamp_millis();
        let next = Recurrence::Daily
            .next_due_after(due, now, "Europe/Madrid")
            .unwrap()
            .unwrap();
        let expected = TimeZone::with_ymd_and_hms(&Tz::Europe__Madrid, 2026, 3, 29, 9, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(next, expected);
        assert_eq!(
            Utc.timestamp_millis_opt(next).unwrap().hour(),
            7,
            "09:00 CEST is 07:00 UTC"
        );
    }

    #[test]
    fn daily_preserves_local_time_across_fall_back() {
        // Europe/Madrid: 2026-10-25 03:00 CEST -> 02:00 CET.
        // 09:00 local is 07:00 UTC before and 08:00 UTC after.
        let due = TimeZone::with_ymd_and_hms(&Tz::Europe__Madrid, 2026, 10, 24, 9, 0, 0)
            .unwrap()
            .timestamp_millis();
        let now = TimeZone::with_ymd_and_hms(&Tz::Europe__Madrid, 2026, 10, 24, 9, 0, 1)
            .unwrap()
            .timestamp_millis();
        let next = Recurrence::Daily
            .next_due_after(due, now, "Europe/Madrid")
            .unwrap()
            .unwrap();
        let expected = TimeZone::with_ymd_and_hms(&Tz::Europe__Madrid, 2026, 10, 25, 9, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(next, expected);
        assert_eq!(
            Utc.timestamp_millis_opt(next).unwrap().hour(),
            8,
            "09:00 CET is 08:00 UTC"
        );
    }

    #[test]
    fn weekdays_skips_weekends() {
        let friday = Utc.with_ymd_and_hms(2026, 1, 2, 9, 0, 0).unwrap();
        let now = friday + Duration::seconds(1);
        let next = Recurrence::Weekdays
            .next_due_after(friday.timestamp_millis(), now.timestamp_millis(), "UTC")
            .unwrap()
            .unwrap();
        let next_utc = Utc.timestamp_millis_opt(next).unwrap();
        assert_eq!(next_utc.weekday(), chrono::Weekday::Mon);
    }
}
