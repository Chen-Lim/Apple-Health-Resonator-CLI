use std::collections::HashSet;

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, SecondsFormat, Utc};
use duckdb::types::{TimeUnit, ValueRef};
use duckdb::Connection;
use serde_json::{Map, Number, Value};

use crate::domain::{DateRange, InspectSummary, SourceCount, StatsSummary, TypeCount};

pub fn fetch_inspect_summary(conn: &Connection) -> Result<InspectSummary> {
    let tables = {
        let mut stmt = conn.prepare(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'main' AND table_name NOT IN ('records_staging', 'workouts_staging') \
             ORDER BY table_name",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<duckdb::Result<Vec<_>>>()?
    };

    let record_count: i64 = conn.query_row("SELECT COUNT(*) FROM records", [], |row| row.get(0))?;
    let workout_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM workouts", [], |row| row.get(0))?;
    let date_range = conn.query_row(
        r#"
        SELECT
            COALESCE(
                arg_min(start_date, TRY_CAST(start_date AS TIMESTAMPTZ)),
                MIN(start_date)
            ),
            COALESCE(
                arg_max(end_date, TRY_CAST(end_date AS TIMESTAMPTZ)),
                MAX(end_date)
            )
        FROM (
            SELECT start_date, end_date FROM records
            UNION ALL
            SELECT start_date, end_date FROM workouts
        ) AS combined
        "#,
        [],
        |row| {
            Ok(DateRange {
                start: row.get(0)?,
                end: row.get(1)?,
            })
        },
    )?;

    let sources = {
        let mut stmt = conn.prepare(
            r#"
            SELECT DISTINCT source_name
            FROM (
                SELECT source_name FROM records
                UNION
                SELECT source_name FROM workouts
            ) AS combined
            WHERE source_name IS NOT NULL AND source_name != ''
            ORDER BY source_name
            "#,
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<duckdb::Result<Vec<_>>>()?
    };

    let record_types = {
        let mut stmt =
            conn.prepare("SELECT DISTINCT record_type FROM records ORDER BY record_type")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<duckdb::Result<Vec<_>>>()?
    };

    Ok(InspectSummary {
        tables,
        record_count,
        workout_count,
        date_range,
        sources,
        record_types,
    })
}

pub fn fetch_stats_summary(conn: &Connection) -> Result<StatsSummary> {
    let total_records: i64 =
        conn.query_row("SELECT COUNT(*) FROM records", [], |row| row.get(0))?;
    let total_workouts: i64 =
        conn.query_row("SELECT COUNT(*) FROM workouts", [], |row| row.get(0))?;

    let top_types = {
        let mut stmt = conn.prepare(
            "SELECT record_type, COUNT(*) AS count FROM records GROUP BY record_type ORDER BY count DESC, record_type ASC LIMIT 10",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(TypeCount {
                record_type: row.get(0)?,
                count: row.get(1)?,
            })
        })?;
        rows.collect::<duckdb::Result<Vec<_>>>()?
    };

    let top_sources = {
        let mut stmt = conn.prepare(
            r#"
            SELECT source_name, COUNT(*) AS count
            FROM (
                SELECT source_name FROM records
                UNION ALL
                SELECT source_name FROM workouts
            ) AS combined
            WHERE source_name IS NOT NULL AND source_name != ''
            GROUP BY source_name
            ORDER BY count DESC, source_name ASC
            LIMIT 10
            "#,
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SourceCount {
                source_name: row.get(0)?,
                count: row.get(1)?,
            })
        })?;
        rows.collect::<duckdb::Result<Vec<_>>>()?
    };

    let recent_threshold = (Utc::now() - Duration::days(30))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let recent_activity: bool = conn.query_row(
        r#"
        SELECT
            EXISTS(SELECT 1 FROM records WHERE TRY_CAST(start_date AS TIMESTAMPTZ) >= CAST(? AS TIMESTAMPTZ))
         OR EXISTS(SELECT 1 FROM workouts WHERE TRY_CAST(start_date AS TIMESTAMPTZ) >= CAST(? AS TIMESTAMPTZ))
        "#,
        [&recent_threshold, &recent_threshold],
        |row| row.get(0),
    )?;

    Ok(StatsSummary {
        total_records,
        total_workouts,
        top_types,
        top_sources,
        recent_activity,
    })
}

pub fn run_select_query(
    conn: &Connection,
    sql: &str,
    limit: usize,
) -> Result<Vec<Map<String, Value>>> {
    validate_select_sql(sql)?;
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;

    // DuckDB only resolves the result schema once the query has executed, so we
    // pull column names through `Rows::as_ref()` after `query()` rather than
    // off the prepared statement.
    let raw_column_names: Vec<String> = match rows.as_ref() {
        Some(s) => s
            .column_names()
            .into_iter()
            .map(|name| name.to_string())
            .collect(),
        None => Vec::new(),
    };
    let column_names = disambiguate_column_names(raw_column_names);

    let mut results = Vec::new();
    while results.len() < limit {
        let Some(row) = rows.next()? else {
            break;
        };
        let mut object = Map::with_capacity(column_names.len());
        for (idx, name) in column_names.iter().enumerate() {
            let value = value_ref_to_json(row.get_ref(idx)?);
            object.insert(name.clone(), value);
        }
        results.push(object);
    }
    Ok(results)
}

