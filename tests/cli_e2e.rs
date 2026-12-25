use std::fs::File;
use std::io::Write;
use std::path::Path;

use assert_cmd::cargo::cargo_bin_cmd;
use duckdb::Connection;
use predicates::prelude::*;
use serde_json::Value;
use tempfile::tempdir;

fn ahr() -> assert_cmd::Command {
    cargo_bin_cmd!("ahr")
}

fn write_zip_entries(zip_path: &Path, entries: &[(&str, &str)]) {
    let file = File::create(zip_path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    for (name, content) in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn e2e_xml_and_chinese_zip_ingest_inspect_stats_query_and_doc_patterns() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("health.db");
    let xml_path = dir.path().join("export.xml");
    let cn_zip_path = dir.path().join("导出.zip");

    std::fs::write(
        &xml_path,
        r#"<HealthData>
          <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="1200" unit="count"
                  startDate="2026-04-01 08:00:00 +0000" endDate="2026-04-01 08:15:00 +0000"/>
          <Record type="HKQuantityTypeIdentifierHeartRate" sourceName="Apple Watch" value="72" unit="count/min"
                  startDate="2026-04-01 08:05:00 +0000" endDate="2026-04-01 08:05:00 +0000"/>
          <Record type="HKCategoryTypeIdentifierSleepAnalysis" sourceName="Apple Watch"
                  value="HKCategoryValueSleepAnalysisAsleepDeep"
                  startDate="2026-04-01 01:00:00 +0000" endDate="2026-04-01 02:00:00 +0000"/>
          <Record type="HKCategoryTypeIdentifierMindfulSession" sourceName="iPhone"
                  value="HKCategoryValueNotApplicable"
                  startDate="2026-04-01 07:00:00 +0000" endDate="2026-04-01 07:10:00 +0000"/>
          <Workout workoutActivityType="HKWorkoutActivityTypeRunning"
                   duration="1.0" durationUnit="hr"
                   totalDistance="5" totalDistanceUnit="mi"
                   totalEnergyBurned="450" totalEnergyBurnedUnit="Cal"
                   sourceName="Apple Watch"
                   startDate="2026-04-01 09:00:00 +0000" endDate="2026-04-01 10:00:00 +0000"/>
          <Workout workoutActivityType="HKWorkoutActivityTypeSwimming"
                   duration="30" durationUnit="min"
                   sourceName="Apple Watch"
                   startDate="2026-04-02 06:00:00 +0000" endDate="2026-04-02 06:30:00 +0000">
            <WorkoutStatistics type="HKQuantityTypeIdentifierDistanceSwimming" sum="1000" unit="m"/>
            <WorkoutStatistics type="HKQuantityTypeIdentifierActiveEnergyBurned" sum="418.4" unit="kJ"/>
          </Workout>
        </HealthData>"#,
    )
    .unwrap();

    // Also test Chinese `导出.xml` inside a `.zip` archive.
    write_zip_entries(
        &cn_zip_path,
        &[(
            "apple_health_export/导出.xml",
            r#"<HealthData>
              <Record type="HKQuantityTypeIdentifierHeartRate" sourceName="Apple Watch" value="80" unit="count/min"
                      startDate="2026-04-02 08:05:00 +0000" endDate="2026-04-02 08:05:00 +0000"/>
            </HealthData>"#,
        )],
    );

    ahr()
        .args([
            "ingest",
            xml_path.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--quiet",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Records: 4 | Workouts: 2 | Skipped: 0 | Errors: 0",
        ));

    ahr()
        .args([
            "ingest",
            cn_zip_path.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--quiet",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Records: 1 | Workouts: 0 | Skipped: 0 | Errors: 0",
        ));

    // 0-error runs must NOT create an empty .ingest-errors.jsonl file.
    assert!(!dir.path().join("health.ingest-errors.jsonl").exists());

    // `inspect` returns valid pretty JSON.
    let inspect_out = ahr()
        .args(["inspect", "--db", db_path.to_str().unwrap()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_json: Value = serde_json::from_slice(&inspect_out).unwrap();
    assert_eq!(inspect_json["record_count"], 5);
    assert_eq!(inspect_json["workout_count"], 2);
    assert_eq!(inspect_json["date_range"]["start"], "2026-04-01T01:00:00Z");
    assert_eq!(inspect_json["date_range"]["end"], "2026-04-02T08:05:00Z");

    // `stats` returns valid compact JSON.
    let stats_out = ahr()
        .args(["stats", "--db", db_path.to_str().unwrap()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stats_json: Value = serde_json::from_slice(&stats_out).unwrap();
    assert_eq!(stats_json["total_records"], 5);
    assert_eq!(stats_json["total_workouts"], 2);

    // Verify normalized workout units (`min`, `km`, `kcal`) and unit columns via `query`.
    let w_out = ahr()
        .args([
            "query",
            "--db",
            db_path.to_str().unwrap(),
            "--sql",
            "SELECT workout_type, duration, duration_unit, ROUND(total_distance, 4) AS dist, \
             total_distance_unit, ROUND(total_energy_burned, 1) AS kcal, total_energy_burned_unit \
             FROM workouts ORDER BY start_date ASC LIMIT 10",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let w_rows: Vec<Value> = serde_json::from_slice(&w_out).unwrap();
    assert_eq!(w_rows.len(), 2);
    assert_eq!(w_rows[0]["workout_type"], "HKWorkoutActivityTypeRunning");
    assert_eq!(w_rows[0]["duration"], 60.0);
    assert_eq!(w_rows[0]["duration_unit"], "min");
    assert_eq!(w_rows[0]["dist"], 8.0467);
    assert_eq!(w_rows[0]["total_distance_unit"], "km");
    assert_eq!(w_rows[0]["kcal"], 450.0);
    assert_eq!(w_rows[0]["total_energy_burned_unit"], "kcal");

    assert_eq!(w_rows[1]["workout_type"], "HKWorkoutActivityTypeSwimming");
    assert_eq!(w_rows[1]["duration"], 30.0);
    assert_eq!(w_rows[1]["duration_unit"], "min");
    assert_eq!(w_rows[1]["dist"], 1.0);
    assert_eq!(w_rows[1]["total_distance_unit"], "km");
    assert_eq!(w_rows[1]["kcal"], 100.0);
    assert_eq!(w_rows[1]["total_energy_burned_unit"], "kcal");

    // Verify documented SQL patterns from Skill/references/query-patterns.md execute cleanly on DuckDB v1.1.
    let doc_queries = [
        "SELECT strftime(CAST(start_date AS TIMESTAMP), '%Y-W%W') AS week, \
         ROUND(AVG(value_num), 1) AS avg_bpm, COUNT(*) AS readings \
         FROM records WHERE record_type = 'HKQuantityTypeIdentifierHeartRate' \
         GROUP BY week ORDER BY week DESC LIMIT 12",
        "SELECT substr(start_date, 1, 7) AS month, COUNT(*) AS sessions, workout_type \
         FROM workouts GROUP BY month, workout_type ORDER BY month DESC LIMIT 30",
        "SELECT value_text, start_date, end_date FROM records \
         WHERE record_type = 'HKCategoryTypeIdentifierSleepAnalysis' ORDER BY start_date DESC LIMIT 10",
        "SELECT value_text, start_date, end_date FROM records \
         WHERE record_type = 'HKCategoryTypeIdentifierMindfulSession' ORDER BY start_date DESC LIMIT 10",
        "SELECT started_at, finished_at, input_path, records_inserted, workouts_inserted, \
         records_skipped, errors_count, schema_version, bundle_fingerprint \
         FROM ingest_runs ORDER BY started_at DESC LIMIT 10",
    ];
    for sql in doc_queries {
        let out = ahr()
            .args(["query", "--db", db_path.to_str().unwrap(), "--sql", sql])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let rows: Vec<Value> = serde_json::from_slice(&out).unwrap();
        assert!(
            !rows.is_empty(),
            "expected non-empty result for doc query: {sql}"
        );
    }
}

#[test]
fn e2e_cross_source_xml_and_csv_dedupe_watermark_fingerprint_and_force() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("cross.db");
    let xml_path = dir.path().join("export.xml");

    std::fs::write(
        &xml_path,
        r#"<HealthData>
          <Record type="HKQuantityTypeIdentifierHeartRate" sourceName="iPhone" value="92" unit="count/min"
                  startDate="2026-04-20 08:42:57 +0000" endDate="2026-04-20 08:42:57 +0000"/>
          <Record type="HKCategoryTypeIdentifierAppleStandHour" sourceName="Apple Watch"
                  value="HKCategoryValueAppleStandHourStood"
                  startDate="2026-04-20 08:00:00 +0000" endDate="2026-04-20 09:00:00 +0000"/>
          <Workout workoutActivityType="HKWorkoutActivityTypeSwimming"
                   duration="26.486" durationUnit="min"
                   totalDistance="0.8" totalDistanceUnit="km"
                   totalEnergyBurned="96.8736" totalEnergyBurnedUnit="kcal"
                   sourceName="Apple Watch"
                   startDate="2026-04-20 05:36:25 +0000" endDate="2026-04-20 06:02:54 +0000"/>
        </HealthData>"#,
    )
    .unwrap();

    ahr()
        .args([
            "ingest",
            xml_path.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--quiet",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Records: 2 | Workouts: 1 | Skipped: 0 | Errors: 0",
        ));

    // CSV zip containing:
    // - overlapping HeartRate ("92.0" vs XML "92") -> deduped
    // - delayed Watch HeartRate from 2026-04-10 (no Watch HR watermark yet!) -> inserted
    // - >7d old iPhone HeartRate from 2026-04-01 -> skipped by watermark
    // - overlapping StandHour ("stood" vs XML "HKCategoryValueAppleStandHourStood") -> deduped
    // - new SleepAnalysis ("asleepREM") -> inserted as HKCategoryValueSleepAnalysisAsleepREM
    // - overlapping Swimming workout ("1589.16 sec", "800 m", "96.8736 kcal") -> deduped
    // - empty CSV file -> tolerated
    let csv_entries = [
        (
            "HKQuantityTypeIdentifierHeartRate_2026-04-21_10-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,unit,value\n\
             HKQuantityTypeIdentifierHeartRate,iPhone,2026-04-20 08:42:57 +0000,2026-04-20 08:42:57 +0000,count/min,92.0\n\
             HKQuantityTypeIdentifierHeartRate,Apple Watch,2026-04-10 08:00:00 +0000,2026-04-10 08:00:00 +0000,count/min,65.0\n\
             HKQuantityTypeIdentifierHeartRate,iPhone,2026-04-01 08:00:00 +0000,2026-04-01 08:00:00 +0000,count/min,60.0\n",
        ),
        (
            "HKCategoryTypeIdentifierAppleStandHour_2026-04-21_10-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,value\n\
             HKCategoryTypeIdentifierAppleStandHour,Apple Watch,2026-04-20 08:00:00 +0000,2026-04-20 09:00:00 +0000,stood\n",
        ),
        (
            "HKCategoryTypeIdentifierSleepAnalysis_2026-04-21_10-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,value\n\
             HKCategoryTypeIdentifierSleepAnalysis,Apple Watch,2026-04-20 23:00:00 +0000,2026-04-21 00:00:00 +0000,asleepREM\n",
        ),
        (
            "HKWorkoutActivityTypeSwimming_2026-04-21_10-00-00_SimpleHealthExportCSV.csv",
            "sep=,\ntype,sourceName,startDate,endDate,duration,durationUnit,totalEnergyBurned,totalDistance\n\
             HKWorkoutTypeIdentifier,Apple Watch,2026-04-20 05:36:25 +0000,2026-04-20 06:02:54 +0000,1589.16,sec,96.8736 kcal,800 m\n",
        ),
        (
            "HKQuantityTypeIdentifierBodyMass_2026-04-21_10-00-00_SimpleHealthExportCSV.csv",
            "",
        ),
    ];

    let zip1 = dir.path().join("batch_one.zip");
    let zip2 = dir.path().join("renamed_same_content.zip");
    write_zip_entries(&zip1, &csv_entries);
    write_zip_entries(&zip2, &csv_entries);

    ahr()
        .args([
            "ingest",
            zip1.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--quiet",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Records: 2 | Workouts: 0 | Skipped: 3 | Errors: 0",
        ))
        .stdout(predicate::str::contains(
            "Files: 5 | Rows skipped (watermark): 1",
        ));

    // Confirm SleepAnalysis CSV shorthand was aligned to HKCategoryValueSleepAnalysisAsleepREM.
    let sleep_out = ahr()
        .args([
            "query",
            "--db",
            db_path.to_str().unwrap(),
            "--sql",
            "SELECT value_text FROM records WHERE record_type = 'HKCategoryTypeIdentifierSleepAnalysis' LIMIT 5",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let sleep_rows: Vec<Value> = serde_json::from_slice(&sleep_out).unwrap();
    assert_eq!(sleep_rows.len(), 1);
    assert_eq!(
        sleep_rows[0]["value_text"],
        "HKCategoryValueSleepAnalysisAsleepREM"
    );

    // Re-ingesting identical content under a different filename short-circuits via SHA-256 fingerprint
    // and does NOT add a zero-row audit entry into `ingest_runs`.
    ahr()
        .args([
            "ingest",
            zip2.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--quiet",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains("Archive already imported"));

    let runs_out = ahr()
        .args([
            "query",
            "--db",
            db_path.to_str().unwrap(),
            "--sql",
            "SELECT COUNT(*) AS n FROM ingest_runs LIMIT 1",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let runs_rows: Vec<Value> = serde_json::from_slice(&runs_out).unwrap();
    assert_eq!(runs_rows[0]["n"], 2);

    // Passing `--force` bypasses BOTH bundle fingerprint and 7-day watermark,
    // backfilling the older iPhone HeartRate row from 2026-04-01.
    ahr()
        .args([
            "ingest",
            zip2.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--quiet",
            "--force",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Records: 1 | Workouts: 0 | Skipped: 5 | Errors: 0",
        ))
        .stdout(predicate::str::contains("Rows skipped (watermark): 0"));
}

#[test]
fn e2e_query_sandbox_derived_types_column_order_stdout_purity_and_missing_db() {
    let dir = tempdir().unwrap();
    let missing_db = dir.path().join("does_not_exist.db");

    // Missing DB must fail cleanly without creating an empty file on disk.
    ahr()
        .args(["inspect", "--db", missing_db.to_str().unwrap()])
        .assert()
        .failure();
    assert!(
        !missing_db.exists(),
        "read command must not create missing DB"
    );

    // Seed a valid v1.1 DB.
    let db_path = dir.path().join("sandbox.db");
    let xml_path = dir.path().join("seed.xml");
    let secret_path = dir.path().join("secret.txt");
    std::fs::write(&secret_path, "do-not-leak").unwrap();
    std::fs::write(
        &xml_path,
        r#"<HealthData>
          <Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="50" unit="count"
                  startDate="2026-04-01 08:00:00 +0000" endDate="2026-04-01 08:01:00 +0000"/>
        </HealthData>"#,
    )
    .unwrap();

    ahr()
        .env("RUST_LOG", "info")
        .args([
            "ingest",
            xml_path.to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--quiet",
        ])
        .assert()
        .success();

    // Even with RUST_LOG=debug, stdout must be pure JSON (logs go to stderr).
    for sub in ["inspect", "stats"] {
        let out = ahr()
            .env("RUST_LOG", "debug")
            .args([sub, "--db", db_path.to_str().unwrap()])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let _: Value = serde_json::from_slice(&out)
            .unwrap_or_else(|e| panic!("stdout for `{sub}` was not pure JSON: {e}"));
    }

    // Security sandbox rejections.
    let escaped_secret = secret_path.to_string_lossy().replace('\'', "''");
    let read_text_sql = format!("SELECT content FROM read_text('{escaped_secret}') LIMIT 1");
    let blocked_queries = [
        r#"SELECT E'\\'; DELETE FROM records"#,
        "SELECT $$a$$; DELETE FROM records",
        "SELECT /* a /* b */ c */ ; DROP TABLE records",
        "SELECT 0x1$$; DELETE FROM records; -- $$",
        read_text_sql.as_str(),
    ];
    for sql in blocked_queries {
        ahr()
            .args(["query", "--db", db_path.to_str().unwrap(), "--sql", sql])
            .assert()
            .failure();
    }

    // REPLACE() scalar function is allowed and works end-to-end.
    let replace_out = ahr()
        .env("RUST_LOG", "debug")
        .args([
            "query",
            "--db",
            db_path.to_str().unwrap(),
            "--sql",
            "SELECT REPLACE(record_type, 'HKQuantityTypeIdentifier', '') AS metric FROM records LIMIT 5",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let replace_rows: Vec<Value> = serde_json::from_slice(&replace_out).unwrap();
    assert_eq!(replace_rows[0]["metric"], "StepCount");

    // Column order preservation + derived DuckDB types via CLI.
    let order_out = ahr()
        .args([
            "query",
            "--db",
            db_path.to_str().unwrap(),
            "--sql",
            "SELECT 1 AS z, 2 AS a, 3 AS m LIMIT 1",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        String::from_utf8(order_out).unwrap().trim(),
        r#"[{"z":1,"a":2,"m":3}]"#
    );

    let types_out = ahr()
        .args([
            "query",
            "--db",
            db_path.to_str().unwrap(),
            "--sql",
            "SELECT SUM(v) AS h_int, CAST(12.34 AS DECIMAL(10, 2)) AS dec, \
             DATE '2026-04-01' AS d, TIMESTAMP '2026-04-01 12:00:00' AS ts, \
             TIME '24:00:00' AS t, INTERVAL '2 days 01:30:00' AS iv, \
             CAST('NaN' AS DOUBLE) AS nan_v \
             FROM (VALUES (10::BIGINT), (20::BIGINT)) t(v) LIMIT 1",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let types_rows: Vec<Value> = serde_json::from_slice(&types_out).unwrap();
    assert_eq!(types_rows[0]["h_int"], 30);
    assert_eq!(types_rows[0]["dec"], 12.34);
    assert_eq!(types_rows[0]["d"], "2026-04-01");
    assert_eq!(types_rows[0]["ts"], "2026-04-01T12:00:00Z");
    assert_eq!(types_rows[0]["t"], "24:00:00");
    assert_eq!(types_rows[0]["iv"], "2 days 01:30:00");
    assert_eq!(types_rows[0]["nan_v"], Value::Null);

    // Concurrent read-only queries succeed simultaneously.
    let db_str = db_path.to_string_lossy().into_owned();
    let db_str_clone = db_str.clone();
    let t1 = std::thread::spawn(move || {
        ahr()
            .args([
                "query",
                "--db",
                &db_str,
                "--sql",
                "SELECT COUNT(*) AS n FROM records LIMIT 1",
            ])
            .assert()
            .success();
    });
    let t2 = std::thread::spawn(move || {
        ahr()
            .args([
                "query",
                "--db",
                &db_str_clone,
                "--sql",
                "SELECT COUNT(*) AS n FROM records LIMIT 1",
            ])
            .assert()
            .success();
    });
    t1.join().unwrap();
    t2.join().unwrap();
}

#[test]
fn e2e_rejects_legacy_v1_0_database_across_all_subcommands() {
    let dir = tempdir().unwrap();
    let legacy_db = dir.path().join("legacy_v1_0.db");
    let xml_path = dir.path().join("export.xml");
    std::fs::write(&xml_path, "<HealthData/>").unwrap();

    {
        let conn = Connection::open(&legacy_db).unwrap();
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
            INSERT INTO ingest_runs VALUES (
              '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z', 'export.xml', 0, 0, 0, 0, 'v1.0'
            );
            "#,
        )
        .unwrap();
    }

    let expected =
        predicate::str::contains("incompatible database schema (found v1.0, expected v1.1)");

    ahr()
        .args([
            "ingest",
            xml_path.to_str().unwrap(),
            "--db",
            legacy_db.to_str().unwrap(),
            "--quiet",
        ])
        .assert()
        .failure()
        .stderr(expected.clone());

    ahr()
        .args(["inspect", "--db", legacy_db.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(expected.clone());

    ahr()
        .args(["stats", "--db", legacy_db.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(expected.clone());

    ahr()
        .args([
            "query",
            "--db",
            legacy_db.to_str().unwrap(),
            "--sql",
            "SELECT COUNT(*) FROM records LIMIT 1",
        ])
        .assert()
        .failure()
        .stderr(expected);
}
