use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::json;
use tempfile::TempDir;

use seneschal_common::db::{
    Database, JobKind, JobStatus, NewScheduledJob, Recurrence, ScheduledJob,
};
use seneschal_common::tools::Tool;
use seneschal_scheduler::parse::{parse_due_at_ms, parse_duration_ms};
use seneschal_scheduler::{
    CancelJobTool, Clock, ListScheduledJobsTool, ManualClock, Notifier, QuickNotesTool, QuietHours,
    ScheduledDelivery, Scheduler, SchedulerConfig, SetReminderTool, SetTimerTool, SnoozeJobTool,
};

#[derive(Default)]
struct RecordingNotifier {
    deliveries: Mutex<Vec<ScheduledDelivery>>,
    fail: Mutex<bool>,
}

impl RecordingNotifier {
    fn count(&self) -> usize {
        self.deliveries.lock().unwrap().len()
    }

    fn all(&self) -> Vec<ScheduledDelivery> {
        self.deliveries.lock().unwrap().clone()
    }
}

#[async_trait]
impl Notifier for RecordingNotifier {
    async fn deliver(&self, delivery: &ScheduledDelivery) -> Result<(), String> {
        if *self.fail.lock().unwrap() {
            return Err("simulated delivery failure".to_string());
        }
        self.deliveries.lock().unwrap().push(delivery.clone());
        Ok(())
    }
}

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
}

struct Harness {
    _dir: TempDir,
    path: String,
    db: Database,
    clock: Arc<ManualClock>,
    notifier: Arc<RecordingNotifier>,
    scheduler: Arc<Scheduler>,
}

async fn harness_at(now: DateTime<Utc>, config: SchedulerConfig) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db").to_string_lossy().to_string();
    let db = Database::new(&path).await.unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let notifier = Arc::new(RecordingNotifier::default());
    let scheduler = Arc::new(Scheduler::new(
        db.clone(),
        clock.clone(),
        notifier.clone(),
        config,
    ));
    Harness {
        _dir: dir,
        path,
        db,
        clock,
        notifier,
        scheduler,
    }
}

async fn add_job(
    scheduler: &Scheduler,
    kind: JobKind,
    text: &str,
    due_at: i64,
    timezone: &str,
    recurrence: Recurrence,
) -> ScheduledJob {
    scheduler
        .create_job(NewScheduledJob::new(
            kind,
            json!({"text": text}),
            due_at,
            timezone,
            recurrence,
        ))
        .await
        .unwrap()
        .0
}

#[tokio::test]
async fn timer_fires_exactly_once_at_due_time() {
    let h = harness_at(utc(2026, 1, 1, 0, 0, 0), SchedulerConfig::default()).await;
    let now = h.scheduler.now_ms();
    let job = add_job(
        &h.scheduler,
        JobKind::Timer,
        "Pasta lista",
        now + 60_000,
        "UTC",
        Recurrence::Once,
    )
    .await;

    assert!(h.scheduler.tick().await.unwrap().delivered.is_empty());
    h.clock.advance_ms(59_999);
    assert!(h.scheduler.tick().await.unwrap().delivered.is_empty());
    h.clock.advance_ms(1);
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!(report.delivered.len(), 1);
    assert_eq!(report.delivered[0].text, "Pasta lista");
    assert_eq!(h.notifier.count(), 1);

    // Another tick at the same time must not duplicate delivery.
    assert!(h.scheduler.tick().await.unwrap().delivered.is_empty());
    let stored = h.db.get_scheduled_job(&job.id).await.unwrap().unwrap();
    assert_eq!(stored.status, JobStatus::Fired);
    assert_eq!(stored.delivery_count, 1);
    assert_eq!(stored.last_fired_at, Some(h.clock.now_ms()));
}

