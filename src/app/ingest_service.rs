use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Utc};
use duckdb::params;
use indicatif::{ProgressBar, ProgressStyle};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::domain::{
    IngestConfig, IngestRun, ParsedEntity, RawRecord, RawWorkout, Record, Workout,
};
use crate::infra::time::now_utc_rfc3339;
use crate::parser::csv_reader::open_csv_stream;
use crate::parser::extractor::{extract, ExtractedRaw};
use crate::parser::file_names::type_id_from_csv_filename;
use crate::parser::input::{open_input, InputSource};
use crate::parser::normalizer::normalize;
use crate::parser::xml_reader::XmlStream;
use crate::storage::connection::open_db_rw;
use crate::storage::schema::{init_schema, schema_version};
use crate::storage::writer::BatchWriter;

const WATERMARK_LOOKBACK_DAYS: i64 = 7;

#[derive(Debug, Clone)]
pub struct IngestReport {
    pub records_inserted: i64,
    pub workouts_inserted: i64,
    pub records_skipped: i64,
    pub errors_count: i64,
    pub error_log_path: Option<String>,
    pub error_log_warning: Option<String>,
    pub error_log_suppressed: bool,
    pub elapsed_ms: u128,
    /// CSV-only: number of CSV files seen.
    pub files_processed: usize,
    /// CSV-only: number of rows skipped because their `end_date` is strictly
    /// older than the 7-day lookback cutoff for their `(type, source_name)`.
    pub rows_skipped_by_watermark: i64,
    /// CSV-only: true if we short-circuited because this archive (by filename)
    /// matched a previously successful ingest run.
    pub archive_already_ingested: bool,
}

#[derive(Debug)]
struct IngestReadReport {
    records_inserted: i64,
    workouts_inserted: i64,
    records_skipped: i64,
    errors_count: i64,
    error_log_path: Option<String>,
    error_log_warning: Option<String>,
    error_log_suppressed: bool,
    files_processed: usize,
    rows_skipped_by_watermark: i64,
}

#[derive(Debug, Serialize)]
struct IngestErrorLogEntry {
    ts: String,
    entity_kind: &'static str,
    field_hint: IngestErrorFieldHint,
    error: String,
}

#[derive(Debug, Serialize)]
struct IngestErrorFieldHint {
    record_type: Option<String>,
    source_name: Option<String>,
    start_date_raw: Option<String>,
}

enum ErrorLogState {
    Pending(PathBuf),
    Active(BufWriter<File>),
    Disabled,
    Suppressed,
}

struct IngestErrorLogger {
    state: ErrorLogState,
    path: Option<PathBuf>,
    warning: Option<String>,
    suppressed: bool,
}

pub fn run_ingest(config: IngestConfig) -> Result<IngestReport> {
    let started_at = now_utc_rfc3339();
    let timer = Instant::now();
    let mut input = open_input(&config.input_path)?;
    let mut conn = open_db_rw(&config.db_path)?;
    init_schema(&conn)?;

    let bundle_fingerprint = match &mut input {
        InputSource::CsvZip {
            archive,
            entry_indices,
        } => Some(fingerprint_csv_zip(archive, entry_indices)?),
        InputSource::CsvDir { csv_files } => Some(fingerprint_csv_dir(csv_files)?),
        InputSource::Xml(_) | InputSource::Zip { .. } => None,
    };

    if let Some(ref fp) = bundle_fingerprint {
        if !config.force && bundle_already_ingested(&conn, fp)? {
            return Ok(IngestReport {
                records_inserted: 0,
                workouts_inserted: 0,
                records_skipped: 0,
                errors_count: 0,
                error_log_path: None,
                error_log_warning: None,
                error_log_suppressed: false,
                elapsed_ms: timer.elapsed().as_millis(),
                files_processed: 0,
                rows_skipped_by_watermark: 0,
                archive_already_ingested: true,
            });
        }
    }

    let progress = if config.quiet {
        None
    } else {
        let progress = ProgressBar::new_spinner();
        progress.set_style(
            ProgressStyle::with_template("{spinner} processed={pos} errors={msg}")?
                .tick_chars("/|\\- "),
        );
        progress.enable_steady_tick(std::time::Duration::from_millis(100));
        Some(progress)
    };

    let tx_outcome = {
        let mut tx = TxGuard::begin(&mut conn)?;
        let ingest_result = match input {
            InputSource::Xml(reader) => run_ingest_reader(
                reader,
                tx.conn_mut(),
                config.batch_size,
                config.quiet,
                progress.as_ref(),
                &config.db_path,
                config.error_log_path.as_deref(),
            )?,
            InputSource::Zip {
                mut archive,
                entry_index,
            } => {
                let entry = archive
                    .by_index(entry_index)
                    .map_err(anyhow::Error::from)
                    .context("failed to open matched Apple Health export xml entry from zip")?;
                let reader = BufReader::new(entry);
                run_ingest_reader(
                    reader,
                    tx.conn_mut(),
                    config.batch_size,
                    config.quiet,
                    progress.as_ref(),
                    &config.db_path,
                    config.error_log_path.as_deref(),
                )?
            }
            InputSource::CsvZip {
                archive,
                entry_indices,
            } => run_ingest_csv_zip(
                archive,
                entry_indices,
                tx.conn_mut(),
                config.batch_size,
                config.force,
                config.quiet,
                progress.as_ref(),
                &config.db_path,
                config.error_log_path.as_deref(),
            )?,
            InputSource::CsvDir { csv_files } => run_ingest_csv_dir(
                csv_files,
                tx.conn_mut(),
                config.batch_size,
                config.force,
                config.quiet,
                progress.as_ref(),
                &config.db_path,
                config.error_log_path.as_deref(),
            )?,
        };

        let finished_at = now_utc_rfc3339();
        let run = IngestRun {
            started_at,
            finished_at: Some(finished_at),
            input_path: config.input_path.display().to_string(),
            records_inserted: ingest_result.records_inserted,
            workouts_inserted: ingest_result.workouts_inserted,
            records_skipped: ingest_result.records_skipped,
            errors_count: ingest_result.errors_count,
            schema_version: schema_version().to_string(),
            bundle_fingerprint,
        };
        tx.conn_mut().execute(
            r#"
            INSERT INTO ingest_runs (
                started_at, finished_at, input_path, records_inserted,
                workouts_inserted, records_skipped, errors_count, schema_version,
                bundle_fingerprint
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            "#,
            params![
                run.started_at,
                run.finished_at,
                run.input_path,
                run.records_inserted,
                run.workouts_inserted,
                run.records_skipped,
                run.errors_count,
                run.schema_version,
                run.bundle_fingerprint,
            ],
        )?;

        tx.commit()?;
        ingest_result
    };

    if let Some(progress) = progress {
        progress.finish_with_message(format!("errors={}", tx_outcome.errors_count));
    }

    Ok(IngestReport {
        records_inserted: tx_outcome.records_inserted,
        workouts_inserted: tx_outcome.workouts_inserted,
        records_skipped: tx_outcome.records_skipped,
        errors_count: tx_outcome.errors_count,
        error_log_path: tx_outcome.error_log_path,
        error_log_warning: tx_outcome.error_log_warning,
        error_log_suppressed: tx_outcome.error_log_suppressed,
        elapsed_ms: timer.elapsed().as_millis(),
        files_processed: tx_outcome.files_processed,
        rows_skipped_by_watermark: tx_outcome.rows_skipped_by_watermark,
        archive_already_ingested: false,
    })
}

struct TxGuard<'a> {
    conn: &'a mut duckdb::Connection,
    committed: bool,
}

