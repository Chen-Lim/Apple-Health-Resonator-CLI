use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Result};
use chrono::{Duration, Utc};
use duckdb::types::ValueRef;
use duckdb::Connection;
use serde_json::{Map, Value};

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
        SELECT MIN(start_date), MAX(end_date)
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
            EXISTS(SELECT 1 FROM records WHERE start_date >= ?)
         OR EXISTS(SELECT 1 FROM workouts WHERE start_date >= ?)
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
    let column_names: Vec<String> = match rows.as_ref() {
        Some(s) => s
            .column_names()
            .into_iter()
            .map(|name| name.to_string())
            .collect(),
        None => Vec::new(),
    };

    let mut results = Vec::new();
    while let Some(row) = rows.next()? {
        if results.len() >= limit {
            break;
        }
        let mut object = BTreeMap::new();
        for (idx, name) in column_names.iter().enumerate() {
            let value = value_ref_to_json(row.get_ref(idx)?);
            object.insert(name.clone(), value);
        }
        results.push(object.into_iter().collect());
    }
    Ok(results)
}

fn value_ref_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Boolean(v) => Value::from(v),
        ValueRef::TinyInt(v) => Value::from(v as i64),
        ValueRef::SmallInt(v) => Value::from(v as i64),
        ValueRef::Int(v) => Value::from(v as i64),
        ValueRef::BigInt(v) => Value::from(v),
        ValueRef::HugeInt(v) => Value::from(v.to_string()),
        ValueRef::UTinyInt(v) => Value::from(v as u64),
        ValueRef::USmallInt(v) => Value::from(v as u64),
        ValueRef::UInt(v) => Value::from(v as u64),
        ValueRef::UBigInt(v) => Value::from(v),
        ValueRef::Float(v) => Value::from(v as f64),
        ValueRef::Double(v) => Value::from(v),
        ValueRef::Text(bytes) => Value::from(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::from(hex::encode(bytes)),
        other => Value::from(format!("{:?}", other)),
    }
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

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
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

        // Line comment: -- ... \n
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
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
        if (b == b'E' || b == b'e')
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'\''
            && (i == 0 || !is_ident_char(bytes[i - 1]))
        {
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
        // But a forbidden keyword purely inside a comment must not falsely trigger.
        validate_select_sql("SELECT 1 -- INSERT not real").unwrap();
        validate_select_sql("SELECT 1 /* DELETE comment */").unwrap();
    }

    #[test]
    fn allows_forbidden_word_inside_string_literal_and_utf8() {
        validate_select_sql("SELECT 'INSERT into thing' AS s").unwrap();
        validate_select_sql("SELECT '我的 iPhone' AS 设备 FROM records").unwrap();
    }
}
