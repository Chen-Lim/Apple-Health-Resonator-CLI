use std::collections::HashSet;

use anyhow::{bail, Result};
use duckdb::Connection;

const SCHEMA_VERSION: &str = "v1.1";

const REQUIRED_TABLES: &[&str] = &["records", "workouts", "ingest_runs"];

pub fn init_schema(conn: &Connection) -> Result<()> {
    // Check any already-existing ahr tables for v1.0 incompatibility before
    // running DDL so legacy DBs fail fast without mutation, while an
    // interrupted partial v1.1 initialization can still create missing tables.
    ensure_existing_tables_compatible_v1_1(conn)?;

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS records (
          record_type VARCHAR NOT NULL,
          value_text VARCHAR,
          value_num DOUBLE,
          unit VARCHAR,
          source_name VARCHAR,
          source_version VARCHAR,
          device VARCHAR,
          creation_date VARCHAR,
          start_date VARCHAR NOT NULL,
          end_date VARCHAR NOT NULL,
          dedupe_key VARCHAR PRIMARY KEY
        );

        CREATE TABLE IF NOT EXISTS workouts (
          workout_type VARCHAR NOT NULL,
          duration DOUBLE,
          duration_unit VARCHAR,
          total_distance DOUBLE,
          total_distance_unit VARCHAR,
          total_energy_burned DOUBLE,
          total_energy_burned_unit VARCHAR,
          source_name VARCHAR,
          creation_date VARCHAR,
          start_date VARCHAR NOT NULL,
          end_date VARCHAR NOT NULL,
          dedupe_key VARCHAR PRIMARY KEY
        );

        CREATE TABLE IF NOT EXISTS ingest_runs (
          started_at VARCHAR NOT NULL,
          finished_at VARCHAR,
          input_path VARCHAR NOT NULL,
          records_inserted BIGINT,
          workouts_inserted BIGINT,
          records_skipped BIGINT,
          errors_count BIGINT,
          schema_version VARCHAR NOT NULL,
          bundle_fingerprint VARCHAR
        );

        CREATE TABLE IF NOT EXISTS records_staging (
          record_type VARCHAR,
          value_text VARCHAR,
          value_num DOUBLE,
          unit VARCHAR,
          source_name VARCHAR,
          source_version VARCHAR,
          device VARCHAR,
          creation_date VARCHAR,
          start_date VARCHAR,
          end_date VARCHAR,
          dedupe_key VARCHAR
        );

        CREATE TABLE IF NOT EXISTS workouts_staging (
          workout_type VARCHAR,
          duration DOUBLE,
          duration_unit VARCHAR,
          total_distance DOUBLE,
          total_distance_unit VARCHAR,
          total_energy_burned DOUBLE,
          total_energy_burned_unit VARCHAR,
          source_name VARCHAR,
          creation_date VARCHAR,
          start_date VARCHAR,
          end_date VARCHAR,
          dedupe_key VARCHAR
        );

        CREATE INDEX IF NOT EXISTS idx_records_type_date ON records(record_type, start_date);
        CREATE INDEX IF NOT EXISTS idx_records_source_date ON records(source_name, start_date);
        CREATE INDEX IF NOT EXISTS idx_records_type_source_end ON records(record_type, source_name, end_date);
        CREATE INDEX IF NOT EXISTS idx_workouts_type_date ON workouts(workout_type, start_date);
        CREATE INDEX IF NOT EXISTS idx_workouts_type_source_end ON workouts(workout_type, source_name, end_date);
        "#,
    )?;
    ensure_schema_v1_1(conn)?;
    Ok(())
}

/// Validate that the connected DuckDB database conforms to schema `v1.1`.
///
/// Rejects uninitialized databases and legacy `v1.0` databases (or databases
/// with mismatched recorded `ingest_runs.schema_version`) with an actionable
/// rebuild message before queries or `Appender` writes fail with obscure
/// column-mismatch errors.
pub fn ensure_schema_v1_1(conn: &Connection) -> Result<()> {
    let tables = list_main_tables(conn)?;
    let missing_tables: Vec<&str> = REQUIRED_TABLES
        .iter()
        .copied()
        .filter(|table| !tables.contains(*table))
        .collect();
    if !missing_tables.is_empty() {
        bail!(
            "database is not initialized with ahr schema {SCHEMA_VERSION} (missing tables: {}): please run `ahr ingest` first",
            missing_tables.join(", ")
        );
    }

    ensure_existing_tables_compatible_v1_1_with_tables(conn, &tables)
}

fn ensure_existing_tables_compatible_v1_1(conn: &Connection) -> Result<()> {
    let tables = list_main_tables(conn)?;
    ensure_existing_tables_compatible_v1_1_with_tables(conn, &tables)
}

