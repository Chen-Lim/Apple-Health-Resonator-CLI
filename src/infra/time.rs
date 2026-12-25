use anyhow::{Context, Result};
use chrono::{DateTime, Utc};

const APPLE_HEALTH_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.f %z";

pub fn parse_apple_health_datetime(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let dt = DateTime::parse_from_str(trimmed, APPLE_HEALTH_FORMAT)
        .with_context(|| format!("invalid Apple Health datetime: {input}"))?;
    Ok(dt
        .with_timezone(&Utc)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string())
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
            parse_apple_health_datetime("2024-03-01 16:00:00 +0800").unwrap(),
            "2024-03-01T08:00:00Z"
        );
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 08:00:00.123 +0000").unwrap(),
            "2024-03-01T08:00:00Z"
        );
        assert_eq!(
            parse_apple_health_datetime("2024-03-01 08:00:00.123456 -0700").unwrap(),
            "2024-03-01T15:00:00Z"
        );
        assert!(parse_apple_health_datetime("not-a-date").is_err());
    }
}
