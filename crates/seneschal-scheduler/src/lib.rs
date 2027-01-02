//! Durable SQLite-backed scheduler for timers, reminders, alarms and tasks
//! (issue #58).
//!
//! The loop is deliberately small and deterministic: the clock and delivery
//! sink are injectable, each tick atomically claims due jobs, deliveries are
//! recorded in SQLite with `last_fired_at`/`delivery_count`, recurring jobs
//! advance to their next occurrence, and a process restart recovers any
//! in-flight claim so a due reminder fires once.

pub mod parse;
pub mod tools;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use seneschal_common::config::Config;
use seneschal_common::db::{
    Database, JobKind, NewScheduledJob, Recurrence, ScheduledJob, parse_timezone,
};
use seneschal_common::events::ProactiveEvent;

pub use tools::{
    CancelJobTool, ListScheduledJobsTool, QuickNotesTool, SetAlarmTool, SetReminderTool,
    SetTimerTool, SnoozeJobTool, register_tools,
};

/// Injectable clock. Production uses [`SystemClock`]; tests use [`ManualClock`]
/// to exercise virtual time deterministically.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;

    fn now_ms(&self) -> i64 {
        self.now().timestamp_millis()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Deterministic test clock backed by an atomic epoch-millisecond value.
pub struct ManualClock {
    now_ms: std::sync::atomic::AtomicI64,
}

impl ManualClock {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            now_ms: std::sync::atomic::AtomicI64::new(now.timestamp_millis()),
        }
    }

    pub fn from_ms(now_ms: i64) -> Self {
        Self {
            now_ms: std::sync::atomic::AtomicI64::new(now_ms),
        }
    }

    pub fn set(&self, now: DateTime<Utc>) {
        self.now_ms.store(now.timestamp_millis(), Ordering::SeqCst);
    }

    pub fn set_ms(&self, now_ms: i64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta: chrono::Duration) {
        self.advance_ms(delta.num_milliseconds());
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        Utc.timestamp_millis_opt(self.now_ms.load(Ordering::SeqCst))
            .single()
            .unwrap_or_else(Utc::now)
    }
}

/// Delivery emitted by the scheduler when a job fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledDelivery {
    pub job_id: String,
    pub kind: JobKind,
    pub text: String,
    /// UTC epoch milliseconds of the scheduled due time.
    pub due_at: i64,
    pub timezone: String,
    pub recurrence: Recurrence,
    /// 1-based delivery count for this occurrence.
    pub delivery_count: u32,
}

/// Delivery sink. The production sink forwards a [`ProactiveEvent`] to the
/// voice pipeline, which speaks through TTS and publishes a Control/TUI
/// `SystemNotification`; tests use a recording notifier.
#[async_trait]
pub trait Notifier: Send + Sync {
    async fn deliver(&self, delivery: &ScheduledDelivery) -> Result<(), String>;
}

/// Production notifier backed by the daemon's proactive event channel.
pub struct ChannelNotifier {
    tx: mpsc::Sender<ProactiveEvent>,
}

impl ChannelNotifier {
    pub fn new(tx: mpsc::Sender<ProactiveEvent>) -> Self {
        Self { tx }
    }
}

#[async_trait]
impl Notifier for ChannelNotifier {
    async fn deliver(&self, delivery: &ScheduledDelivery) -> Result<(), String> {
        self.tx
            .send(ProactiveEvent::ScheduledJob {
                job_id: delivery.job_id.clone(),
                kind: delivery.kind.as_str().to_string(),
                text: delivery.text.clone(),
            })
            .await
            .map_err(|error| format!("proactive channel closed: {error}"))
    }
}

/// Quiet hours / DND window in the scheduler timezone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    pub start_minute: u16,
    pub end_minute: u16,
}

impl QuietHours {
    /// Parse `HH:MM-HH:MM`. Returns `Ok(None)` for an empty string.
    pub fn parse(raw: &str) -> Result<Option<Self>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let (start, end) = trimmed
            .split_once('-')
            .ok_or_else(|| format!("Ventana de silencio inválida '{raw}'; usa HH:MM-HH:MM."))?;
        let start_minute = parse_hhmm(start)?;
        let end_minute = parse_hhmm(end)?;
        if start_minute == end_minute {
            return Ok(None);
        }
        Ok(Some(Self {
            start_minute,
            end_minute,
        }))
    }

    pub fn contains(&self, now_ms: i64, tz: Tz) -> bool {
        let Some(local) = Utc.timestamp_millis_opt(now_ms).single() else {
            return false;
        };
        let local = local.with_timezone(&tz);
        let minute = (local.hour() * 60 + local.minute()) as u16;
        if self.start_minute < self.end_minute {
            minute >= self.start_minute && minute < self.end_minute
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }

    /// UTC milliseconds of the end of the current quiet window.
    pub fn end_after_ms(&self, now_ms: i64, tz: Tz) -> Result<i64, String> {
        let local = Utc
            .timestamp_millis_opt(now_ms)
            .single()
            .ok_or_else(|| "Marca de tiempo inválida.".to_string())?
            .with_timezone(&tz);
        let minute = (local.hour() * 60 + local.minute()) as u16;
        let mut date = local.date_naive();
        if self.start_minute >= self.end_minute && minute >= self.end_minute {
            date = date
                .succ_opt()
                .ok_or_else(|| "Fecha fuera de rango.".to_string())?;
        }
        let naive = date
            .and_hms_opt(
                (self.end_minute / 60) as u32,
                (self.end_minute % 60) as u32,
                0,
            )
            .ok_or_else(|| "Hora de fin inválida.".to_string())?;
        seneschal_common::db::local_to_utc_ms(tz, naive)
    }
}