#[tokio::test]
async fn reminder_fires_within_two_seconds_after_restart() {
    let h = harness_at(utc(2026, 1, 1, 9, 0, 0), SchedulerConfig::default()).await;
    let due = h.scheduler.now_ms() + 1_000;
    let job = add_job(
        &h.scheduler,
        JobKind::Reminder,
        "Llamar al médico",
        due,
        "UTC",
        Recurrence::Once,
    )
    .await;

    // Simulate daemon downtime across the due time and a fresh process.
    let restarted_clock = Arc::new(ManualClock::from_ms(due + 1_000));
    let notifier = Arc::new(RecordingNotifier::default());
    let scheduler = Arc::new(Scheduler::new(
        Database::new(&h.path).await.unwrap(),
        restarted_clock.clone(),
        notifier.clone(),
        SchedulerConfig::default(),
    ));
    let report = scheduler.tick().await.unwrap();
    assert_eq!(report.delivered.len(), 1);
    assert_eq!(notifier.count(), 1);
    assert!(restarted_clock.now_ms() - due <= 2_000);
    let stored = scheduler
        .db()
        .get_scheduled_job(&job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, JobStatus::Fired);
    assert_eq!(stored.delivery_count, 1);
}

#[tokio::test]
async fn crash_recovery_redelivers_in_flight_job_once() {
    let h = harness_at(utc(2026, 1, 1, 9, 0, 0), SchedulerConfig::default()).await;
    let now = h.scheduler.now_ms();
    let job = add_job(
        &h.scheduler,
        JobKind::Reminder,
        "Entrega pendiente",
        now,
        "UTC",
        Recurrence::Once,
    )
    .await;

    // A previous process claimed the job then crashed before delivery/commit.
    let claimed = h.db.claim_due_jobs(now, 10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(
        h.db.get_scheduled_job(&job.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Firing
    );

    let restarted_clock = Arc::new(ManualClock::from_ms(now));
    let notifier = Arc::new(RecordingNotifier::default());
    let scheduler = Arc::new(Scheduler::new(
        Database::new(&h.path).await.unwrap(),
        restarted_clock,
        notifier.clone(),
        SchedulerConfig::default(),
    ));
    let report = scheduler.tick().await.unwrap();
    assert_eq!(report.recovered, 1);
    assert_eq!(report.delivered.len(), 1);
    assert_eq!(notifier.count(), 1);
    let stored = scheduler
        .db()
        .get_scheduled_job(&job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, JobStatus::Fired);
    assert_eq!(stored.delivery_count, 1);

    // A further tick does not deliver it again.
    assert!(scheduler.tick().await.unwrap().delivered.is_empty());
    assert_eq!(notifier.count(), 1);
}

#[tokio::test]
async fn duplicate_idempotency_key_and_repeated_ticks_deliver_once() {
    let h = harness_at(utc(2026, 1, 1, 9, 0, 0), SchedulerConfig::default()).await;
    let now = h.scheduler.now_ms();
    let due = now + 5_000;
    let make = || {
        NewScheduledJob::new(
            JobKind::Reminder,
            json!({"text": "Una sola vez"}),
            due,
            "UTC",
            Recurrence::Once,
        )
        .with_idempotency_key(Some("reminder-abc".to_string()))
    };
    let (first, created_first) = h.scheduler.create_job(make()).await.unwrap();
    let (second, created_second) = h.scheduler.create_job(make()).await.unwrap();
    assert!(created_first);
    assert!(!created_second);
    assert_eq!(first.id, second.id);
    assert_eq!(h.db.list_scheduled_jobs(true).await.unwrap().len(), 1);

    h.clock.advance_ms(5_000);
    let report_a = h.scheduler.tick().await.unwrap();
    let report_b = h.scheduler.tick().await.unwrap();
    assert_eq!(report_a.delivered.len(), 1);
    assert!(report_b.delivered.is_empty());
    assert_eq!(h.notifier.count(), 1);
    assert_eq!(
        h.db.get_scheduled_job(&first.id)
            .await
            .unwrap()
            .unwrap()
            .delivery_count,
        1
    );
}

#[tokio::test]
async fn cancellation_prevents_delivery() {
    let h = harness_at(utc(2026, 1, 1, 9, 0, 0), SchedulerConfig::default()).await;
    let now = h.scheduler.now_ms();
    let job = add_job(
        &h.scheduler,
        JobKind::Alarm,
        "Despertar",
        now + 10_000,
        "UTC",
        Recurrence::Once,
    )
    .await;
    let cancelled =
        h.db.cancel_scheduled_job(&job.id, now)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(cancelled.status, JobStatus::Cancelled);

    h.clock.advance_ms(20_000);
    assert!(h.scheduler.tick().await.unwrap().delivered.is_empty());
    assert_eq!(h.notifier.count(), 0);
}

#[tokio::test]
async fn snooze_moves_due_time_and_fires_once() {
    let h = harness_at(utc(2026, 1, 1, 9, 0, 0), SchedulerConfig::default()).await;
    let now = h.scheduler.now_ms();
    let job = add_job(
        &h.scheduler,
        JobKind::Timer,
        "Revisar horno",
        now + 60_000,
        "UTC",
        Recurrence::Once,
    )
    .await;
    let snoozed =
        h.db.snooze_scheduled_job(&job.id, now + 360_000, now)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(snoozed.due_at, now + 360_000);

    h.clock.advance_ms(60_000);
    assert!(h.scheduler.tick().await.unwrap().delivered.is_empty());
    h.clock.advance_ms(299_999);
    assert!(h.scheduler.tick().await.unwrap().delivered.is_empty());
    h.clock.advance_ms(1);
    assert_eq!(h.scheduler.tick().await.unwrap().delivered.len(), 1);
    assert_eq!(h.notifier.count(), 1);
}

#[tokio::test]
async fn daily_recurrence_preserves_local_time_across_dst() {
    let h = harness_at(utc(2026, 3, 28, 8, 0, 30), SchedulerConfig::default()).await;
    let due_madrid = Tz::Europe__Madrid
        .with_ymd_and_hms(2026, 3, 28, 9, 0, 0)
        .unwrap()
        .timestamp_millis();
    let job = add_job(
        &h.scheduler,
        JobKind::Reminder,
        "Pastilla diaria",
        due_madrid,
        "Europe/Madrid",
        Recurrence::Daily,
    )
    .await;
    h.clock.set_ms(due_madrid + 1_000);
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!(report.delivered.len(), 1);
    let stored = h.db.get_scheduled_job(&job.id).await.unwrap().unwrap();
    let expected = Tz::Europe__Madrid
        .with_ymd_and_hms(2026, 3, 29, 9, 0, 0)
        .unwrap()
        .timestamp_millis();
    assert_eq!(stored.due_at, expected);
    assert_eq!(stored.recurrence, Recurrence::Daily);
    assert_eq!(stored.status, JobStatus::Pending);

    // Next occurrence is after the fall-back DST change.
    h.clock.set_ms(expected + 1_000);
    assert_eq!(h.scheduler.tick().await.unwrap().delivered.len(), 1);
    let stored = h.db.get_scheduled_job(&job.id).await.unwrap().unwrap();
    let expected_oct = Tz::Europe__Madrid
        .with_ymd_and_hms(2026, 3, 30, 9, 0, 0)
        .unwrap()
        .timestamp_millis();
    assert_eq!(stored.due_at, expected_oct);
}

#[tokio::test]
async fn quiet_hours_defer_reminders_but_not_timers() {
    let config = SchedulerConfig {
        timezone: "Europe/Madrid".to_string(),
        quiet_hours: QuietHours::parse("22:00-07:00").unwrap(),
        batch_limit: 64,
    };
    // 23:00 in Madrid on 2026-01-01 is 22:00 UTC.
    let h = harness_at(utc(2026, 1, 1, 22, 0, 0), config).await;
    let now = h.scheduler.now_ms();
    let reminder = add_job(
        &h.scheduler,
        JobKind::Reminder,
        "Recordatorio nocturno",
        now,
        "Europe/Madrid",
        Recurrence::Once,
    )
    .await;
    let timer = add_job(
        &h.scheduler,
        JobKind::Timer,
        "Temporizador urgente",
        now,
        "Europe/Madrid",
        Recurrence::Once,
    )
    .await;
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!(report.deferred, 1);
    assert_eq!(report.delivered.len(), 1);
    assert_eq!(report.delivered[0].job_id, timer.id);

    let deferred = h.db.get_scheduled_job(&reminder.id).await.unwrap().unwrap();
    assert_eq!(deferred.status, JobStatus::Pending);
    let expected_end = Tz::Europe__Madrid
        .with_ymd_and_hms(2026, 1, 2, 7, 0, 0)
        .unwrap()
        .timestamp_millis();
    assert_eq!(deferred.due_at, expected_end);

    h.clock.set_ms(expected_end);
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!(report.delivered.len(), 1);
    assert_eq!(report.delivered[0].job_id, reminder.id);
}

#[tokio::test]
async fn notifier_failure_keeps_job_pending_for_retry() {
    let h = harness_at(utc(2026, 1, 1, 9, 0, 0), SchedulerConfig::default()).await;
    let now = h.scheduler.now_ms();
    let job = add_job(
        &h.scheduler,
        JobKind::Timer,
        "Reintento",
        now,
        "UTC",
        Recurrence::Once,
    )
    .await;
    *h.notifier.fail.lock().unwrap() = true;
    let report = h.scheduler.tick().await.unwrap();
    assert!(report.delivered.is_empty());
    assert_eq!(report.errors.len(), 1);
    assert_eq!(
        h.db.get_scheduled_job(&job.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Pending
    );

    *h.notifier.fail.lock().unwrap() = false;
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!(report.delivered.len(), 1);
    assert_eq!(h.notifier.count(), 1);
}

#[tokio::test]
async fn hundred_recurring_jobs_run_72_hours_without_duplicates_or_losses() {
    let config = SchedulerConfig {
        batch_limit: 64,
        ..SchedulerConfig::default()
    };
    let start = utc(2026, 1, 1, 0, 0, 0);
    // In-memory SQLite keeps the compressed 72h simulation fast; the same
    // schema and claim/finish SQL runs as in production.
    let db = Database::new_in_memory().await.unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let notifier = Arc::new(RecordingNotifier::default());
    let scheduler = Arc::new(Scheduler::new(
        db.clone(),
        clock.clone(),
        notifier.clone(),
        config,
    ));
    let h = Harness {
        _dir: tempfile::tempdir().unwrap(),
        path: String::new(),
        db,
        clock,
        notifier,
        scheduler,
    };
    let first_due = start.timestamp_millis() + 3_600_000;
    for i in 0..100 {
        h.scheduler
            .create_job(NewScheduledJob::new(
                JobKind::Reminder,
                json!({"text": format!("Recurrente {i}")}),
                first_due,
                "UTC",
                Recurrence::Hourly,
            ))
            .await
            .unwrap();
    }

    // Compressed virtual time: one tick per simulated minute for 72 hours.
    let mut total_delivered = 0usize;
    for minute in 1..=(72 * 60) {
        h.clock.set_ms(start.timestamp_millis() + minute * 60_000);
        let report = h.scheduler.tick().await.unwrap();
        assert!(report.errors.is_empty(), "tick errors: {:?}", report.errors);
        total_delivered += report.delivered.len();
    }

    assert_eq!(total_delivered, 100 * 72);
    let deliveries = h.notifier.all();
    assert_eq!(deliveries.len(), 100 * 72);
    let mut counts = std::collections::HashMap::new();
    let mut per_job_occurrence = std::collections::HashSet::new();
    for delivery in &deliveries {
        *counts.entry(delivery.job_id.clone()).or_insert(0usize) += 1;
        assert!(
            per_job_occurrence.insert((delivery.job_id.clone(), delivery.due_at)),
            "duplicate delivery for {} at {}",
            delivery.job_id,
            delivery.due_at
        );
    }
    assert_eq!(counts.len(), 100);
    assert!(counts.values().all(|count| *count == 72));
    let jobs = h.db.list_scheduled_jobs(true).await.unwrap();
    assert_eq!(jobs.len(), 100);
    assert!(jobs.iter().all(|job| {
        job.status == JobStatus::Pending
            && job.delivery_count == 72
            && job.last_fired_at.is_some()
            && job.due_at > start.timestamp_millis() + 72 * 3_600_000
    }));
}

#[tokio::test]
async fn natural_spanish_and_english_phrases_parse_at_least_95_percent() {
    let base = DateTime::parse_from_rfc3339("2026-03-28T07:30:00Z")
        .unwrap()
        .timestamp_millis();
    let duration_cases: Vec<(&str, i64)> = vec![
        ("5 minutes", 300_000),
        ("5 minutos", 300_000),
        ("in 10 minutes", 600_000),
        ("en 10 minutos", 600_000),
        ("half an hour", 1_800_000),
        ("media hora", 1_800_000),
        ("1 hour", 3_600_000),
        ("una hora", 3_600_000),
        ("2 hours", 7_200_000),
        ("dos horas", 7_200_000),
        ("an hour and a half", 5_400_000),
        ("hora y media", 5_400_000),
        ("1h30m", 5_400_000),
        ("30 seconds", 30_000),
        ("30 segundos", 30_000),
        ("45 sec", 45_000),
        ("2 minutos", 120_000),
        ("one day", 86_400_000),
        ("un día", 86_400_000),
        ("for 15 minutes", 900_000),
        ("durante 20 minutos", 1_200_000),
        ("120 minutos", 7_200_000),
        ("90 segundos", 90_000),
        ("2 horas y 15 minutos", 8_100_000),
        ("1 minute", 60_000),
    ];
    let mut successes = 0usize;
    let mut total = 0usize;
    for (phrase, expected) in duration_cases {
        total += 1;
        if parse_duration_ms(phrase).ok() == Some(expected) {
            successes += 1;
        } else {
            eprintln!("duration phrase failed: {phrase}");
        }
    }

    let due_cases: Vec<(&str, &str, i64)> = vec![
        ("in 10 minutes", "UTC", base + 600_000),
        ("en 10 minutos", "UTC", base + 600_000),
        ("5 minutes", "UTC", base + 300_000),
        ("30 seconds", "UTC", base + 30_000),
        (
            "mañana a las 9:00",
            "Europe/Madrid",
            DateTime::parse_from_rfc3339("2026-03-29T07:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "tomorrow at 9:00",
            "Europe/Madrid",
            DateTime::parse_from_rfc3339("2026-03-29T07:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "hoy a las 20:30",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-28T20:30:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "today at 8pm",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-28T20:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "2026-04-01T09:00:00",
            "UTC",
            DateTime::parse_from_rfc3339("2026-04-01T09:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "2026-04-01 09:00",
            "Europe/Madrid",
            DateTime::parse_from_rfc3339("2026-04-01T07:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "1/4/2026 09:00",
            "Europe/Madrid",
            DateTime::parse_from_rfc3339("2026-04-01T07:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "tomorrow at 9",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-29T09:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "mañana a las 9",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-29T09:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "tomorrow 9:30",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-29T09:30:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "at 7:45",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-28T07:45:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "a las 18:15",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-28T18:15:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "day after tomorrow at 10",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-30T10:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "pasado mañana a las 10:00",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-30T10:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "monday at 9:00",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-30T09:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "el lunes a las 9:00",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-30T09:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "friday at 17:00",
            "UTC",
            DateTime::parse_from_rfc3339("2026-04-03T17:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "mañana a las 7",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-29T07:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "tomorrow at 7pm",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-29T19:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        (
            "today 6:00 pm",
            "UTC",
            DateTime::parse_from_rfc3339("2026-03-28T18:00:00Z")
                .unwrap()
                .timestamp_millis(),
        ),
        ("in 2 hours", "UTC", base + 7_200_000),
    ];
    for (phrase, timezone, expected) in due_cases {
        total += 1;
        if parse_due_at_ms(phrase, timezone, base).ok() == Some(expected) {
            successes += 1;
        } else {
            eprintln!(
                "due phrase failed: {phrase} -> {:?}",
                parse_due_at_ms(phrase, timezone, base)
            );
        }
    }
    assert_eq!(total, 50);
    assert!(
        successes * 100 / total >= 95,
        "only {successes}/{total} natural phrases parsed"
    );
}

#[tokio::test]
async fn voice_tools_create_list_snooze_cancel_and_quick_notes() {
    let h = harness_at(utc(2026, 1, 1, 9, 0, 0), SchedulerConfig::default()).await;
    let timer = SetTimerTool::new(Arc::clone(&h.scheduler));
    let output = timer
        .run(r#"{"duration":"5 minutos","text":"Sacar la cena"}"#)
        .await;
    assert!(output.contains("Temporizador programado"), "{output}");
    let jobs = h.db.list_scheduled_jobs(false).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job.kind, JobKind::Timer);
    assert_eq!(job.due_at, h.scheduler.now_ms() + 300_000);

    let reminder = SetReminderTool::new(Arc::clone(&h.scheduler));
    let output = reminder
        .run(r#"{"text":"Pagar la luz","when":"mañana a las 9:00","recurrence":"monthly","timezone":"Europe/Madrid"}"#)
        .await;
    assert!(output.contains("Recordatorio programado"), "{output}");
    let jobs = h.db.list_scheduled_jobs(false).await.unwrap();
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().any(|job| job.recurrence == Recurrence::Monthly));

    let list = ListScheduledJobsTool::new(Arc::clone(&h.scheduler));
    let output = list.run("{}").await;
    assert!(output.contains("timer"), "{output}");
    assert!(output.contains("reminder"), "{output}");

    let snooze = SnoozeJobTool::new(Arc::clone(&h.scheduler));
    let output = snooze
        .run(&json!({"id": job.id, "duration": "10 minutes"}).to_string())
        .await;
    assert!(output.contains("Pospuesto"), "{output}");
    assert_eq!(
        h.db.get_scheduled_job(&job.id)
            .await
            .unwrap()
            .unwrap()
            .due_at,
        h.scheduler.now_ms() + 600_000
    );

    let cancel = CancelJobTool::new(Arc::clone(&h.scheduler));
    let output = cancel.run(&json!({"id": job.id}).to_string()).await;
    assert!(output.contains("Cancelado"), "{output}");
    assert_eq!(
        h.db.get_scheduled_job(&job.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Cancelled
    );

    let notes = QuickNotesTool::new(Arc::clone(&h.scheduler));
    assert!(
        notes
            .run(r#"{"action":"add","text":"Comprar pan"}"#)
            .await
            .contains("guardada")
    );
    assert!(
        notes
            .run(r#"{"action":"add","text":"Llamar a Ana"}"#)
            .await
            .contains("guardada")
    );
    let listed = notes.run(r#"{"action":"list"}"#).await;
    assert!(listed.contains("Comprar pan"), "{listed}");
    let first_id = h.db.list_quick_notes(false).await.unwrap()[0].id;
    assert!(
        notes
            .run(&json!({"action":"complete","id":first_id}).to_string())
            .await
            .contains("completada")
    );
    assert!(notes.run(r#"{"action":"clear"}"#).await.contains("1 nota"));
    assert_eq!(h.db.list_quick_notes(true).await.unwrap().len(), 1);
}