fn ensure_existing_tables_compatible_v1_1_with_tables(
    conn: &Connection,
    tables: &HashSet<String>,
) -> Result<()> {
    let ingest_runs_cols = if tables.contains("ingest_runs") {
        Some(list_table_columns(conn, "ingest_runs")?)
    } else {
        None
    };

    let workouts_ok = if tables.contains("workouts") {
        let cols = list_table_columns(conn, "workouts")?;
        cols.contains("total_distance_unit") && cols.contains("total_energy_burned_unit")
    } else {
        true
    };
    let workouts_staging_ok = if tables.contains("workouts_staging") {
        let cols = list_table_columns(conn, "workouts_staging")?;
        cols.contains("total_distance_unit") && cols.contains("total_energy_burned_unit")
    } else {
        true
    };
    let ingest_runs_ok = ingest_runs_cols
        .as_ref()
        .is_none_or(|cols| cols.contains("bundle_fingerprint"));

    if !(workouts_ok && workouts_staging_ok && ingest_runs_ok) {
        let detected = match ingest_runs_cols.as_ref() {
            Some(cols) => detect_recorded_schema_version(conn, cols)?,
            None => None,
        }
        .unwrap_or_else(|| "v1.0".to_string());
        bail!(
            "incompatible database schema (found {detected}, expected {SCHEMA_VERSION}): please remove the database file and re-ingest"
        );
    }

    if let Some(cols) = ingest_runs_cols.as_ref() {
        if cols.contains("schema_version") {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT schema_version FROM ingest_runs \
                 WHERE schema_version IS NOT NULL AND schema_version != ?1 \
                 ORDER BY schema_version LIMIT 1",
            )?;
            let mut rows = stmt.query([SCHEMA_VERSION])?;
            if let Some(row) = rows.next()? {
                let found: String = row.get(0)?;
                bail!(
                    "incompatible database schema (found {found}, expected {SCHEMA_VERSION}): please remove the database file and re-ingest"
                );
            }
        }
    }

    Ok(())
}

pub fn schema_version() -> &'static str {
    SCHEMA_VERSION
}

fn list_main_tables(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn
        .prepare("SELECT table_name FROM information_schema.tables WHERE table_schema = 'main'")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut tables = HashSet::new();
    for row in rows {
        tables.insert(row?);
    }
    Ok(tables)
}

fn list_table_columns(conn: &Connection, table_name: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT column_name FROM information_schema.columns \
         WHERE table_schema = 'main' AND table_name = ?1",
    )?;
    let rows = stmt.query_map([table_name], |row| row.get::<_, String>(0))?;
    let mut cols = HashSet::new();
    for row in rows {
        cols.insert(row?);
    }
    Ok(cols)
}