fn disambiguate_column_names(raw_names: Vec<String>) -> Vec<String> {
    let mut used = HashSet::with_capacity(raw_names.len());
    let mut result = Vec::with_capacity(raw_names.len());
    for name in raw_names {
        if used.insert(name.clone()) {
            result.push(name);
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{name}_{suffix}");
                if used.insert(candidate.clone()) {
                    result.push(candidate);
                    break;
                }
                suffix += 1;
            }
        }
    }
    result
}

fn value_ref_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Boolean(v) => Value::from(v),
        ValueRef::TinyInt(v) => Value::from(v as i64),
        ValueRef::SmallInt(v) => Value::from(v as i64),
        ValueRef::Int(v) => Value::from(v as i64),
        ValueRef::BigInt(v) => Value::from(v),
        ValueRef::HugeInt(v) => match i64::try_from(v) {
            Ok(n) => Value::from(n),
            Err(_) => Value::from(v.to_string()),
        },
        ValueRef::UTinyInt(v) => Value::from(v as u64),
        ValueRef::USmallInt(v) => Value::from(v as u64),
        ValueRef::UInt(v) => Value::from(v as u64),
        ValueRef::UBigInt(v) => Value::from(v),
        ValueRef::Float(v) => finite_f64_to_json(f64::from(v)),
        ValueRef::Double(v) => finite_f64_to_json(v),
        ValueRef::Decimal(d) => decimal_to_json(&d.to_string()),
        ValueRef::Date32(days) => Value::from(format_date32(days)),
        ValueRef::Timestamp(unit, val) => Value::from(format_timestamp(unit, val)),
        ValueRef::Time64(unit, val) => Value::from(format_time64(unit, val)),
        ValueRef::Interval {
            months,
            days,
            nanos,
        } => Value::from(format_interval(months, days, nanos)),
        ValueRef::Text(bytes) => Value::from(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::from(hex::encode(bytes)),
        other => Value::from(format!("{:?}", other)),
    }
}

fn decimal_to_json(s: &str) -> Value {
    let trimmed = s.trim();
    // Exact integer decimals (including e.g. "42.00"): emit JSON integer when
    // fitting in i64/u64, otherwise keep exact decimal string rather than
    // rounding through f64.
    let (int_part, frac_part) = match trimmed.split_once('.') {
        Some((int_part, frac_part)) => (int_part, frac_part),
        None => (trimmed, ""),
    };
    if frac_part.bytes().all(|b| b == b'0') {
        if let Ok(n) = int_part.parse::<i64>() {
            return Value::from(n);
        }
        if let Ok(n) = int_part.parse::<u64>() {
            return Value::from(n);
        }
        return Value::from(trimmed);
    }

    // Fractional decimals: emit as JSON number only when f64 round-trips the
    // exact decimal value without rounding; otherwise preserve exact text.
    if let Ok(num) = serde_json::from_str::<Number>(trimmed) {
        let rendered = num.to_string();
        if let (Some(orig), Some(roundtrip)) =
            (canonical_decimal(trimmed), canonical_decimal(&rendered))
        {
            if orig == roundtrip {
                return Value::Number(num);
            }
        }
    }
    Value::from(trimmed)
}

/// Canonical `(negative, trimmed_significant_digits, base10_exponent)` for
/// plain or scientific-notation decimal strings.
fn canonical_decimal(s: &str) -> Option<(bool, String, i64)> {
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let (mantissa, exp) = match rest.find(['e', 'E']) {
        Some(pos) => (&rest[..pos], rest[pos + 1..].parse::<i64>().ok()?),
        None => (rest, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let mut scale = exp.checked_sub(i64::try_from(frac_part.len()).ok()?)?;

    let trimmed_leading = digits.trim_start_matches('0');
    if trimmed_leading.is_empty() {
        return Some((false, String::new(), 0));
    }
    let trimmed = trimmed_leading.trim_end_matches('0');
    let trailing_zeros = trimmed_leading.len() - trimmed.len();
    scale = scale.checked_add(i64::try_from(trailing_zeros).ok()?)?;

    Some((neg, trimmed.to_string(), scale))
}

fn finite_f64_to_json(v: f64) -> Value {
    if v.is_finite() {
        Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    }
}

fn format_date32(days: i32) -> String {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("unix epoch is valid");
    epoch
        .checked_add_signed(Duration::days(i64::from(days)))
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| format!("Date32({days})"))
}

fn format_timestamp(unit: TimeUnit, val: i64) -> String {
    let dt = match unit {
        TimeUnit::Second => DateTime::<Utc>::from_timestamp(val, 0),
        TimeUnit::Millisecond => DateTime::<Utc>::from_timestamp_millis(val),
        TimeUnit::Microsecond => DateTime::<Utc>::from_timestamp_micros(val),
        TimeUnit::Nanosecond => Some(DateTime::<Utc>::from_timestamp_nanos(val)),
    };
    match dt {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::AutoSi, true),
        None => format!("Timestamp({unit:?}, {val})"),
    }
}

