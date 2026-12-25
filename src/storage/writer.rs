use anyhow::Result;
use duckdb::{params, Connection};

use crate::domain::{Record, Workout};

pub struct BatchWriter<'a> {
    conn: &'a mut Connection,
    batch_size: usize,
    record_batch: Vec<Record>,
    workout_batch: Vec<Workout>,
    records_inserted: i64,
    workouts_inserted: i64,
    records_skipped: i64,
}

impl<'a> BatchWriter<'a> {
    pub fn new(conn: &'a mut Connection, batch_size: usize) -> Result<Self> {
        // Clear staging tables in case a prior run crashed mid-flush.
        conn.execute_batch("DELETE FROM records_staging; DELETE FROM workouts_staging;")?;
        Ok(Self {
            conn,
            batch_size: batch_size.max(1),
            record_batch: Vec::with_capacity(batch_size),
            workout_batch: Vec::with_capacity(batch_size),
            records_inserted: 0,
            workouts_inserted: 0,
            records_skipped: 0,
        })
    }

    pub fn write_record(&mut self, record: &Record) -> Result<()> {
        self.record_batch.push(record.clone());
        if self.record_batch.len() >= self.batch_size {
            self.flush_records()?;
        }
        Ok(())
    }

    pub fn write_workout(&mut self, workout: &Workout) -> Result<()> {
        self.workout_batch.push(workout.clone());
        if self.workout_batch.len() >= self.batch_size {
            self.flush_workouts()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.flush_records()?;
        self.flush_workouts()?;
        Ok(())
    }

    pub fn flush_records(&mut self) -> Result<()> {
        if self.record_batch.is_empty() {
            return Ok(());
        }

        let batch_len = self.record_batch.len() as i64;
        {
            let mut appender = self.conn.appender("records_staging")?;
            for r in &self.record_batch {
                appender.append_row(params![
                    r.record_type,
                    r.value_text,
                    r.value_num,
                    r.unit,
                    r.source_name,
                    r.source_version,
                    r.device,
                    r.creation_date,
                    r.start_date,
                    r.end_date,
                    r.dedupe_key,
                ])?;
            }
            appender.flush()?;
        }

        let inserted = merge_records(self.conn)?;
        self.records_inserted += inserted;
        self.records_skipped += batch_len - inserted;
        self.record_batch.clear();
        Ok(())
    }

    pub fn flush_workouts(&mut self) -> Result<()> {
        if self.workout_batch.is_empty() {
            return Ok(());
        }

        let batch_len = self.workout_batch.len() as i64;
        {
            let mut appender = self.conn.appender("workouts_staging")?;
            for w in &self.workout_batch {
                appender.append_row(params![
                    w.workout_type,
                    w.duration,
                    w.duration_unit,
                    w.total_distance,
                    w.total_distance_unit,
                    w.total_energy_burned,
                    w.total_energy_burned_unit,
                    w.source_name,
                    w.creation_date,
                    w.start_date,
                    w.end_date,
                    w.dedupe_key,
                ])?;
            }
            appender.flush()?;
        }

        let inserted = merge_workouts(self.conn)?;
        self.workouts_inserted += inserted;
        self.records_skipped += batch_len - inserted;
        self.workout_batch.clear();
        Ok(())
    }

    pub fn records_inserted(&self) -> i64 {
        self.records_inserted
    }

    pub fn workouts_inserted(&self) -> i64 {
        self.workouts_inserted
    }

    pub fn records_skipped(&self) -> i64 {
        self.records_skipped
    }

    /// Borrow the underlying DuckDB connection for read-only auxiliary queries
    /// (e.g. watermark lookups during incremental CSV ingest).
    pub fn conn(&self) -> &Connection {
        self.conn
    }
}

fn merge_records(conn: &mut Connection) -> Result<i64> {
    let inserted = conn.execute(
        r#"
        INSERT INTO records (
            record_type, value_text, value_num, unit, source_name,
            source_version, device, creation_date, start_date, end_date, dedupe_key
        )
        SELECT
            record_type, value_text, value_num, unit, source_name,
            source_version, device, creation_date, start_date, end_date, dedupe_key
        FROM (
            SELECT s.*, ROW_NUMBER() OVER (PARTITION BY s.dedupe_key ORDER BY s.start_date) AS rn
            FROM records_staging s
            WHERE NOT EXISTS (SELECT 1 FROM records r WHERE r.dedupe_key = s.dedupe_key)
        ) t
        WHERE t.rn = 1
        "#,
        [],
    )?;
    conn.execute("DELETE FROM records_staging", [])?;
    Ok(inserted as i64)
}

fn merge_workouts(conn: &mut Connection) -> Result<i64> {
    let inserted = conn.execute(
        r#"
        INSERT INTO workouts (
            workout_type, duration, duration_unit, total_distance,
            total_distance_unit, total_energy_burned, total_energy_burned_unit,
            source_name, creation_date, start_date, end_date, dedupe_key
        )
        SELECT
            workout_type, duration, duration_unit, total_distance,
            total_distance_unit, total_energy_burned, total_energy_burned_unit,
            source_name, creation_date, start_date, end_date, dedupe_key
        FROM (
            SELECT s.*, ROW_NUMBER() OVER (PARTITION BY s.dedupe_key ORDER BY s.start_date) AS rn
            FROM workouts_staging s
            WHERE NOT EXISTS (SELECT 1 FROM workouts w WHERE w.dedupe_key = s.dedupe_key)
        ) t
        WHERE t.rn = 1
        "#,
        [],
    )?;
    conn.execute("DELETE FROM workouts_staging", [])?;
    Ok(inserted as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::schema::init_schema;

    fn sample_record(key: &str) -> Record {
        Record {
            record_type: "HKQuantityTypeIdentifierStepCount".to_string(),
            value_text: Some("100".to_string()),
            value_num: Some(100.0),
            unit: Some("count".to_string()),
            source_name: Some("iPhone".to_string()),
            source_version: None,
            device: None,
            creation_date: None,
            start_date: "2026-04-01T08:00:00Z".to_string(),
            end_date: "2026-04-01T08:01:00Z".to_string(),
            dedupe_key: key.to_string(),
        }
    }

    fn sample_workout(key: &str) -> Workout {
        Workout {
            workout_type: "HKWorkoutActivityTypeRunning".to_string(),
            duration: Some(30.0),
            duration_unit: Some("min".to_string()),
            total_distance: Some(5.0),
            total_distance_unit: Some("km".to_string()),
            total_energy_burned: Some(300.0),
            total_energy_burned_unit: Some("kcal".to_string()),
            source_name: Some("Apple Watch".to_string()),
            creation_date: None,
            start_date: "2026-04-01T07:00:00Z".to_string(),
            end_date: "2026-04-01T07:30:00Z".to_string(),
            dedupe_key: key.to_string(),
        }
    }

    #[test]
    fn flushes_records_and_workouts_independently_and_counts_insertions_accurately() {
        let mut conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();

        let mut writer = BatchWriter::new(&mut conn, 2).unwrap();

        // Buffer 1 workout (below batch_size=2), then 2 records (reaches batch_size=2).
        writer.write_workout(&sample_workout("w1")).unwrap();
        writer.write_record(&sample_record("r1")).unwrap();
        writer.write_record(&sample_record("r2")).unwrap();

        // Record batch flushed independently; workout batch is still buffered.
        assert_eq!(writer.records_inserted(), 2);
        assert_eq!(writer.workouts_inserted(), 0);
        assert_eq!(writer.records_skipped(), 0);

        // Write a duplicate record + new record + duplicate workout + new workout.
        writer.write_record(&sample_record("r2")).unwrap();
        writer.write_record(&sample_record("r3")).unwrap();
        // Record batch flushed: 1 inserted (r3), 1 skipped (r2).
        assert_eq!(writer.records_inserted(), 3);
        assert_eq!(writer.workouts_inserted(), 0);
        assert_eq!(writer.records_skipped(), 1);

        // Second workout reaches batch_size=2 and flushes workouts independently (w1 + w1 dup).
        writer.write_workout(&sample_workout("w1")).unwrap();
        assert_eq!(writer.workouts_inserted(), 1);
        assert_eq!(writer.records_skipped(), 2);

        // One more workout + explicit flush().
        writer.write_workout(&sample_workout("w2")).unwrap();
        writer.flush().unwrap();
        assert_eq!(writer.records_inserted(), 3);
        assert_eq!(writer.workouts_inserted(), 2);
        assert_eq!(writer.records_skipped(), 2);

        drop(writer);

        let r_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))
            .unwrap();
        let w_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM workouts", [], |r| r.get(0))
            .unwrap();
        let rs_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM records_staging", [], |r| r.get(0))
            .unwrap();
        let ws_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM workouts_staging", [], |r| r.get(0))
            .unwrap();
        assert_eq!(r_count, 3);
        assert_eq!(w_count, 2);
        assert_eq!(rs_count, 0);
        assert_eq!(ws_count, 0);
    }
}