fn detect_recorded_schema_version(
    conn: &Connection,
    ingest_runs_cols: &HashSet<String>,
) -> Result<Option<String>> {
    if !ingest_runs_cols.contains("schema_version") {
        return Ok(None);
    }
    let mut stmt =
        conn.prepare("SELECT schema_version FROM ingest_runs ORDER BY started_at DESC LIMIT 1")?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        let version: Option<String> = row.get(0)?;
        return Ok(version);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_legacy_v1_0_db(conn: &Connection) {
        conn.execute_batch(
            r#"
            CREATE TABLE records (
              record_type VARCHAR NOT NULL,
              value_text VARCHAR,
              value_num DOUBLE,
              unit VARCHAR,
              source_name VARCHAR,
              source_version VARCHAR,
              device VARCHAR,
              creation_date VARCHAR,
              start_date VARCHAR NOT NULL,
              end_date VARCHAR NOT NULL,
              dedupe_key VARCHAR PRIMARY KEY
            );
            CREATE TABLE workouts (
              workout_type VARCHAR NOT NULL,
              duration DOUBLE,
              duration_unit VARCHAR,
              total_distance DOUBLE,
              total_energy_burned DOUBLE,
              source_name VARCHAR,
              creation_date VARCHAR,
              start_date VARCHAR NOT NULL,
              end_date VARCHAR NOT NULL,
              dedupe_key VARCHAR PRIMARY KEY
            );
            CREATE TABLE ingest_runs (
              started_at VARCHAR NOT NULL,
              finished_at VARCHAR,
              input_path VARCHAR NOT NULL,
              records_inserted BIGINT,
              workouts_inserted BIGINT,
              records_skipped BIGINT,
              errors_count BIGINT,
              schema_version VARCHAR NOT NULL
            );
            CREATE TABLE records_staging (
              record_type VARCHAR,
              value_text VARCHAR,
              value_num DOUBLE,
              unit VARCHAR,
              source_name VARCHAR,
              source_version VARCHAR,
              device VARCHAR,
              creation_date VARCHAR,
              start_date VARCHAR,
              end_date VARCHAR,
              dedupe_key VARCHAR
            );
            CREATE TABLE workouts_staging (
              workout_type VARCHAR,
              duration DOUBLE,
              duration_unit VARCHAR,
              total_distance DOUBLE,
              total_energy_burned DOUBLE,
              source_name VARCHAR,
              creation_date VARCHAR,
              start_date VARCHAR,
              end_date VARCHAR,
              dedupe_key VARCHAR
            );
            "#,
        )
        .unwrap();
    }

    #[test]
    fn init_schema_creates_v1_1_tables_columns_and_indexes() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        assert_eq!(schema_version(), "v1.1");

        // Re-running init_schema on a valid v1.1 DB is idempotent.
        init_schema(&conn).unwrap();
        ensure_schema_v1_1(&conn).unwrap();

        let workouts_cols = list_table_columns(&conn, "workouts").unwrap();
        assert!(workouts_cols.contains("total_distance_unit"));
        assert!(workouts_cols.contains("total_energy_burned_unit"));

        let workouts_staging_cols = list_table_columns(&conn, "workouts_staging").unwrap();
        assert!(workouts_staging_cols.contains("total_distance_unit"));
        assert!(workouts_staging_cols.contains("total_energy_burned_unit"));

        let ingest_runs_cols = list_table_columns(&conn, "ingest_runs").unwrap();
        assert!(ingest_runs_cols.contains("bundle_fingerprint"));

        let idx_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM duckdb_indexes() \
                 WHERE index_name IN ('idx_records_type_source_end', 'idx_workouts_type_source_end')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(idx_count, 2);
    }

    #[test]
    fn rejects_legacy_v1_0_database_on_init_and_read() {
        let conn = Connection::open_in_memory().unwrap();
        create_legacy_v1_0_db(&conn);

        // Even with 0 rows in ingest_runs, missing v1.1 columns trigger v1.0 rejection.
        let err = ensure_schema_v1_1(&conn).unwrap_err();
        assert!(
            err.to_string()
                .contains("incompatible database schema (found v1.0, expected v1.1)"),
            "unexpected error: {err}"
        );

        let init_err = init_schema(&conn).unwrap_err();
        assert!(
            init_err
                .to_string()
                .contains("incompatible database schema (found v1.0, expected v1.1)"),
            "unexpected init error: {init_err}"
        );
    }

    #[test]
    fn rejects_mismatched_schema_version_row_in_ingest_runs() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO ingest_runs (started_at, input_path, schema_version) VALUES ('2026-01-01T00:00:00Z', 'export.xml', 'v1.0')",
            [],
        )
        .unwrap();

        let err = ensure_schema_v1_1(&conn).unwrap_err();
        assert!(
            err.to_string()
                .contains("incompatible database schema (found v1.0, expected v1.1)"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_uninitialized_database() {
        let conn = Connection::open_in_memory().unwrap();
        let err = ensure_schema_v1_1(&conn).unwrap_err();
        assert!(
            err.to_string()
                .contains("not initialized with ahr schema v1.1"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn init_schema_recovers_from_partial_initialization() {
        let conn = Connection::open_in_memory().unwrap();
        // Simulate an interrupted first init that only created `records`.
        conn.execute_batch(
            "CREATE TABLE records (
                record_type VARCHAR NOT NULL,
                value_text VARCHAR,
                value_num DOUBLE,
                unit VARCHAR,
                source_name VARCHAR,
                source_version VARCHAR,
                device VARCHAR,
                creation_date VARCHAR,
                start_date VARCHAR NOT NULL,
                end_date VARCHAR NOT NULL,
                dedupe_key VARCHAR PRIMARY KEY
            );",
        )
        .unwrap();

        // Read commands reject the partial DB and advise running ingest.
        assert!(ensure_schema_v1_1(&conn).is_err());

        // Re-running init_schema completes the missing v1.1 tables & indexes.
        init_schema(&conn).unwrap();
        ensure_schema_v1_1(&conn).unwrap();
    }

    #[test]
    fn init_schema_rejects_partial_legacy_v1_0_database_without_mutating() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE workouts (
                workout_type VARCHAR NOT NULL,
                duration DOUBLE,
                duration_unit VARCHAR,
                total_distance DOUBLE,
                total_energy_burned DOUBLE,
                source_name VARCHAR,
                creation_date VARCHAR,
                start_date VARCHAR NOT NULL,
                end_date VARCHAR NOT NULL,
                dedupe_key VARCHAR PRIMARY KEY
            );",
        )
        .unwrap();

        let err = init_schema(&conn).unwrap_err();
        assert!(
            err.to_string()
                .contains("incompatible database schema (found v1.0, expected v1.1)"),
            "unexpected error: {err}"
        );
        // Must not have created other tables after rejecting legacy v1.0 workouts.
        let tables = list_main_tables(&conn).unwrap();
        assert!(!tables.contains("records"));
        assert!(!tables.contains("ingest_runs"));
    }
}
