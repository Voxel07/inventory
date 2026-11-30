//! Deployment settings shared with the Quarkus configuration (same variable names and formats).

use std::{env, time::Duration};

/// A duration in the Quarkus format: plain seconds (`30`), a number with `ms`, `s`, `m`, `h` or `d`
/// (`500ms`, `60s`, `24h`), or ISO-8601 (`PT24H`, `P30D`, `P1DT12H`).
pub(crate) fn parse_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.bytes().all(|c| c.is_ascii_digit()) {
        return value.parse().ok().map(Duration::from_secs);
    }
    if value.starts_with(['P', 'p']) {
        return iso(&value[1..]);
    }
    let split = value.find(|c: char| !c.is_ascii_digit())?;
    let amount: u64 = value[..split].parse().ok()?;
    let seconds = match value[split..].to_ascii_lowercase().as_str() {
        "ms" => return Some(Duration::from_millis(amount)),
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return None,
    };
    amount.checked_mul(seconds).map(Duration::from_secs)
}

fn iso(rest: &str) -> Option<Duration> {
    let rest = rest.to_ascii_uppercase();
    let (days, time) = match rest.split_once('T') {
        Some((days, time)) => (days, Some(time)),
        None => (rest.as_str(), None),
    };
    let mut total = 0f64;
    let mut any = false;
    let mut add = |part: &str, units: &[(char, f64)]| -> Option<()> {
        let mut number = String::new();
        let mut allowed = units.iter();
        for c in part.chars() {
            if c.is_ascii_digit() || c == '.' {
                number.push(c);
                continue;
            }
            let (_, factor) = allowed.by_ref().find(|(unit, _)| *unit == c)?;
            total += number.parse::<f64>().ok()? * factor;
            number.clear();
            any = true;
        }
        number.is_empty().then_some(())
    };
    add(days, &[('D', 86_400.0)])?;
    if let Some(time) = time {
        if time.is_empty() {
            return None;
        }
        add(time, &[('H', 3_600.0), ('M', 60.0), ('S', 1.0)])?;
    }
    (any && total.is_finite()).then(|| Duration::from_secs_f64(total))
}

/// The duration in `name`, or `default` when unset; a malformed value stops startup.
pub(crate) fn duration(name: &str, default: Duration) -> Result<Duration, String> {
    match env::var(name) {
        Err(_) => Ok(default),
        Ok(value) if value.trim().is_empty() => Ok(default),
        Ok(value) => parse_duration(&value)
            .ok_or_else(|| format!("{name} must be a duration such as 30s, 5m, PT24H or P30D")),
    }
}

/// A positive integer in `name`, or `default` when unset.
pub(crate) fn positive(name: &str, default: u64) -> Result<u64, String> {
    match env::var(name) {
        Err(_) => Ok(default),
        Ok(value) if value.trim().is_empty() => Ok(default),
        Ok(value) => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| format!("{name} must be a positive integer")),
    }
}

/// A byte size in the Quarkus memory-size format: `10485760`, `512K`, `11M`, `1G`.
pub(crate) fn bytes(name: &str, default: u64) -> Result<u64, String> {
    let Ok(value) = env::var(name) else {
        return Ok(default);
    };
    let value = value.trim();
    if value.is_empty() {
        return Ok(default);
    }
    let invalid = || format!("{name} must be a size such as 10485760, 512K or 11M");
    let (number, factor) = match value.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&value[..value.len() - 1], 1u64 << 10),
        Some('M') => (&value[..value.len() - 1], 1 << 20),
        Some('G') => (&value[..value.len() - 1], 1 << 30),
        Some('T') => (&value[..value.len() - 1], 1 << 40),
        Some('B') => (&value[..value.len() - 1], 1),
        _ => (value, 1),
    };
    number
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(factor))
        .ok_or_else(invalid)
}

/// `REPORT_MAX_OUTPUT_ROWS` (25000): the most rows a generated report may hold.
pub(crate) fn report_output_rows() -> i64 {
    static ROWS: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *ROWS.get_or_init(|| {
        positive("REPORT_MAX_OUTPUT_ROWS", 25_000)
            .map_or(25_000, |rows| i64::try_from(rows).unwrap_or(i64::MAX))
    })
}

/// Checks the settings read lazily elsewhere, so a malformed value stops startup.
pub(crate) fn validate() -> Result<(), String> {
    positive("REPORT_MAX_OUTPUT_ROWS", 25_000)?;
    worker_jobs(env::var("INVENTORY_WORKER_JOBS").ok().as_deref())?;
    Ok(())
}

/// `API_MAX_BODY_SIZE` (11M): the largest request body any route accepts.
pub(crate) fn max_body_size() -> Result<usize, String> {
    let size = bytes("API_MAX_BODY_SIZE", 11 << 20)?;
    usize::try_from(size).map_err(|_| "API_MAX_BODY_SIZE is too large".into())
}

/// The worker jobs Quarkus knows (`INVENTORY_WORKER_JOBS`); `all` selects every one.
pub(crate) const WORKER_JOBS: [&str; 10] = [
    "outbox",
    "notifications",
    "reminders",
    "digests",
    "reports",
    "media",
    "retention",
    "sessions",
    "stock-history",
    "imports",
];

/// The selected jobs; an empty or unknown entry stops startup, as in Quarkus.
pub(crate) fn worker_jobs(value: Option<&str>) -> Result<Vec<&'static str>, String> {
    let value = value.unwrap_or("all");
    let selected: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|job| !job.is_empty())
        .collect();
    if selected.is_empty() {
        return Err("INVENTORY_WORKER_JOBS must name at least one job".into());
    }
    if let Some(unknown) = selected
        .iter()
        .find(|job| **job != "all" && !WORKER_JOBS.contains(job))
    {
        return Err(format!(
            "INVENTORY_WORKER_JOBS names an unknown job: {unknown}"
        ));
    }
    Ok(WORKER_JOBS
        .into_iter()
        .filter(|job| selected.contains(&"all") || selected.contains(job))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_use_the_quarkus_formats() {
        assert_eq!(parse_duration("30"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("60s"), Some(Duration::from_secs(60)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("24h"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_duration("PT24H"), Some(Duration::from_secs(86_400)));
        assert_eq!(
            parse_duration("P30D"),
            Some(Duration::from_secs(30 * 86_400))
        );
        assert_eq!(
            parse_duration("P1DT1H30M"),
            Some(Duration::from_secs(86_400 + 5_400))
        );
        assert_eq!(parse_duration("PT0.5S"), Some(Duration::from_millis(500)));
        for invalid in ["", "P", "PT", "5x", "s", "P1H", "PT1D"] {
            assert_eq!(parse_duration(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn worker_jobs_match_quarkus() {
        assert_eq!(worker_jobs(None).unwrap().len(), WORKER_JOBS.len());
        assert_eq!(
            worker_jobs(Some("outbox, imports")).unwrap(),
            ["outbox", "imports"]
        );
        assert!(worker_jobs(Some("csv-imports")).is_err());
        assert!(worker_jobs(Some(" , ")).is_err());
    }
}
