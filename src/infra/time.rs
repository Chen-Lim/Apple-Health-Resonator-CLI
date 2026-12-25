use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};

const APPLE_HEALTH_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.f %z";

pub fn parse_apple_health_datetime(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let dt = DateTime::parse_from_str(trimmed, APPLE_HEALTH_FORMAT)
        .with_context(|| format!("invalid Apple Health datetime: {input}"))?;
    Ok(dt
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

/// Compare two RFC3339 timestamps chronologically rather than lexicographically
/// (where `'.'` sorts before `'Z'`, which would mis-order fractional seconds
/// against whole-second timestamps in the same second).
pub fn is_rfc3339_at_or_before(lhs: &str, rhs: &str) -> bool {
    match (
        DateTime::parse_from_rfc3339(lhs),
        DateTime::parse_from_rfc3339(rhs),
    ) {
        (Ok(a), Ok(b)) => a <= b,
        _ => lhs <= rhs,
    }
}

pub fn now_utc_rfc3339() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_fractional_apple_health_datetimes() {
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 08:00:00 +0000").unwrap(),
            "2024-03-01T08:00:00Z"
        );
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 08:00:00.000 +0000").unwrap(),
            "2024-03-01T08:00:00Z"
        );
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 16:00:00 +0800").unwrap(),
            "2024-03-01T08:00:00Z"
        );
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 08:00:00.123 +0000").unwrap(),
            "2024-03-01T08:00:00.123Z"
        );
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 08:00:00.123000 +0000").unwrap(),
            "2024-03-01T08:00:00.123Z"
        );
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 08:00:00.123456 -0700").unwrap(),
            "2024-03-01T15:00:00.123456Z"
        );
        assert!(parse_apple_health_datetime("not-a-date").is_err());
    }

    #[test]
    fn compares_rfc3339_timestamps_chronologically_across_fractional_seconds() {
        assert!(!is_rfc3339_at_or_before(
            "2024-03-01T08:00:00.500Z",
            "2024-03-01T08:00:00Z"
        ));
        assert!(is_rfc3339_at_or_before(
            "2024-03-01T08:00:00Z",
            "2024-03-01T08:00:00.500Z"
        ));
        assert!(!is_rfc3339_at_or_before(
            "2024-03-01T08:00:00.123456Z",
            "2024-03-01T08:00:00.123Z"
        ));
        assert!(is_rfc3339_at_or_before(
            "2024-03-01T08:00:00.123Z",
            "2024-03-01T08:00:00.123456Z"
        ));
    }
}