fn parse_hhmm(raw: &str) -> Result<u16, String> {
    let (hour, minute) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| format!("Hora inválida '{raw}'; usa HH:MM."))?;
    let hour: u32 = hour
        .parse()
        .map_err(|_| format!("Hora inválida '{raw}'; usa HH:MM."))?;
    let minute: u32 = minute
        .parse()
        .map_err(|_| format!("Minuto inválido '{raw}'; usa HH:MM."))?;
    if hour > 23 || minute > 59 {
        return Err(format!("Hora fuera de rango '{raw}'."));
    }
    Ok((hour * 60 + minute) as u16)
}

#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub timezone: String,
    pub quiet_hours: Option<QuietHours>,
    pub batch_limit: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            timezone: "UTC".to_string(),
            quiet_hours: None,
            batch_limit: 64,
        }
    }
}

impl SchedulerConfig {
    pub fn from_config(config: &Config) -> Self {
        let timezone = if parse_timezone(&config.scheduler_timezone).is_ok() {
            config.scheduler_timezone.trim().to_string()
        } else {
            warn!(
                target: "scheduler",
                timezone = %config.scheduler_timezone,
                "Invalid scheduler timezone; falling back to UTC"
            );
            "UTC".to_string()
        };
        let quiet_hours = match QuietHours::parse(&config.scheduler_quiet_hours) {
            Ok(value) => value,
            Err(error) => {
                warn!(target: "scheduler", "{error}; quiet hours disabled");
                None
            }
        };
        Self {
            timezone,
            quiet_hours,
            batch_limit: 64,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct TickReport {
    pub recovered: u64,
    pub delivered: Vec<ScheduledDelivery>,
    pub deferred: usize,
    pub errors: Vec<String>,
}

/// Scheduler engine. Cheap to clone through `Arc`; tools and the loop share
/// one instance so they use the same clock and configuration.
pub struct Scheduler {
    db: Database,
    clock: Arc<dyn Clock>,
    notifier: Arc<dyn Notifier>,
    config: SchedulerConfig,
    recovered: AtomicBool,
}

impl Scheduler {
    pub fn new(
        db: Database,
        clock: Arc<dyn Clock>,
        notifier: Arc<dyn Notifier>,
        config: SchedulerConfig,
    ) -> Self {
        Self {
            db,
            clock,
            notifier,
            config,
            recovered: AtomicBool::new(false),
        }
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    pub fn config(&self) -> &SchedulerConfig {
        &self.config
    }

    pub fn timezone(&self) -> &str {
        &self.config.timezone
    }

    /// Explicitly run restart recovery. `tick` also performs this once on its
    /// first call so a restarted process recovers without extra wiring.
    pub async fn recover_stale(&self) -> Result<u64> {
        let now = self.now_ms();
        let recovered = self.db.recover_stale_scheduled_jobs(now).await?;
        if recovered > 0 {
            info!(
                target: "scheduler",
                recovered,
                "Recovered in-flight scheduled jobs after restart"
            );
        }
        Ok(recovered)
    }

    /// Create a job through the shared validation path (timezone + recurrence).
    pub async fn create_job(&self, job: NewScheduledJob) -> Result<(ScheduledJob, bool)> {
        let mut job = job;
        if job.timezone.trim().is_empty() {
            job.timezone = self.config.timezone.clone();
        }
        parse_timezone(&job.timezone).map_err(anyhow::Error::msg)?;
        if job.due_at <= 0 {
            anyhow::bail!("La fecha de vencimiento debe ser válida.");
        }
        if let Recurrence::EveryMinutes { minutes } = job.recurrence
            && minutes == 0
        {
            anyhow::bail!("La recurrencia debe ser mayor que cero.");
        }
        self.db.insert_scheduled_job(&job, self.now_ms()).await
    }

    /// Whether a job should be deferred right now by quiet hours.
    pub fn quiet_deferral(&self, job: &ScheduledJob, now_ms: i64) -> Option<i64> {
        if job.kind.bypasses_quiet_hours()
            || job
                .payload
                .get("force")
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
        {
            return None;
        }
        let quiet = self.config.quiet_hours?;
        let tz = parse_timezone(&self.config.timezone).ok()?;
        if !quiet.contains(now_ms, tz) {
            return None;
        }
        quiet.end_after_ms(now_ms, tz).ok()
    }

    /// Process all due jobs once. Deterministic under a [`ManualClock`].
    pub async fn tick(&self) -> Result<TickReport> {
        let mut report = TickReport::default();
        if !self.recovered.swap(true, Ordering::SeqCst) {
            report.recovered = self.recover_stale().await?;
        }
        let now_ms = self.now_ms();
        loop {
            let claimed = self
                .db
                .claim_due_jobs(now_ms, self.config.batch_limit)
                .await?;
            if claimed.is_empty() {
                break;
            }
            let mut had_failure = false;
            for job in claimed {
                if let Some(defer_until) = self.quiet_deferral(&job, now_ms) {
                    self.db
                        .snooze_scheduled_job(&job.id, defer_until, now_ms)
                        .await?;
                    report.deferred += 1;
                    continue;
                }
                let delivery = ScheduledDelivery {
                    job_id: job.id.clone(),
                    kind: job.kind,
                    text: job.display_text(),
                    due_at: job.due_at,
                    timezone: job.timezone.clone(),
                    recurrence: job.recurrence.clone(),
                    delivery_count: job.delivery_count + 1,
                };
                match self.notifier.deliver(&delivery).await {
                    Ok(()) => {
                        let tz_name = if job.timezone.trim().is_empty() {
                            self.config.timezone.clone()
                        } else {
                            job.timezone.clone()
                        };
                        let next_due =
                            match job.recurrence.next_due_after(job.due_at, now_ms, &tz_name) {
                                Ok(value) => value,
                                Err(error) => {
                                    warn!(
                                        target: "scheduler",
                                        job_id = %job.id,
                                        "Could not compute next recurrence: {error}"
                                    );
                                    None
                                }
                            };
                        let next_recurrence = next_due.as_ref().map(|_| job.recurrence.clone());
                        self.db
                            .finish_scheduled_job(
                                &job.id,
                                now_ms,
                                next_due,
                                next_recurrence.as_ref(),
                            )
                            .await?;
                        report.delivered.push(delivery);
                    }
                    Err(error) => {
                        self.db.release_scheduled_job_claim(&job.id, now_ms).await?;
                        report.errors.push(format!("{}: {error}", job.id));
                        had_failure = true;
                    }
                }
            }
            // Do not spin on a failing sink inside one tick; the job remains
            // pending and is retried on the next poll.
            if had_failure {
                break;
            }
        }
        Ok(report)
    }

    /// Long-running production loop. The first tick runs immediately (so a
    /// reminder that became due while the daemon was down fires right away)
    /// and then every `poll` interval until `shutdown` is cancelled.
    pub async fn run(self: Arc<Self>, shutdown: CancellationToken, poll: Duration) {
        let poll = poll.max(Duration::from_millis(50));
        loop {
            match self.tick().await {
                Ok(report) if !report.delivered.is_empty() || report.deferred > 0 => {
                    info!(
                        target: "scheduler",
                        delivered = report.delivered.len(),
                        deferred = report.deferred,
                        "Scheduler tick processed jobs"
                    );
                }
                Ok(_) => {}
                Err(error) => warn!(target: "scheduler", "Scheduler tick failed: {error:#}"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(poll) => {}
            }
        }
    }
}

/// Validate a recurrence/timezone pair for tools.
pub fn validate_schedule_inputs(timezone: &str, recurrence: &Recurrence) -> Result<(), String> {
    parse_timezone(timezone)?;
    if let Recurrence::EveryMinutes { minutes } = recurrence
        && *minutes == 0
    {
        return Err("La recurrencia debe ser mayor que cero.".to_string());
    }
    Ok(())
}

/// Format a scheduled job for list output.
pub fn format_job_line(job: &ScheduledJob) -> String {
    let when = parse::format_local(job.due_at, &job.timezone);
    let recurrence = match &job.recurrence {
        Recurrence::Once => "una vez",
        Recurrence::EveryMinutes { minutes: _ } => "cada N minutos",
        Recurrence::Hourly => "cada hora",
        Recurrence::Daily => "diaria",
        Recurrence::Weekdays => "días laborables",
        Recurrence::Weekly => "semanal",
        Recurrence::Monthly => "mensual",
    };
    let recurrence_label = match &job.recurrence {
        Recurrence::EveryMinutes { minutes } => format!("cada {minutes} minutos"),
        _ => recurrence.to_string(),
    };
    format!(
        "[{}] {} · {} · {} · {} entrega(s)",
        job.id,
        job.kind.as_str(),
        when,
        recurrence_label,
        job.delivery_count
    )
}

/// Local-hour helper used by tests and UI.
pub fn hour_in_timezone(ms: i64, timezone: &str) -> Option<u32> {
    let tz = parse_timezone(timezone).ok()?;
    let dt = Utc.timestamp_millis_opt(ms).single()?.with_timezone(&tz);
    Some(dt.hour())
}

/// Weekday helper (0=Monday) for tests.
pub fn weekday_in_timezone(ms: i64, timezone: &str) -> Option<u32> {
    let tz = parse_timezone(timezone).ok()?;
    let dt = Utc.timestamp_millis_opt(ms).single()?.with_timezone(&tz);
    Some(dt.weekday().num_days_from_monday())
}