fn format_time64(unit: TimeUnit, val: i64) -> String {
    let total_nanos = match unit {
        TimeUnit::Second => u64::try_from(val)
            .ok()
            .and_then(|v| v.checked_mul(1_000_000_000)),
        TimeUnit::Millisecond => u64::try_from(val)
            .ok()
            .and_then(|v| v.checked_mul(1_000_000)),
        TimeUnit::Microsecond => u64::try_from(val).ok().and_then(|v| v.checked_mul(1_000)),
        TimeUnit::Nanosecond => u64::try_from(val).ok(),
    };
    if let Some(nanos) = total_nanos {
        let secs = u32::try_from(nanos / 1_000_000_000).ok();
        let subsec_nanos = (nanos % 1_000_000_000) as u32;
        if secs == Some(86_400) && subsec_nanos == 0 {
            return "24:00:00".to_string();
        }
        if let Some(time) =
            secs.and_then(|s| NaiveTime::from_num_seconds_from_midnight_opt(s, subsec_nanos))
        {
            if subsec_nanos == 0 {
                return time.format("%H:%M:%S").to_string();
            }
            if subsec_nanos.is_multiple_of(1_000) {
                let micros = subsec_nanos / 1_000;
                return format!("{}.{:06}", time.format("%H:%M:%S"), micros);
            }
            return format!("{}.{:09}", time.format("%H:%M:%S"), subsec_nanos);
        }
    }
    format!("Time64({unit:?}, {val})")
}

fn format_interval(months: i32, days: i32, nanos: i64) -> String {
    let mut parts = Vec::new();
    let years = months / 12;
    let rem_months = months % 12;
    if years != 0 {
        let unit = if years.unsigned_abs() == 1 {
            "year"
        } else {
            "years"
        };
        parts.push(format!("{years} {unit}"));
    }
    if rem_months != 0 {
        let unit = if rem_months.unsigned_abs() == 1 {
            "month"
        } else {
            "months"
        };
        parts.push(format!("{rem_months} {unit}"));
    }
    if days != 0 {
        let unit = if days.unsigned_abs() == 1 {
            "day"
        } else {
            "days"
        };
        parts.push(format!("{days} {unit}"));
    }
    if nanos != 0 || parts.is_empty() {
        let sign = if nanos < 0 { "-" } else { "" };
        let abs_nanos = nanos.unsigned_abs();
        let total_secs = abs_nanos / 1_000_000_000;
        let subsec_nanos = abs_nanos % 1_000_000_000;
        let hours = total_secs / 3600;
        let minutes = (total_secs % 3600) / 60;
        let seconds = total_secs % 60;
        if subsec_nanos == 0 {
            parts.push(format!("{sign}{hours:02}:{minutes:02}:{seconds:02}"));
        } else if subsec_nanos.is_multiple_of(1_000) {
            let micros = subsec_nanos / 1_000;
            parts.push(format!(
                "{sign}{hours:02}:{minutes:02}:{seconds:02}.{micros:06}"
            ));
        } else {
            parts.push(format!(
                "{sign}{hours:02}:{minutes:02}:{seconds:02}.{subsec_nanos:09}"
            ));
        }
    }
    parts.join(" ")
}

/// Tokens that may not appear anywhere in user-supplied SQL.
///
/// DuckDB has no equivalent of SQLite's `sqlite3_stmt_readonly`, so we enforce
/// read-only intent by combining a leading-keyword check with a token-level
/// blacklist over the SQL with string literals and comments stripped.
const FORBIDDEN_TOKENS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "UPSERT",
    "TRUNCATE",
    "CREATE",
    "DROP",
    "ALTER",
    "RENAME",
    "VACUUM",
    "ANALYZE",
    "REINDEX",
    "ATTACH",
    "DETACH",
    "COPY",
    "EXPORT",
    "IMPORT",
    "INSTALL",
    "LOAD",
    "PRAGMA",
    "SET",
    "RESET",
    "CALL",
    "USE",
    "GRANT",
    "REVOKE",
    "CHECKPOINT",
];

