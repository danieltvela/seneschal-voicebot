//! Natural-language time helpers for the scheduler tools.
//!
//! The voice LLM passes structured arguments when it can, but these parsers
//! also accept common Spanish/English duration and due-time phrases so direct
//! tool calls stay forgiving.

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use regex::Regex;
use std::sync::OnceLock;

use seneschal_common::db::{local_to_utc_ms, parse_timezone};

pub fn normalize_phrase(raw: &str) -> String {
    let folded: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|ch| match ch {
            'á' | 'à' | 'â' | 'ä' | 'ã' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            other => other,
        })
        .collect();
    folded
        .replace(['¡', '¿'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse a duration into milliseconds. Accepts `5 minutes`, `5 minutos`,
/// `1h30m`, `1 hora y media`, `media hora`, `in 10 seconds`, plain seconds, etc.
pub fn parse_duration_ms(raw: &str) -> Result<i64, String> {
    let mut text = normalize_phrase(raw);
    if text.is_empty() {
        return Err("La duración está vacía.".to_string());
    }
    for prefix in ["dentro de ", "within ", "en ", "in ", "for ", "durante "] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.trim().to_string();
            break;
        }
    }
    // Common idiomatic durations before the unit scanner.
    for (from, to) in [
        ("hora y media", "90 minutos"),
        ("hora y 1/2", "90 minutos"),
        ("an hour and a half", "90 minutos"),
        ("one hour and a half", "90 minutos"),
        ("minuto y medio", "90 segundos"),
        ("a minute and a half", "90 segundos"),
        ("media hora", "30 minutos"),
        ("half an hour", "30 minutos"),
        ("half hour", "30 minutos"),
        ("medio minuto", "30 segundos"),
        ("half a minute", "30 segundos"),
        ("un dia", "1 dia"),
        ("una hora", "1 hora"),
        ("un minuto", "1 minuto"),
        ("un segundo", "1 segundo"),
        ("one day", "1 dia"),
        ("one hour", "1 hora"),
        ("one minute", "1 minuto"),
        ("one second", "1 segundo"),
        ("an hour", "1 hora"),
        ("a minute", "1 minuto"),
        ("a second", "1 segundo"),
    ] {
        text = text.replace(from, to);
    }

    let re = duration_regex();
    let mut total_ms = 0.0f64;
    let mut found = false;
    for captures in re.captures_iter(&text) {
        let value: f64 = captures[1]
            .replace(',', ".")
            .parse()
            .map_err(|_| format!("Duración inválida: '{raw}'"))?;
        let unit = &captures[2];
        let multiplier = if unit.starts_with('d') {
            86_400_000.0
        } else if unit.starts_with('h') {
            3_600_000.0
        } else if unit.starts_with('m') {
            60_000.0
        } else {
            1_000.0
        };
        total_ms += value * multiplier;
        found = true;
    }
    if !found {
        if let Ok(seconds) = text.trim().parse::<f64>() {
            total_ms = seconds * 1_000.0;
            found = true;
        }
    }
    if !found {
        return Err(format!(
            "No se pudo interpretar la duración '{raw}'. Ejemplos: '5 minutos', '1h 30m', '30 segundos'."
        ));
    }
    if !total_ms.is_finite() || total_ms <= 0.0 {
        return Err("La duración debe ser mayor que cero.".to_string());
    }
    Ok(total_ms.round() as i64)
}

fn duration_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(\d+(?:[.,]\d+)?)\s*(dias?|days?|d|horas?|hours?|hrs?|hr|h|minutos?|minutes?|mins?|min|m|segundos?|seconds?|secs?|sec|s)",
        )
        .expect("valid duration regex")
    })
}