impl<'a> TxGuard<'a> {
    fn begin(conn: &'a mut duckdb::Connection) -> Result<Self> {
        conn.execute_batch("BEGIN TRANSACTION")
            .context("failed to begin ingest transaction")?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    fn conn_mut(&mut self) -> &mut duckdb::Connection {
        self.conn
    }

    fn commit(mut self) -> Result<()> {
        self.conn
            .execute_batch("COMMIT")
            .context("failed to commit ingest transaction")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ingest_reader<R: BufRead>(
    reader: R,
    conn: &mut duckdb::Connection,
    batch_size: usize,
    quiet: bool,
    progress: Option<&ProgressBar>,
    db_path: &Path,
    error_log_path: Option<&Path>,
) -> Result<IngestReadReport> {
    let mut stream = XmlStream::new(reader);
    let mut writer = BatchWriter::new(conn, batch_size)?;
    let mut errors_count = 0_i64;
    let mut processed = 0_u64;
    let mut error_logger = IngestErrorLogger::new(db_path, error_log_path);

    while let Some(entity) = stream.next_entity()? {
        processed += 1;
        match extract(entity) {
            ExtractedRaw::Record(raw) => match normalize(ExtractedRaw::Record(raw.clone())) {
                Ok(ParsedEntity::Record(record)) => writer.write_record(&record)?,
                Ok(ParsedEntity::Workout(_)) => unreachable!(),
                Err(error) => {
                    errors_count += 1;
                    if !quiet {
                        tracing::warn!(%error, "record skipped during ingest");
                    }
                    error_logger.log_record_error(&raw, &error.to_string());
                }
            },
            ExtractedRaw::Workout(raw) => match normalize(ExtractedRaw::Workout(raw.clone())) {
                Ok(ParsedEntity::Workout(workout)) => writer.write_workout(&workout)?,
                Ok(ParsedEntity::Record(_)) => unreachable!(),
                Err(error) => {
                    errors_count += 1;
                    if !quiet {
                        tracing::warn!(%error, "workout skipped during ingest");
                    }
                    error_logger.log_workout_error(&raw, &error.to_string());
                }
            },
        }

        if let Some(progress) = progress {
            progress.set_position(processed);
            progress.set_message(errors_count.to_string());
        }
    }

    writer.flush()?;
    error_logger.finish();

    Ok(IngestReadReport {
        records_inserted: writer.records_inserted(),
        workouts_inserted: writer.workouts_inserted(),
        records_skipped: writer.records_skipped(),
        errors_count,
        error_log_path: error_logger.path_string(),
        error_log_warning: error_logger.warning,
        error_log_suppressed: error_logger.suppressed,
        files_processed: 0,
        rows_skipped_by_watermark: 0,
    })
}

fn fingerprint_csv_zip(
    archive: &mut zip::ZipArchive<File>,
    entry_indices: &[usize],
) -> Result<String> {
    let mut entries: Vec<(String, u64, u32)> = Vec::with_capacity(entry_indices.len());
    for &idx in entry_indices {
        let entry = archive
            .by_index_raw(idx)
            .map_err(anyhow::Error::from)
            .context("failed to read zip entry metadata for bundle fingerprint")?;
        let name = match std::str::from_utf8(entry.name_raw()) {
            Ok(s) => s.to_string(),
            Err(_) => entry.name().to_string(),
        };
        if type_id_from_csv_filename(&name).is_none() {
            continue;
        }
        entries.push((name, entry.size(), entry.crc32()));
    }
    entries.sort();

    let mut hasher = Sha256::new();
    hasher.update(b"csv_zip:v1\0");
    for (name, size, crc32) in entries {
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update(size.to_le_bytes());
        hasher.update(crc32.to_le_bytes());
    }
    Ok(hex::encode(hasher.finalize()))
}

fn fingerprint_csv_dir(csv_files: &[PathBuf]) -> Result<String> {
    let mut entries: Vec<(String, &Path)> = Vec::with_capacity(csv_files.len());
    for path in csv_files {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("invalid csv file name"))?
            .to_string();
        if type_id_from_csv_filename(&name).is_none() {
            continue;
        }
        entries.push((name, path.as_path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(b"csv_dir:v1\0");
    let mut buf = [0u8; 64 * 1024];
    for (name, path) in entries {
        let mut file = File::open(path)
            .with_context(|| format!("failed to open {} for fingerprinting", path.display()))?;
        let mut file_hasher = Sha256::new();
        let mut file_len = 0_u64;
        loop {
            let n = file
                .read(&mut buf)
                .with_context(|| format!("failed to read {} for fingerprinting", path.display()))?;
            if n == 0 {
                break;
            }
            file_len += n as u64;
            file_hasher.update(&buf[..n]);
        }
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update(file_len.to_le_bytes());
        hasher.update(file_hasher.finalize());
    }
    Ok(hex::encode(hasher.finalize()))
}

fn bundle_already_ingested(conn: &duckdb::Connection, fingerprint: &str) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(\
            SELECT 1 FROM ingest_runs \
            WHERE bundle_fingerprint = ?1 \
              AND finished_at IS NOT NULL \
              AND (records_inserted > 0 OR workouts_inserted > 0 OR errors_count = 0)\
        )",
        params![fingerprint],
        |row| row.get(0),
    )?;
    Ok(exists)
}

type WatermarkMap = HashMap<String, HashMap<Option<String>, DateTime<Utc>>>;

struct WatermarkSnapshot {
    records: WatermarkMap,
    workouts: WatermarkMap,
}

impl WatermarkSnapshot {
    fn empty() -> Self {
        Self {
            records: HashMap::new(),
            workouts: HashMap::new(),
        }
    }

    fn load(conn: &duckdb::Connection) -> Result<Self> {
        let lookback = Duration::days(WATERMARK_LOOKBACK_DAYS);
        let records = load_cutoff_map(
            conn,
            "SELECT record_type, source_name, \
             COALESCE(arg_max(end_date, TRY_CAST(end_date AS TIMESTAMPTZ)), MAX(end_date)) \
             FROM records GROUP BY record_type, source_name",
            lookback,
        )?;
        let workouts = load_cutoff_map(
            conn,
            "SELECT workout_type, source_name, \
             COALESCE(arg_max(end_date, TRY_CAST(end_date AS TIMESTAMPTZ)), MAX(end_date)) \
             FROM workouts GROUP BY workout_type, source_name",
            lookback,
        )?;
        Ok(Self { records, workouts })
    }

    fn should_skip_record(&self, record: &Record) -> bool {
        let Some(cutoff) = self
            .records
            .get(&record.record_type)
            .and_then(|by_source| by_source.get(&record.source_name))
        else {
            return false;
        };
        is_strictly_before_cutoff(&record.end_date, *cutoff)
    }

    fn should_skip_workout(&self, workout: &Workout) -> bool {
        let Some(cutoff) = self
            .workouts
            .get(&workout.workout_type)
            .and_then(|by_source| by_source.get(&workout.source_name))
        else {
            return false;
        };
        is_strictly_before_cutoff(&workout.end_date, *cutoff)
    }
}

fn load_cutoff_map(
    conn: &duckdb::Connection,
    sql: &str,
    lookback: Duration,
) -> Result<WatermarkMap> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    let mut map: WatermarkMap = HashMap::new();
    while let Some(row) = rows.next()? {
        let entity_type: String = row.get(0)?;
        let source_name: Option<String> = row.get(1)?;
        let max_end: Option<String> = row.get(2)?;
        if let Some(max_end_str) = max_end {
            if let Ok(dt) = DateTime::parse_from_rfc3339(&max_end_str) {
                let cutoff = dt.with_timezone(&Utc) - lookback;
                map.entry(entity_type)
                    .or_default()
                    .insert(source_name, cutoff);
            }
        }
    }
    Ok(map)
}

fn is_strictly_before_cutoff(end_date: &str, cutoff: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(end_date)
        .map(|dt| dt.with_timezone(&Utc) < cutoff)
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
fn run_ingest_csv_zip(
    mut archive: zip::ZipArchive<File>,
    entry_indices: Vec<usize>,
    conn: &mut duckdb::Connection,
    batch_size: usize,
    force: bool,
    quiet: bool,
    progress: Option<&ProgressBar>,
    db_path: &Path,
    error_log_path: Option<&Path>,
) -> Result<IngestReadReport> {
    let mut errors_count = 0_i64;
    let mut processed = 0_u64;
    let mut rows_skipped_by_watermark = 0_i64;
    let mut files_processed = 0_usize;
    let mut error_logger = IngestErrorLogger::new(db_path, error_log_path);
    let watermarks = if force {
        WatermarkSnapshot::empty()
    } else {
        WatermarkSnapshot::load(conn)?
    };
    let mut writer = BatchWriter::new(conn, batch_size)?;

    for idx in entry_indices {
        let entry = archive
            .by_index(idx)
            .map_err(anyhow::Error::from)
            .context("failed to open csv entry from zip")?;
        let name = match std::str::from_utf8(entry.name_raw()) {
            Ok(s) => s.to_string(),
            Err(_) => entry.name().to_string(),
        };
        let Some(type_id) = type_id_from_csv_filename(&name) else {
            continue;
        };
        files_processed += 1;
        process_csv_stream(
            BufReader::new(entry),
            &type_id,
            &mut writer,
            &watermarks,
            &mut error_logger,
            quiet,
            progress,
            &mut processed,
            &mut errors_count,
            &mut rows_skipped_by_watermark,
        )
        .with_context(|| format!("failed to ingest csv entry {name}"))?;
    }

    writer.flush()?;
    error_logger.finish();

    Ok(IngestReadReport {
        records_inserted: writer.records_inserted(),
        workouts_inserted: writer.workouts_inserted(),
        records_skipped: writer.records_skipped(),
        errors_count,
        error_log_path: error_logger.path_string(),
        error_log_warning: error_logger.warning,
        error_log_suppressed: error_logger.suppressed,
        files_processed,
        rows_skipped_by_watermark,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_ingest_csv_dir(
    csv_files: Vec<PathBuf>,
    conn: &mut duckdb::Connection,
    batch_size: usize,
    force: bool,
    quiet: bool,
    progress: Option<&ProgressBar>,
    db_path: &Path,
    error_log_path: Option<&Path>,
) -> Result<IngestReadReport> {
    let mut errors_count = 0_i64;
    let mut processed = 0_u64;
    let mut rows_skipped_by_watermark = 0_i64;
    let mut files_processed = 0_usize;
    let mut error_logger = IngestErrorLogger::new(db_path, error_log_path);
    let watermarks = if force {
        WatermarkSnapshot::empty()
    } else {
        WatermarkSnapshot::load(conn)?
    };
    let mut writer = BatchWriter::new(conn, batch_size)?;

    for path in csv_files {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("invalid csv file name"))?
            .to_string();
        let Some(type_id) = type_id_from_csv_filename(&name) else {
            continue;
        };
        files_processed += 1;
        let file =
            File::open(&path).with_context(|| format!("failed to open {}", path.display()))?;
        process_csv_stream(
            BufReader::new(file),
            &type_id,
            &mut writer,
            &watermarks,
            &mut error_logger,
            quiet,
            progress,
            &mut processed,
            &mut errors_count,
            &mut rows_skipped_by_watermark,
        )?;
    }

    writer.flush()?;
    error_logger.finish();

    Ok(IngestReadReport {
        records_inserted: writer.records_inserted(),
        workouts_inserted: writer.workouts_inserted(),
        records_skipped: writer.records_skipped(),
        errors_count,
        error_log_path: error_logger.path_string(),
        error_log_warning: error_logger.warning,
        error_log_suppressed: error_logger.suppressed,
        files_processed,
        rows_skipped_by_watermark,
    })
}

#[allow(clippy::too_many_arguments)]
fn process_csv_stream<R: BufRead>(
    reader: R,
    type_id: &str,
    writer: &mut BatchWriter<'_>,
    watermarks: &WatermarkSnapshot,
    error_logger: &mut IngestErrorLogger,
    quiet: bool,
    progress: Option<&ProgressBar>,
    processed: &mut u64,
    errors_count: &mut i64,
    rows_skipped_by_watermark: &mut i64,
) -> Result<()> {
    let mut stream = open_csv_stream(reader, type_id)?;
    while let Some(entity) = stream.next_entity()? {
        *processed += 1;
        match extract(entity) {
            ExtractedRaw::Record(raw) => match normalize(ExtractedRaw::Record(raw.clone())) {
                Ok(ParsedEntity::Record(record)) => {
                    if watermarks.should_skip_record(&record) {
                        *rows_skipped_by_watermark += 1;
                    } else {
                        writer.write_record(&record)?;
                    }
                }
                Ok(ParsedEntity::Workout(_)) => unreachable!(),
                Err(error) => {
                    *errors_count += 1;
                    if !quiet {
                        tracing::warn!(%error, "record skipped during ingest");
                    }
                    error_logger.log_record_error(&raw, &error.to_string());
                }
            },
            ExtractedRaw::Workout(raw) => match normalize(ExtractedRaw::Workout(raw.clone())) {
                Ok(ParsedEntity::Workout(workout)) => {
                    if watermarks.should_skip_workout(&workout) {
                        *rows_skipped_by_watermark += 1;
                    } else {
                        writer.write_workout(&workout)?;
                    }
                }
                Ok(ParsedEntity::Record(_)) => unreachable!(),
                Err(error) => {
                    *errors_count += 1;
                    if !quiet {
                        tracing::warn!(%error, "workout skipped during ingest");
                    }
                    error_logger.log_workout_error(&raw, &error.to_string());
                }
            },
        }

        if let Some(progress) = progress {
            progress.set_position(*processed);
            progress.set_message(errors_count.to_string());
        }
    }
    Ok(())
}

impl IngestErrorLogger {
    fn new(db_path: &Path, requested_path: Option<&Path>) -> Self {
        #[cfg(unix)]
        if requested_path == Some(Path::new("/dev/null")) {
            return Self {
                state: ErrorLogState::Suppressed,
                path: None,
                warning: None,
                suppressed: true,
            };
        }

        let path = resolve_error_log_path(db_path, requested_path);
        Self {
            state: ErrorLogState::Pending(path),
            path: None,
            warning: None,
            suppressed: false,
        }
    }

    fn log_record_error(&mut self, raw: &RawRecord, error: &str) {
        let entry = IngestErrorLogEntry {
            ts: now_utc_rfc3339(),
            entity_kind: "record",
            field_hint: IngestErrorFieldHint {
                record_type: raw.record_type.clone(),
                source_name: raw.source_name.clone(),
                start_date_raw: raw.start_date.clone(),
            },
            error: error.to_string(),
        };
        self.write_entry(entry);
    }

    fn log_workout_error(&mut self, raw: &RawWorkout, error: &str) {
        let entry = IngestErrorLogEntry {
            ts: now_utc_rfc3339(),
            entity_kind: "workout",
            field_hint: IngestErrorFieldHint {
                record_type: raw.workout_type.clone(),
                source_name: raw.source_name.clone(),
                start_date_raw: raw.start_date.clone(),
            },
            error: error.to_string(),
        };
        self.write_entry(entry);
    }

    fn write_entry(&mut self, entry: IngestErrorLogEntry) {
        if matches!(self.state, ErrorLogState::Pending(_)) {
            if let ErrorLogState::Pending(path) =
                std::mem::replace(&mut self.state, ErrorLogState::Disabled)
            {
                match open_error_log_file(&path) {
                    Ok(file) => {
                        self.path = Some(path);
                        self.state = ErrorLogState::Active(BufWriter::new(file));
                    }
                    Err(error) => {
                        self.warning = Some(format!(
                            "failed to initialize ingest error log at {}: {error}",
                            path.display()
                        ));
                        self.path = None;
                        self.state = ErrorLogState::Disabled;
                        return;
                    }
                }
            }
        }

        if let ErrorLogState::Active(writer) = &mut self.state {
            let result = serde_json::to_writer(&mut *writer, &entry)
                .map_err(anyhow::Error::from)
                .and_then(|_| writer.write_all(b"\n").map_err(anyhow::Error::from));
            if let Err(error) = result {
                self.warning = Some(self.write_failure_message(&error));
                self.path = None;
                self.state = ErrorLogState::Disabled;
            }
        }
    }

    fn finish(&mut self) {
        if let ErrorLogState::Active(writer) = &mut self.state {
            if let Err(error) = writer.flush() {
                self.warning = Some(self.flush_failure_message(&error));
                self.path = None;
                self.state = ErrorLogState::Disabled;
            }
        }
    }

    fn path_string(&self) -> Option<String> {
        self.path.as_ref().map(|path| path.display().to_string())
    }

    fn write_failure_message(&self, error: &anyhow::Error) -> String {
        if let Some(path) = &self.path {
            format!(
                "failed to write ingest error log at {}: {error}",
                path.display()
            )
        } else {
            format!("failed to write ingest error log: {error}")
        }
    }

    fn flush_failure_message(&self, error: &std::io::Error) -> String {
        if let Some(path) = &self.path {
            format!(
                "failed to flush ingest error log at {}: {error}",
                path.display()
            )
        } else {
            format!("failed to flush ingest error log: {error}")
        }
    }
}

fn resolve_error_log_path(db_path: &Path, requested_path: Option<&Path>) -> PathBuf {
    if let Some(path) = requested_path {
        return path.to_path_buf();
    }

    let dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let file_name = db_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(|stem| format!("{stem}.ingest-errors.jsonl"))
        .unwrap_or_else(|| "ingest-errors.jsonl".to_string());
    dir.join(file_name)
}

fn open_error_log_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open ingest error log {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_csv(dir: &Path, filename: &str, body: &str) {
        std::fs::write(dir.join(filename), body).unwrap();
    }

    fn ingest_config(input_path: PathBuf, db_path: PathBuf, force: bool) -> IngestConfig {
        IngestConfig {
            input_path,
            db_path,
            error_log_path: None,
            batch_size: 100,
            quiet: true,
            force,
        }
    }

    #[test]
    fn watermark_uses_per_source_7_day_lookback_and_strict_less_than_cutoff() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("health.db");

        // Seed baseline XML with iPhone record at 2026-04-20T12:00:00Z (cutoff = 2026-04-13T12:00:00Z)
        // and a fractional-second record on Watch at 2026-04-20T12:00:00.500Z (cutoff = 2026-04-13T12:00:00.500Z).
        let seed_xml = dir.path().join("seed.xml");
        std::fs::write(
            &seed_xml,
            r#"<HealthData>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="100" unit="count"
                      startDate="2026-04-20 11:59:00 +0000" endDate="2026-04-20 12:00:00 +0000"/>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="Apple Watch" value="50" unit="count"
                      startDate="2026-04-20 11:59:00 +0000" endDate="2026-04-20 12:00:00.500 +0000"/>
              <Record type="HKQuantityTypeIdentifierStepCount" value="10" unit="count"
                      startDate="2026-04-20 11:59:00 +0000" endDate="2026-04-20 12:00:00 +0000"/>
            </HealthData>"#,
        )
        .unwrap();
        let seed_report = run_ingest(ingest_config(seed_xml, db_path.clone(), false)).unwrap();
        assert_eq!(seed_report.records_inserted, 3);

        // Incremental CSV dir with:
        // 1. iPhone >7d old (2026-04-12) -> skipped by watermark
        // 2. iPhone fractional just before cutoff (2026-04-13 11:59:59.999) -> skipped by watermark
        // 3. iPhone exact cutoff boundary (2026-04-13 12:00:00) -> kept (strict `<`)
        // 4. iPhone inside 7-day window (2026-04-15 08:00:00) -> kept & inserted
        // 5. iPhone duplicate of existing seed (2026-04-20 12:00:00) -> passes watermark, deduped by dedupe_key
        // 6. Watch fractional just before its .500 cutoff (2026-04-13 12:00:00.200) -> skipped by watermark
        // 7. Watch fractional at/after its .500 cutoff (2026-04-13 12:00:00.500) -> kept & inserted
        // 8. New device ("Garmin") with old historical date (2026-04-01) -> NOT skipped (no Garmin watermark!)
        // 9. NULL source_name >7d old (2026-04-10) -> skipped by NULL source watermark
        let csv_dir = dir.path().join("csv_batch_1");
        std::fs::create_dir(&csv_dir).unwrap();
        write_csv(
            &csv_dir,
            "HKQuantityTypeIdentifierStepCount_2026-04-21_12-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,unit,value\n\
             HKQuantityTypeIdentifierStepCount,iPhone,2026-04-12 11:59:00 +0000,2026-04-12 12:00:00 +0000,count,11\n\
             HKQuantityTypeIdentifierStepCount,iPhone,2026-04-13 11:59:00 +0000,2026-04-13 11:59:59.999 +0000,count,12\n\
             HKQuantityTypeIdentifierStepCount,iPhone,2026-04-13 11:59:00 +0000,2026-04-13 12:00:00 +0000,count,13\n\
             HKQuantityTypeIdentifierStepCount,iPhone,2026-04-15 07:59:00 +0000,2026-04-15 08:00:00 +0000,count,14\n\
             HKQuantityTypeIdentifierStepCount,iPhone,2026-04-20 11:59:00 +0000,2026-04-20 12:00:00 +0000,count,100.0\n\
             HKQuantityTypeIdentifierStepCount,Apple Watch,2026-04-13 11:59:00 +0000,2026-04-13 12:00:00.200 +0000,count,15\n\
             HKQuantityTypeIdentifierStepCount,Apple Watch,2026-04-13 11:59:00 +0000,2026-04-13 12:00:00.500 +0000,count,16\n\
             HKQuantityTypeIdentifierStepCount,Garmin,2026-04-01 07:59:00 +0000,2026-04-01 08:00:00 +0000,count,17\n\
             HKQuantityTypeIdentifierStepCount,,2026-04-10 07:59:00 +0000,2026-04-10 08:00:00 +0000,count,18\n",
        );

        let inc_report =
            run_ingest(ingest_config(csv_dir.clone(), db_path.clone(), false)).unwrap();
        assert_eq!(inc_report.rows_skipped_by_watermark, 4);
        assert_eq!(inc_report.records_inserted, 4); // rows 3, 4, 7, 8
        assert_eq!(inc_report.records_skipped, 1); // row 5 deduped by dedupe_key

        // Running the same bundle with `--force` bypasses BOTH bundle guard and watermark,
        // backfilling the 4 rows that were previously skipped by the 7-day watermark!
        let force_report = run_ingest(ingest_config(csv_dir, db_path, true)).unwrap();
        assert!(!force_report.archive_already_ingested);
        assert_eq!(force_report.rows_skipped_by_watermark, 0);
        assert_eq!(force_report.records_inserted, 4); // rows 1, 2, 6, 9 backfilled
        assert_eq!(force_report.records_skipped, 5); // rows 3, 4, 5, 7, 8 deduped
    }

    #[test]
    fn bundle_fingerprint_dedupes_across_renames_detects_edits_and_skips_zero_row_audit() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("fp.db");
        let csv_name =
            "HKQuantityTypeIdentifierStepCount_2026-04-21_12-00-00_SimpleHealthExportCSV.csv";
        let csv_v1 = "sep=,\ntype,sourceName,startDate,endDate,unit,value\n\
                      HKQuantityTypeIdentifierStepCount,iPhone,2026-04-21 08:00:00 +0000,2026-04-21 08:01:00 +0000,count,100\n";
        let csv_v2 = "sep=,\ntype,sourceName,startDate,endDate,unit,value\n\
                      HKQuantityTypeIdentifierStepCount,iPhone,2026-04-21 08:00:00 +0000,2026-04-21 08:01:00 +0000,count,100\n\
                      HKQuantityTypeIdentifierStepCount,iPhone,2026-04-21 09:00:00 +0000,2026-04-21 09:01:00 +0000,count,200\n";

        // 1. Ingest CSV dir with LIKE wildcards in its directory name (`batch_100%_a`).
        let dir_a = dir.path().join("batch_100%_a");
        std::fs::create_dir(&dir_a).unwrap();
        write_csv(&dir_a, csv_name, csv_v1);
        let r1 = run_ingest(ingest_config(dir_a.clone(), db_path.clone(), false)).unwrap();
        assert!(!r1.archive_already_ingested);
        assert_eq!(r1.records_inserted, 1);

        // 2. Identical content in a differently named directory (and via trailing `/.`) is detected as duplicate
        //    and MUST NOT insert a zero-row audit entry into `ingest_runs`.
        let dir_b = dir.path().join("completely_different_name");
        std::fs::create_dir(&dir_b).unwrap();
        write_csv(&dir_b, csv_name, csv_v1);
        let r2 = run_ingest(ingest_config(dir_b.join("."), db_path.clone(), false)).unwrap();
        assert!(r2.archive_already_ingested);
        assert_eq!(r2.records_inserted, 0);

        let runs_after_dup: i64 = open_db_rw(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM ingest_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            runs_after_dup, 1,
            "short-circuit must not add an ingest_runs row"
        );

        // 3. Modified content in the SAME directory (`dir_a`) changes fingerprint and is re-imported.
        write_csv(&dir_a, csv_name, csv_v2);
        let r3 = run_ingest(ingest_config(dir_a, db_path.clone(), false)).unwrap();
        assert!(!r3.archive_already_ingested);
        assert_eq!(r3.records_inserted, 1);
        assert_eq!(r3.records_skipped, 1);

        // 4. Zip bundle with LIKE wildcards in filename, then same zip content under another filename.
        let write_zip = |path: &Path, content: &str| {
            let file = File::create(path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file(csv_name, options).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
            zip.finish().unwrap();
        };
        let csv_v3 = "sep=,\ntype,sourceName,startDate,endDate,unit,value\n\
                      HKQuantityTypeIdentifierStepCount,iPhone,2026-04-21 10:00:00 +0000,2026-04-21 10:01:00 +0000,count,300\n";
        let zip_a = dir.path().join("export_100%_a.zip");
        let zip_b = dir.path().join("renamed_bundle.zip");
        write_zip(&zip_a, csv_v3);
        write_zip(&zip_b, csv_v3);

        let rz1 = run_ingest(ingest_config(zip_a, db_path.clone(), false)).unwrap();
        assert!(!rz1.archive_already_ingested);
        assert_eq!(rz1.records_inserted, 1);

        let rz2 = run_ingest(ingest_config(zip_b, db_path.clone(), false)).unwrap();
        assert!(rz2.archive_already_ingested);

        let runs_final: i64 = open_db_rw(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM ingest_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(runs_final, 3);
    }

    #[test]
    fn csv_bundle_tolerates_empty_and_header_only_csv_files() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("empty_csv.db");
        let csv_dir = dir.path().join("bundle");
        std::fs::create_dir(&csv_dir).unwrap();

        write_csv(
            &csv_dir,
            "HKQuantityTypeIdentifierHeartRate_2026-04-21_12-00-00_SimpleHealthExportCSV.csv",
            "",
        );
        write_csv(
            &csv_dir,
            "HKQuantityTypeIdentifierActiveEnergyBurned_2026-04-21_12-00-00_SimpleHealthExportCSV.csv",
            "sep=,\n",
        );
        write_csv(
            &csv_dir,
            "HKQuantityTypeIdentifierRestingHeartRate_2026-04-21_12-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,unit,value\n",
        );
        write_csv(
            &csv_dir,
            "HKQuantityTypeIdentifierStepCount_2026-04-21_12-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,unit,value\n\
             HKQuantityTypeIdentifierStepCount,iPhone,2026-04-21 08:00:00 +0000,2026-04-21 08:01:00 +0000,count,250\n",
        );

        let report = run_ingest(ingest_config(csv_dir, db_path, false)).unwrap();
        assert_eq!(report.files_processed, 4);
        assert_eq!(report.records_inserted, 1);
        assert_eq!(report.errors_count, 0);
    }

    #[test]
    fn mid_ingest_failure_rolls_back_flushed_batches_and_preserves_watermarks() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("tx_rollback.db");

        // 1. Seed DB with 1 record on 2026-04-01.
        let seed_xml = dir.path().join("seed.xml");
        std::fs::write(
            &seed_xml,
            r#"<HealthData>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="100" unit="count"
                      startDate="2026-04-01 07:59:00 +0000" endDate="2026-04-01 08:00:00 +0000"/>
            </HealthData>"#,
        )
        .unwrap();
        let seed = run_ingest(ingest_config(seed_xml, db_path.clone(), false)).unwrap();
        assert_eq!(seed.records_inserted, 1);

        // 2. Ingest an XML with batch_size=1 so the first record flushes through
        //    Appender + INSERT INTO records, then fails mid-stream on malformed XML.
        let broken_xml = dir.path().join("broken.xml");
        std::fs::write(
            &broken_xml,
            r#"<HealthData>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="500" unit="count"
                      startDate="2026-04-25 07:59:00 +0000" endDate="2026-04-25 08:00:00 +0000"/>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="600"
                      unclosed_attr="oops
            "#,
        )
        .unwrap();
        let mut cfg = ingest_config(broken_xml, db_path.clone(), false);
        cfg.batch_size = 1;
        assert!(run_ingest(cfg).is_err());

        // 3. Verify complete rollback: still only 1 record, 0 staging rows, 1 ingest_run,
        //    and watermark did NOT advance to 2026-04-25.
        let conn = open_db_rw(&db_path).unwrap();
        let record_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM records", [], |row| row.get(0))
            .unwrap();
        let staging_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM records_staging", [], |row| row.get(0))
            .unwrap();
        let run_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM ingest_runs", [], |row| row.get(0))
            .unwrap();
        let max_end: String = conn
            .query_row("SELECT MAX(end_date) FROM records", [], |row| row.get(0))
            .unwrap();
        assert_eq!(record_count, 1);
        assert_eq!(staging_count, 0);
        assert_eq!(run_count, 1);
        assert_eq!(max_end, "2026-04-01T08:00:00Z");
    }

    #[test]
    fn zero_insert_completed_bundle_short_circuits_on_replay() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("zero_insert_fp.db");

        // 1. Seed DB from XML (bundle_fingerprint = NULL) with the exact row the CSV contains.
        let seed_xml = dir.path().join("seed.xml");
        std::fs::write(
            &seed_xml,
            r#"<HealthData>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="100" unit="count"
                      startDate="2026-04-21 08:00:00 +0000" endDate="2026-04-21 08:01:00 +0000"/>
            </HealthData>"#,
        )
        .unwrap();
        let seed = run_ingest(ingest_config(seed_xml, db_path.clone(), false)).unwrap();
        assert_eq!(seed.records_inserted, 1);

        // 2. First CSV import contains only the already-present row: inserts 0, dedupes 1,
        //    commits cleanly with `bundle_fingerprint` recorded.
        let csv_dir = dir.path().join("replay_dir");
        std::fs::create_dir(&csv_dir).unwrap();
        write_csv(
            &csv_dir,
            "HKQuantityTypeIdentifierStepCount_2026-04-21_12-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,unit,value\n\
             HKQuantityTypeIdentifierStepCount,iPhone,2026-04-21 08:00:00 +0000,2026-04-21 08:01:00 +0000,count,100.0\n",
        );
        let first_csv = run_ingest(ingest_config(csv_dir.clone(), db_path.clone(), false)).unwrap();
        assert!(!first_csv.archive_already_ingested);
        assert_eq!(first_csv.records_inserted, 0);
        assert_eq!(first_csv.records_skipped, 1);
        assert_eq!(first_csv.errors_count, 0);

        // 3. Replaying the exact same CSV bundle MUST short-circuit without rescanning
        //    or adding another ingest_runs row.
        let second_csv = run_ingest(ingest_config(csv_dir, db_path.clone(), false)).unwrap();
        assert!(second_csv.archive_already_ingested);
        assert_eq!(second_csv.files_processed, 0);

        let run_count: i64 = open_db_rw(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM ingest_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(run_count, 2);
    }

    #[test]
    fn error_log_is_lazily_created_only_on_invalid_rows_without_ingest_run_id() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("lazy_err.db");
        let default_log = dir.path().join("lazy_err.ingest-errors.jsonl");

        // 1. Clean 0-error ingest must NOT create a 0-byte .ingest-errors.jsonl file.
        let clean_xml = dir.path().join("clean.xml");
        std::fs::write(
            &clean_xml,
            r#"<HealthData>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="10" unit="count"
                      startDate="2026-04-21 08:00:00 +0000" endDate="2026-04-21 08:01:00 +0000"/>
            </HealthData>"#,
        )
        .unwrap();
        let clean_report = run_ingest(ingest_config(clean_xml, db_path.clone(), false)).unwrap();
        assert_eq!(clean_report.errors_count, 0);
        assert!(clean_report.error_log_path.is_none());
        assert!(
            !default_log.exists(),
            "0-error ingest must not create an empty error log file"
        );

        // 2. Ingest with 2 invalid rows lazily creates the JSONL file and writes BOTH entries
        //    without the removed `ingest_run_id` field.
        let bad_xml = dir.path().join("bad.xml");
        std::fs::write(
            &bad_xml,
            r#"<HealthData>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="10"
                      startDate="not-a-date" endDate="2026-04-21 08:01:00 +0000"/>
              <Workout workoutActivityType="HKWorkoutActivityTypeRunning" sourceName="Watch"
                       startDate="2026-04-21 09:00:00 +0000"/>
              <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="20" unit="count"
                      startDate="2026-04-21 08:05:00 +0000" endDate="2026-04-21 08:06:00 +0000"/>
            </HealthData>"#,
        )
        .unwrap();
        let bad_report = run_ingest(ingest_config(bad_xml, db_path, false)).unwrap();
        assert_eq!(bad_report.records_inserted, 1);
        assert_eq!(bad_report.errors_count, 2);
        assert_eq!(
            bad_report.error_log_path.as_deref(),
            Some(default_log.to_string_lossy().as_ref())
        );
        assert!(default_log.exists());

        let contents = std::fs::read_to_string(&default_log).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2, "both error rows must be written to JSONL");

        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(first["entity_kind"], "record");
        assert_eq!(second["entity_kind"], "workout");
        assert!(first.get("ingest_run_id").is_none());
        assert!(second.get("ingest_run_id").is_none());
    }
}