fn validate_select_sql(sql: &str) -> Result<()> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        bail!("query must not be empty");
    }

    let stripped_raw = strip_strings_and_comments(trimmed)?;
    let stripped = stripped_raw.trim();
    let stripped = stripped.strip_suffix(';').unwrap_or(stripped).trim();
    if stripped.is_empty() {
        bail!("query must not be empty");
    }

    if stripped.contains(';') {
        bail!("multiple SQL statements are not allowed");
    }

    let first_token = leading_keyword(stripped)
        .ok_or_else(|| anyhow!("failed to determine SQL statement type"))?;
    if first_token != "select" && first_token != "with" {
        bail!("only SELECT statements are allowed");
    }

    let upper = stripped.to_ascii_uppercase();
    for forbidden in FORBIDDEN_TOKENS {
        if contains_word(&upper, forbidden) {
            bail!("forbidden keyword in query: {forbidden}");
        }
    }

    if first_token == "with" && !contains_word(&upper, "SELECT") {
        bail!("WITH statements must resolve to a SELECT");
    }

    Ok(())
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn consume_digits(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() {
        if bytes[*i].is_ascii_digit() {
            *i += 1;
        } else if bytes[*i] == b'_' && bytes.get(*i + 1).is_some_and(u8::is_ascii_digit) {
            *i += 2;
        } else {
            break;
        }
    }
}

/// Consume a DuckDB (`libpg_query`) numeric literal — base-10 integer/decimal
/// with optional `_` separators and `[eE][+-]?` exponent — starting at `start`,
/// where `bytes[start]` is an ASCII digit or `.` followed by a digit.
///
/// DuckDB does not support bare `0x...` or `0b...` numeric literals (`0x1a`
/// lexes as `0` followed by identifier `x1a`), so only base-10 forms are
/// consumed here.
fn scan_numeric_literal(bytes: &[u8], start: usize) -> usize {
    let mut i = start;

    if bytes[i].is_ascii_digit() {
        consume_digits(bytes, &mut i);
    }

    // Optional fractional part (avoid consuming `..` range operator).
    if i < bytes.len() && bytes[i] == b'.' && bytes.get(i + 1) != Some(&b'.') {
        i += 1;
        if i < bytes.len() && bytes[i].is_ascii_digit() {
            consume_digits(bytes, &mut i);
        }
    }

    // Optional exponent: [eE][+-]?[0-9](_?[0-9])*
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut exp_idx = i + 1;
        if exp_idx < bytes.len() && (bytes[exp_idx] == b'+' || bytes[exp_idx] == b'-') {
            exp_idx += 1;
        }
        if exp_idx < bytes.len() && bytes[exp_idx].is_ascii_digit() {
            i = exp_idx;
            consume_digits(bytes, &mut i);
        }
    }

    i
}

fn match_dollar_quote_tag(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let mut j = start + 1;
    if j < bytes.len() && bytes[j] == b'$' {
        return Some(j);
    }
    let first = *bytes.get(j)?;
    if !(first.is_ascii_alphabetic() || first == b'_' || first >= 0x80) {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'$' {
            return Some(j);
        }
        if b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80 {
            j += 1;
        } else {
            return None;
        }
    }
    None
}

/// Replace string literals with `''`, mask double-quoted identifiers with
/// `"ident"`, and remove SQL comments (including nested block comments) so that
/// keyword and multi-statement scanning cannot be bypassed or falsely tripped.
fn strip_strings_and_comments(sql: &str) -> Result<String> {
    let mut out = Vec::with_capacity(sql.len());
    let bytes = sql.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];

        // Line comment: -- ... (\n or \r, matching DuckDB/libpg_query)
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            out.push(b' ');
            continue;
        }

        // Nested block comment: /* /* ... */ */
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                bail!("unterminated block comment");
            }
            out.push(b' ');
            continue;
        }

        // Postgres/DuckDB escape string literal: E'...' or e'...'
        if (b == b'E' || b == b'e') && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            i += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    if i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    bail!("unterminated string literal");
                }
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                bail!("unterminated string literal");
            }
            out.extend_from_slice(b"''");
            continue;
        }

        // Numeric literal, consumed whole so exponent (`1e2`) or underscore
        // (`1_000`) suffixes are not mis-lexed as identifiers that swallow a
        // following `$` dollar-quote delimiter.
        if b.is_ascii_digit() || (b == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let end = scan_numeric_literal(bytes, i);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        }

        // Unquoted identifier (including `$` in continuation characters, per
        // PostgreSQL/DuckDB rules), consumed whole so `a$$` or `x$a$` is not
        // mis-lexed as a dollar-quoted string and `CASE'a'` is not mis-lexed as
        // an `E'...'` escape string.
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            out.extend_from_slice(&bytes[start..i]);
            continue;
        }

        // Single-quoted string literal (with '' escape)
        if b == b'\'' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                bail!("unterminated string literal");
            }
            out.extend_from_slice(b"''");
            continue;
        }

        // Dollar-quoted string literal: $$...$$ or $tag$...$tag$
        if b == b'$' {
            if let Some(tag_end) = match_dollar_quote_tag(bytes, i) {
                let delim = &bytes[i..=tag_end];
                let search_start = tag_end + 1;
                let rel_pos = bytes[search_start..]
                    .windows(delim.len())
                    .position(|w| w == delim)
                    .ok_or_else(|| anyhow!("unterminated dollar-quoted string"))?;
                i = search_start + rel_pos + delim.len();
                out.extend_from_slice(b"''");
                continue;
            }
        }

        // Double-quoted identifier (with "" escape), masked so quoted aliases
        // like AS "set" do not trigger keyword blacklists.
        if b == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                bail!("unterminated double-quoted identifier");
            }
            out.extend_from_slice(b"\"ident\"");
            continue;
        }

        out.push(b);
        i += 1;
    }

    String::from_utf8(out).map_err(|e| anyhow!("invalid UTF-8 after SQL lexing: {e}"))
}