/// Parse a due timestamp from RFC3339, epoch milliseconds, ISO local datetime,
/// a relative duration, or a natural Spanish/English date/time phrase.
pub fn parse_due_at_ms(raw: &str, timezone: &str, now_ms: i64) -> Result<i64, String> {
    let original = raw.trim();
    if original.is_empty() {
        return Err("Falta la fecha o duración.".to_string());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(original) {
        return Ok(dt.timestamp_millis());
    }
    if let Ok(number) = original.parse::<i64>() {
        if number > 1_000_000_000_000 {
            return Ok(number);
        }
        if number > 0 {
            return Ok(number * 1_000);
        }
    }

    let tz = parse_timezone(timezone)?;
    let now_local = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .ok_or_else(|| "Marca de tiempo actual inválida.".to_string())?
        .with_timezone(&tz);
    let norm = normalize_phrase(original);

    for prefix in ["dentro de ", "within ", "en ", "in "] {
        if let Some(rest) = norm.strip_prefix(prefix)
            && let Ok(duration) = parse_duration_ms(rest)
        {
            return Ok(now_ms.saturating_add(duration));
        }
    }

    if let Some(naive) = parse_iso_naive(&norm) {
        return local_to_utc_ms(tz, naive);
    }

    let time = extract_time(&norm);
    let date = extract_date(&norm, now_local.date_naive())?;
    if let Some(date) = date {
        let (hour, minute) = time.unwrap_or((9, 0));
        let naive = date
            .and_hms_opt(hour, minute, 0)
            .ok_or_else(|| "Hora inválida.".to_string())?;
        return local_to_utc_ms(tz, naive);
    }
    if let Some((hour, minute)) = time {
        let mut date = now_local.date_naive();
        let mut due = local_to_utc_ms(
            tz,
            date.and_hms_opt(hour, minute, 0)
                .ok_or_else(|| "Hora inválida.".to_string())?,
        )?;
        if due <= now_ms {
            date = date
                .succ_opt()
                .ok_or_else(|| "Fecha fuera de rango.".to_string())?;
            due = local_to_utc_ms(
                tz,
                date.and_hms_opt(hour, minute, 0)
                    .ok_or_else(|| "Hora inválida.".to_string())?,
            )?;
        }
        return Ok(due);
    }

    if let Ok(duration) = parse_duration_ms(&norm) {
        return Ok(now_ms.saturating_add(duration));
    }
    Err(format!(
        "No se pudo interpretar '{raw}'. Usa una fecha ISO, 'mañana a las 9', 'at 9:30', 'in 10 minutes' o una duración."
    ))
}

fn parse_iso_naive(norm: &str) -> Option<NaiveDateTime> {
    let cleaned = norm.replace('t', " ").replace('z', "");
    let re = Regex::new(r"(\d{4})-(\d{1,2})-(\d{1,2})(?:\s+(\d{1,2})(?::(\d{2}))?(?::(\d{2}))?)?")
        .ok()?;
    let captures = re.captures(&cleaned)?;
    let year: i32 = captures[1].parse().ok()?;
    let month: u32 = captures[2].parse().ok()?;
    let day: u32 = captures[3].parse().ok()?;
    let hour: u32 = captures
        .get(4)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(9);
    let minute: u32 = captures
        .get(5)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    let second: u32 = captures
        .get(6)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, second)
}

fn extract_date(norm: &str, today: NaiveDate) -> Result<Option<NaiveDate>, String> {
    // Explicit DD/MM/YYYY.
    if let Ok(re) = Regex::new(r"(\d{1,2})/(\d{1,2})/(\d{4})")
        && let Some(cap) = re.captures(norm)
    {
        let day: u32 = cap[1].parse().map_err(|_| "Fecha inválida.".to_string())?;
        let month: u32 = cap[2].parse().map_err(|_| "Fecha inválida.".to_string())?;
        let year: i32 = cap[3].parse().map_err(|_| "Fecha inválida.".to_string())?;
        let date = NaiveDate::from_ymd_opt(year, month, day)
            .ok_or_else(|| "Fecha inválida.".to_string())?;
        return Ok(Some(date));
    }
    if norm.contains("pasado manana") || norm.contains("day after tomorrow") {
        return Ok(today.checked_add_days(chrono::Days::new(2)));
    }
    if norm.contains("manana") || norm.contains("tomorrow") {
        return Ok(today.checked_add_days(chrono::Days::new(1)));
    }
    if norm.contains("hoy") || norm.contains("today") {
        return Ok(Some(today));
    }
    let weekdays = [
        ("monday", Weekday::Mon),
        ("lunes", Weekday::Mon),
        ("tuesday", Weekday::Tue),
        ("martes", Weekday::Tue),
        ("wednesday", Weekday::Wed),
        ("miercoles", Weekday::Wed),
        ("thursday", Weekday::Thu),
        ("jueves", Weekday::Thu),
        ("friday", Weekday::Fri),
        ("viernes", Weekday::Fri),
        ("saturday", Weekday::Sat),
        ("sabado", Weekday::Sat),
        ("sunday", Weekday::Sun),
        ("domingo", Weekday::Sun),
    ];
    for (word, weekday) in weekdays {
        if norm.split_whitespace().any(|token| token == word) {
            let current = today.weekday().num_days_from_monday() as i64;
            let target = weekday.num_days_from_monday() as i64;
            let mut ahead = (target - current).rem_euclid(7);
            if ahead == 0 {
                ahead = 0;
            }
            return Ok(today.checked_add_days(chrono::Days::new(ahead as u64)));
        }
    }
    Ok(None)
}

fn extract_time(norm: &str) -> Option<(u32, u32)> {
    let colon = Regex::new(r"(\d{1,2}):(\d{2})\s*(am|pm)?").ok()?;
    if let Some(cap) = colon.captures(norm) {
        let hour: u32 = cap[1].parse().ok()?;
        let minute: u32 = cap[2].parse().ok()?;
        let suffix = cap.get(3).map(|m| m.as_str());
        return apply_meridiem(hour, minute, suffix);
    }
    let context = Regex::new(r"(?:a las|a la|at)\s+(\d{1,2})(?:\s*(am|pm))?").ok()?;
    if let Some(cap) = context.captures(norm) {
        let hour: u32 = cap[1].parse().ok()?;
        let minute = 0;
        let suffix = cap.get(2).map(|m| m.as_str());
        return apply_meridiem(hour, minute, suffix);
    }
    let suffix_re = Regex::new(r"(\d{1,2})\s*(am|pm)").ok()?;
    if let Some(cap) = suffix_re.captures(norm) {
        let hour: u32 = cap[1].parse().ok()?;
        let minute = 0;
        return apply_meridiem(hour, minute, Some(&cap[2]));
    }
    None
}

fn apply_meridiem(hour: u32, minute: u32, suffix: Option<&str>) -> Option<(u32, u32)> {
    if minute > 59 {
        return None;
    }
    let mut hour = hour;
    match suffix.map(str::to_ascii_lowercase).as_deref() {
        Some("pm") if hour < 12 => hour += 12,
        Some("am") if hour == 12 => hour = 0,
        _ => {}
    }
    if hour > 23 {
        return None;
    }
    Some((hour, minute))
}

/// Add `duration_ms` to a timezone-local wall clock, used by snooze/timer UI.
pub fn local_now(tz: &str, now_ms: i64) -> Result<DateTime<Tz>, String> {
    let tz = parse_timezone(tz)?;
    let now = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .ok_or_else(|| "Marca de tiempo inválida.".to_string())?
        .with_timezone(&tz);
    Ok(now)
}

/// Human-readable representation for tool output.
pub fn format_local(ms: i64, timezone: &str) -> String {
    match parse_timezone(timezone) {
        Ok(tz) => match Utc.timestamp_millis_opt(ms).single() {
            Some(dt) => dt
                .with_timezone(&tz)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string(),
            None => ms.to_string(),
        },
        Err(_) => ms.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_in_spanish_and_english() {
        assert_eq!(parse_duration_ms("5 minutes").unwrap(), 300_000);
        assert_eq!(parse_duration_ms("5 minutos").unwrap(), 300_000);
        assert_eq!(parse_duration_ms("1h30m").unwrap(), 5_400_000);
        assert_eq!(parse_duration_ms("1 hora y 30 minutos").unwrap(), 5_400_000);
        assert_eq!(parse_duration_ms("media hora").unwrap(), 1_800_000);
        assert_eq!(parse_duration_ms("half an hour").unwrap(), 1_800_000);
        assert_eq!(parse_duration_ms("en 45 segundos").unwrap(), 45_000);
        assert_eq!(parse_duration_ms("2 dias").unwrap(), 172_800_000);
    }

    #[test]
    fn parses_due_dates_relative_to_timezone() {
        let now = DateTime::parse_from_rfc3339("2026-03-28T08:00:00Z")
            .unwrap()
            .timestamp_millis();
        let due = parse_due_at_ms("manana a las 9:00", "Europe/Madrid", now).unwrap();
        let expected = DateTime::parse_from_rfc3339("2026-03-29T07:00:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(due, expected);
        let relative = parse_due_at_ms("in 10 minutes", "UTC", now).unwrap();
        assert_eq!(relative, now + 600_000);
        let iso = parse_due_at_ms("2026-03-29T09:00:00", "Europe/Madrid", now).unwrap();
        assert_eq!(iso, expected);
    }
}