fn contains_word(haystack_upper: &str, word_upper: &str) -> bool {
    let bytes = haystack_upper.as_bytes();
    let needle = word_upper.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    let is_word_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let before_ok = i == 0 || !is_word_char(bytes[i - 1]);
            let after_idx = i + needle.len();
            let after_ok = after_idx == bytes.len() || !is_word_char(bytes[after_idx]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn leading_keyword(sql: &str) -> Option<String> {
    let rest = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    let end = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_select() {
        validate_select_sql("SELECT * FROM records").unwrap();
        validate_select_sql("  select 1  ").unwrap();
        validate_select_sql("SELECT 1;").unwrap();
        validate_select_sql("SELECT 1; -- trailing comment").unwrap();
        validate_select_sql("SELECT 1; /* trailing comment */").unwrap();
        validate_select_sql("(SELECT 1)").unwrap();
        validate_select_sql("WITH t AS (SELECT 1) SELECT * FROM t").unwrap();
    }

    #[test]
    fn allows_replace_scalar_function() {
        validate_select_sql(
            "SELECT REPLACE(record_type, 'HKQuantityTypeIdentifier', '') AS metric FROM records LIMIT 5",
        )
        .unwrap();
    }

    #[test]
    fn allows_quoted_identifier_matching_forbidden_keyword() {
        validate_select_sql(r#"SELECT 1 AS "set", 2 AS "update""col""#).unwrap();
    }

    #[test]
    fn rejects_empty_and_comment_only_queries() {
        assert!(validate_select_sql("").is_err());
        assert!(validate_select_sql("   ").is_err());
        assert!(validate_select_sql(";").is_err());
        assert!(validate_select_sql("-- comment only").is_err());
        assert!(validate_select_sql("/* comment only */").is_err());
    }

    #[test]
    fn rejects_writes() {
        assert!(validate_select_sql("INSERT INTO records VALUES (1)").is_err());
        assert!(validate_select_sql("DELETE FROM records").is_err());
        assert!(validate_select_sql("UPDATE records SET unit = 'x'").is_err());
        assert!(validate_select_sql("DROP TABLE records").is_err());
    }

    #[test]
    fn rejects_duckdb_sandbox_escape() {
        assert!(validate_select_sql("COPY records TO 'out.csv'").is_err());
        assert!(validate_select_sql("ATTACH 'evil.db'").is_err());
        assert!(validate_select_sql("PRAGMA threads=1").is_err());
        assert!(validate_select_sql("INSTALL httpfs").is_err());
        assert!(validate_select_sql("LOAD httpfs").is_err());
    }

    #[test]
    fn rejects_multi_statement() {
        assert!(validate_select_sql("SELECT 1; DELETE FROM records").is_err());
        assert!(validate_select_sql("SELECT 1; SELECT 2;").is_err());
        assert!(validate_select_sql("SELECT 1;;").is_err());
    }

    #[test]
    fn handles_nested_block_comments() {
        validate_select_sql("SELECT /* outer /* inner DELETE */ still outer */ 1").unwrap();
        assert!(validate_select_sql("SELECT /* outer /* inner */ ; DELETE FROM records").is_err());
        assert!(
            validate_select_sql("SELECT /* outer /* inner */ outer */ ; DELETE FROM records")
                .is_err()
        );
        assert!(validate_select_sql("/* outer /* inner */ DROP TABLE records").is_err());
    }

    #[test]
    fn handles_escape_string_literals() {
        // Escaped quote inside E'...' stays inside the literal.
        validate_select_sql(r#"SELECT E'\'' AS q"#).unwrap();
        validate_select_sql(r#"SELECT e'\'; DELETE FROM records' AS s"#).unwrap();
        // Escaped backslash before closing quote ends the literal, exposing the 2nd statement.
        assert!(validate_select_sql(r#"SELECT E'\\'; DELETE FROM records"#).is_err());
        assert!(validate_select_sql(r#"SELECT E'\''; DELETE FROM records"#).is_err());
        // Unterminated escape string must fail.
        assert!(validate_select_sql(r#"SELECT E'unterminated\'"#).is_err());
        assert!(validate_select_sql(r#"SELECT E'unterminated\"#).is_err());
        // Keyword ending in 'E' immediately before single-quoted string is not an escape string.
        validate_select_sql("SELECT CASE'a' WHEN 'a' THEN 1 END").unwrap();
    }

    #[test]
    fn handles_dollar_quoted_strings() {
        validate_select_sql("SELECT $$hello; DELETE FROM records$$ AS s").unwrap();
        validate_select_sql("SELECT $tag$hello; DROP TABLE records$tag$ AS s").unwrap();
        assert!(validate_select_sql("SELECT $$hello$$; DELETE FROM records").is_err());
        assert!(validate_select_sql("SELECT $tag$hello$tag$; DROP TABLE records").is_err());
        assert!(validate_select_sql("SELECT $$unterminated").is_err());
        assert!(validate_select_sql("SELECT $tag$unterminated").is_err());
        // Mismatched tags must fail as unterminated.
        assert!(validate_select_sql("SELECT $a$hello$b$").is_err());
        // `$` in unquoted identifiers must not open a dollar-quoted string.
        validate_select_sql("SELECT col$a$b FROM records").unwrap();
        assert!(validate_select_sql("SELECT a$$; DELETE FROM records; -- $$").is_err());
        assert!(validate_select_sql("SELECT x$a$; DELETE FROM records; -- $a$").is_err());
        // After a base-10 numeric literal (including exponent/underscore forms),
        // `$$` starts a real dollar-quoted string in DuckDB.
        assert!(validate_select_sql("SELECT 1$$ ' $$ ; DELETE FROM records -- '").is_err());
        assert!(validate_select_sql("SELECT 1e2$$ ' $$ ; DELETE FROM records -- '").is_err());
        assert!(validate_select_sql("SELECT 1.5e+2$$ ' $$ ; DELETE FROM records -- '").is_err());
        assert!(validate_select_sql("SELECT .5e-2$$ ' $$ ; DELETE FROM records -- '").is_err());
        assert!(validate_select_sql("SELECT 1_000$$ ' $$ ; DELETE FROM records -- '").is_err());
        // DuckDB has no bare 0x/0b numeric literals (`0x1$$` lexes as `0` + identifier `x1$$`),
        // and trailing invalid numeric suffixes (`1_`, `1e`) also start identifiers.
        assert!(validate_select_sql("SELECT 0x1$$; DELETE FROM records; -- $$").is_err());
        assert!(validate_select_sql("SELECT 0b1$$; DELETE FROM records; -- $$").is_err());
        assert!(validate_select_sql("SELECT 1_$$; DELETE FROM records; -- $$").is_err());
        assert!(validate_select_sql("SELECT 1e$$; DELETE FROM records; -- $$").is_err());
        assert!(validate_select_sql(r#"SELECT 1E'\''; DELETE FROM records"#).is_err());

        // Confirm directly against DuckDB that `0x1a` / `0b10` lex as `0` + identifier alias.
        let conn = Connection::open_in_memory().unwrap();
        let rows = run_select_query(&conn, "SELECT 0x1a, 0b10", 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("x1a"), Some(&Value::from(0)));
        assert_eq!(rows[0].get("b10"), Some(&Value::from(0)));
    }

    #[test]
    fn rejects_unterminated_quotes() {
        assert!(validate_select_sql("SELECT 'unterminated").is_err());
        assert!(validate_select_sql("SELECT '''").is_err());
        assert!(validate_select_sql(r#"SELECT 1 AS "unterminated"#).is_err());
        assert!(validate_select_sql("SELECT 1 AS \"\"\"").is_err());
        assert!(validate_select_sql("SELECT 1 AS \"\"\"\"").is_ok());
    }

    #[test]
    fn rejects_keywords_hidden_in_comments_safely() {
        // Comment-stripped SELECT with a forbidden keyword in a real position should still fail.
        assert!(validate_select_sql("/* comment */ DROP TABLE records").is_err());
        // Bare CR ends a `--` line comment in DuckDB/libpg_query.
        assert!(validate_select_sql("SELECT 1 -- comment\r; DELETE FROM records").is_err());
        validate_select_sql("SELECT 1 -- comment\r\n").unwrap();
        // But a forbidden keyword purely inside a comment must not falsely trigger.
        validate_select_sql("SELECT 1 -- INSERT not real").unwrap();
        validate_select_sql("SELECT 1 /* DELETE comment */").unwrap();
    }

    #[test]
    fn allows_forbidden_word_inside_string_literal_and_utf8() {
        validate_select_sql("SELECT 'INSERT into thing' AS s").unwrap();
        validate_select_sql("SELECT '我的 iPhone' AS 设备 FROM records").unwrap();
    }

    #[test]
    fn preserves_column_order_and_disambiguates_duplicates() {
        let conn = Connection::open_in_memory().unwrap();
        let rows = run_select_query(&conn, "SELECT 1 AS z, 2 AS a, 3 AS m", 10).unwrap();
        assert_eq!(rows.len(), 1);
        let keys: Vec<&str> = rows[0].keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["z", "a", "m"]);
        assert_eq!(
            serde_json::to_string(&rows).unwrap(),
            r#"[{"z":1,"a":2,"m":3}]"#
        );

        let dup_rows =
            run_select_query(&conn, "SELECT 1 AS a, 2 AS a, 3 AS a_2, 4 AS a", 10).unwrap();
        assert_eq!(dup_rows.len(), 1);
        let dup_keys: Vec<&str> = dup_rows[0].keys().map(String::as_str).collect();
        assert_eq!(dup_keys, vec!["a", "a_2", "a_2_2", "a_3"]);
        assert_eq!(
            serde_json::to_string(&dup_rows).unwrap(),
            r#"[{"a":1,"a_2":2,"a_2_2":3,"a_3":4}]"#
        );
    }

    #[test]
    fn enforces_limit_including_zero() {
        let conn = Connection::open_in_memory().unwrap();
        let zero_rows = run_select_query(&conn, "SELECT i FROM range(5) t(i)", 0).unwrap();
        assert!(zero_rows.is_empty());

        let two_rows = run_select_query(&conn, "SELECT i FROM range(5) t(i)", 2).unwrap();
        assert_eq!(two_rows.len(), 2);
        assert_eq!(two_rows[0].get("i"), Some(&Value::from(0)));
        assert_eq!(two_rows[1].get("i"), Some(&Value::from(1)));
    }

    #[test]
    fn serializes_derived_duckdb_types_accurately() {
        let conn = Connection::open_in_memory().unwrap();
        let sql = r#"
            SELECT
                SUM(v) AS sum_hugeint_fits_i64,
                CAST('170141183460469231731687303715884105727' AS HUGEINT) AS hugeint_overflow,
                CAST(123.45 AS DECIMAL(10, 2)) AS dec_val,
                CAST(42.00 AS DECIMAL(10, 2)) AS dec_int,
                CAST(9223372036854775807 AS DECIMAL(20, 0)) AS dec_i64_max,
                CAST('0.000001' AS DECIMAL(10, 6)) AS dec_small_exact,
                CAST('12345678901234567890.12345678' AS DECIMAL(28, 8)) AS dec_high_prec_frac,
                CAST('100000000000000000001' AS DECIMAL(22, 0)) AS dec_high_prec_int,
                DATE '2024-03-01' AS d_post,
                DATE '1969-12-31' AS d_pre,
                TIMESTAMP '2024-03-01 12:34:56' AS ts_sec,
                TIMESTAMP '2024-03-01 12:34:56.123456' AS ts_us,
                TIME '08:30:00' AS t_sec,
                TIME '08:30:15.250000' AS t_us,
                TIME '24:00:00' AS t_eod,
                INTERVAL '1 year 2 months 3 days 4 hours 5 minutes 6 seconds' AS iv_full,
                INTERVAL '0 seconds' AS iv_zero,
                INTERVAL '-1 hour 30 minutes' AS iv_neg,
                CAST('NaN' AS DOUBLE) AS nan_double,
                CAST('Infinity' AS DOUBLE) AS inf_double,
                CAST('-Infinity' AS FLOAT) AS neg_inf_float
            FROM (VALUES (10::BIGINT), (20::BIGINT)) t(v)
        "#;
        let rows = run_select_query(&conn, sql, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];

        assert_eq!(
            row.get("sum_hugeint_fits_i64").and_then(Value::as_i64),
            Some(30)
        );
        assert_eq!(
            row.get("hugeint_overflow"),
            Some(&Value::from("170141183460469231731687303715884105727"))
        );
        assert_eq!(row.get("dec_val").and_then(Value::as_f64), Some(123.45));
        assert!(row.get("dec_val").is_some_and(Value::is_number));
        assert_eq!(row.get("dec_int").and_then(Value::as_i64), Some(42));
        assert_eq!(
            row.get("dec_i64_max").and_then(Value::as_i64),
            Some(i64::MAX)
        );
        assert_eq!(
            row.get("dec_small_exact").and_then(Value::as_f64),
            Some(0.000001)
        );
        assert!(row.get("dec_small_exact").is_some_and(Value::is_number));
        // High-precision decimals that would be rounded by f64 stay exact strings.
        assert_eq!(
            row.get("dec_high_prec_frac"),
            Some(&Value::from("12345678901234567890.12345678"))
        );
        assert_eq!(
            row.get("dec_high_prec_int"),
            Some(&Value::from("100000000000000000001"))
        );
        assert_eq!(row.get("d_post"), Some(&Value::from("2024-03-01")));
        assert_eq!(row.get("d_pre"), Some(&Value::from("1969-12-31")));
        assert_eq!(
            row.get("ts_sec"),
            Some(&Value::from("2024-03-01T12:34:56Z"))
        );
        assert_eq!(
            row.get("ts_us"),
            Some(&Value::from("2024-03-01T12:34:56.123456Z"))
        );
        assert_eq!(row.get("t_sec"), Some(&Value::from("08:30:00")));
        assert_eq!(row.get("t_us"), Some(&Value::from("08:30:15.250000")));
        assert_eq!(row.get("t_eod"), Some(&Value::from("24:00:00")));
        assert_eq!(
            row.get("iv_full"),
            Some(&Value::from("1 year 2 months 3 days 04:05:06"))
        );
        assert_eq!(row.get("iv_zero"), Some(&Value::from("00:00:00")));
        assert_eq!(row.get("iv_neg"), Some(&Value::from("-00:30:00")));
        assert_eq!(row.get("nan_double"), Some(&Value::Null));
        assert_eq!(row.get("inf_double"), Some(&Value::Null));
        assert_eq!(row.get("neg_inf_float"), Some(&Value::Null));

        // Direct checks for additional TimeUnit variants.
        assert_eq!(
            value_ref_to_json(ValueRef::Timestamp(TimeUnit::Second, 0)),
            Value::from("1970-01-01T00:00:00Z")
        );
        assert_eq!(
            value_ref_to_json(ValueRef::Timestamp(TimeUnit::Millisecond, 1_500)),
            Value::from("1970-01-01T00:00:01.500Z")
        );
        assert_eq!(
            value_ref_to_json(ValueRef::Timestamp(TimeUnit::Nanosecond, 1_000_000_123)),
            Value::from("1970-01-01T00:00:01.000000123Z")
        );
        assert_eq!(value_ref_to_json(ValueRef::Float(f32::NAN)), Value::Null);
        // Out-of-range Time64 seconds must fall back instead of wrapping modulo 2^32.
        assert_eq!(
            value_ref_to_json(ValueRef::Time64(TimeUnit::Microsecond, 86_400_000_001)),
            Value::from("Time64(Microsecond, 86400000001)")
        );
        let wrapping_nanos = (1_i64 << 32) * 1_000_000_000;
        assert_eq!(
            value_ref_to_json(ValueRef::Time64(TimeUnit::Nanosecond, wrapping_nanos)),
            Value::from(format!("Time64(Nanosecond, {wrapping_nanos})"))
        );
        assert_eq!(
            value_ref_to_json(ValueRef::Time64(TimeUnit::Nanosecond, i64::MAX)),
            Value::from(format!("Time64(Nanosecond, {})", i64::MAX))
        );
    }

    #[test]
    fn ro_connection_blocks_read_text_and_allows_replace_function() {
        use crate::storage::connection::{open_db_ro, open_db_rw};
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("sandbox.db");
        let secret_file = dir.path().join("secret.txt");
        std::fs::write(&secret_file, "sensitive-content").unwrap();

        {
            let rw = open_db_rw(&db_path).unwrap();
            rw.execute_batch(
                "CREATE TABLE records (record_type VARCHAR); \
                 INSERT INTO records VALUES ('HKQuantityTypeIdentifierStepCount');",
            )
            .unwrap();
        }

        let ro = open_db_ro(&db_path).unwrap();

        // REPLACE() scalar function works end-to-end on read-only connection.
        let rows = run_select_query(
            &ro,
            "SELECT REPLACE(record_type, 'HKQuantityTypeIdentifier', '') AS metric FROM records LIMIT 5",
            10,
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("metric"), Some(&Value::from("StepCount")));

        // Engine-level read-only sandbox rejects read_text() even though it starts with SELECT.
        let escaped_path = secret_file.to_string_lossy().replace('\'', "''");
        let sql = format!("SELECT content FROM read_text('{escaped_path}') LIMIT 1");
        assert!(run_select_query(&ro, &sql, 10).is_err());

        // Engine-level read-only sandbox rejects writes even if someone bypasses validation.
        assert!(ro
            .execute("INSERT INTO records VALUES ('hacked')", [])
            .is_err());
    }

    #[test]
    fn inspect_date_range_orders_fractional_timestamps_chronologically() {
        use crate::storage::schema::init_schema;

        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        // Empty DB produces None date range.
        let empty = fetch_inspect_summary(&conn).unwrap();
        assert_eq!(empty.date_range.start, None);
        assert_eq!(empty.date_range.end, None);

        // Insert whole-second and fractional-second timestamps in the same second.
        // Lexicographically `.500Z` < `Z`, but chronologically `Z` < `.500Z`.
        conn.execute_batch(
            r#"
            INSERT INTO records (
                record_type, value_text, value_num, unit, source_name,
                start_date, end_date, dedupe_key
            ) VALUES
                ('HKQuantityTypeIdentifierHeartRate', '70', 70.0, 'count/min', 'Watch',
                 '2024-03-01T08:00:00Z', '2024-03-01T08:00:00Z', 'k1'),
                ('HKQuantityTypeIdentifierHeartRate', '72', 72.0, 'count/min', 'Watch',
                 '2024-03-01T08:00:00.500Z', '2024-03-01T08:00:00.500Z', 'k2');
            "#,
        )
        .unwrap();

        let summary = fetch_inspect_summary(&conn).unwrap();
        assert_eq!(
            summary.date_range.start.as_deref(),
            Some("2024-03-01T08:00:00Z")
        );
        assert_eq!(
            summary.date_range.end.as_deref(),
            Some("2024-03-01T08:00:00.500Z")
        );

        let stats = fetch_stats_summary(&conn).unwrap();
        assert_eq!(stats.total_records, 2);
        assert!(!stats.recent_activity);
    }
}
