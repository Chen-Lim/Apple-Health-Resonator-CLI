# Incremental Ingest Guide (`v1.1`)

`ahr ingest` supports both full Apple Health exports (`export.xml` / `export.zip`) and incremental **SimpleHealthExportCSV** bundles (`.zip` or unpacked directory). This document describes how incremental ingestion, deduplication, unit normalization, and transactional safety work in schema `v1.1`.

## Supported Inputs

`<PATH>` is auto-detected (`.xml` and `.zip` extensions are matched case-insensitively):

| Input | Detection | Ingest path |
|---|---|---|
| `*.xml` | file extension | Streaming Apple Health XML |
| `*.zip` containing `export.xml` or `导出.xml` | zip entry scan | Streaming Apple Health XML from zip |
| `*.zip` containing `*_SimpleHealthExportCSV.csv` | zip entry scan | Streaming SimpleHealthExportCSV incremental ingest |
| Directory containing `*_SimpleHealthExportCSV.csv` | directory scan | Unpacked SimpleHealthExportCSV incremental ingest |

Recommended workflow:

1. **Initial backfill**: ingest Apple Health's official `export.zip` once to seed `./health_data.db`.
2. **Daily/weekly updates**: ingest new **SimpleHealthExportCSV** `.zip` bundles (or unpacked directories) into the same database.

## Three-Layer Incremental Cascade (CSV Bundles)

For SimpleHealthExportCSV inputs, `ahr` applies three layers derived solely from state stored in DuckDB:

### 1. Bundle-level SHA-256 `bundle_fingerprint`

Before scanning rows, `ahr` computes a deterministic content fingerprint:

- **CSV zip (`csv_zip:v1\0`)**: hashes sorted `(decoded_entry_name, uncompressed_size, crc32)` tuples for all matching `*_SimpleHealthExportCSV.csv` entries using zip metadata (no decompression needed for fingerprinting).
- **CSV directory (`csv_dir:v1\0`)**: hashes sorted `(file_name, file_len, streaming_sha256_of_bytes)` tuples for all matching CSV files.

This fingerprint is independent of outer directory/archive renaming (including `.` or generic folder names), filesystem `mtime`, and SQL `LIKE` wildcard characters (`%`, `_`).

If `ingest_runs` already contains a completed run (`finished_at IS NOT NULL` with `records_inserted > 0 OR workouts_inserted > 0 OR errors_count = 0`) matching `bundle_fingerprint`, `ahr` short-circuits immediately, prints an advisory message to `stderr`, and exits without rescanning or inserting a zero-row audit entry into `ingest_runs`.

### 2. Per-`(type, source_name)` 7-Day Lookback Watermark

When a bundle proceeds to ingest (and `--force` is not set), `ahr` preloads the latest `end_date` once inside the transaction, grouped by `(record_type, source_name)` and `(workout_type, source_name)` (including `NULL` `source_name`) using chronological `TIMESTAMPTZ` ordering.

For each `(type, source_name)` group, `ahr` computes:

```text
cutoff = max_end_date - 7 days
```

- Rows with `end_date < cutoff` (strict `<`, chronological UTC RFC3339 comparison) are skipped before `BatchWriter` and counted in `Rows skipped (watermark)`.
- Rows at or after `cutoff` — including delayed syncs from another device (e.g., Apple Watch lagging behind iPhone) — pass through to `BatchWriter` for exact primary-key deduplication.

Preloading watermarks before writing ensures rows within the same bundle never advance the watermark mid-run.

### 3. `dedupe_key` Primary Key Safety Net

Surviving rows are streamed into staging tables (`records_staging`, `workouts_staging`) in independent batches and merged via `INSERT INTO ... SELECT ... WHERE NOT EXISTS` keyed on `dedupe_key`.

- **`records.dedupe_key`**: SHA-256 of `\x1f`-delimited `(record_type, source_name, start_date, end_date, canonical_value, unit)`.
  - Numeric values are canonicalized (`92` == `92.0`, `-0.0` -> `0.0`); non-finite floats (`NaN`, `Infinity`) are filtered out of `value_num`.
  - SimpleHealthExportCSV category shorthands (`stood`/`idle`, `inBed`/`awake`/`asleep`/`asleepUnspecified`/`asleepCore`/`asleepDeep`/`asleepREM`, `notApplicable`, etc.) are aligned to official `HKCategoryValue*` enum names.
- **`workouts.dedupe_key`**: SHA-256 of `\x1f`-delimited `(workout_type, source_name, start_date, end_date)`.
  - Keying on discrete identity fields avoids cross-source floating-point duration rounding divergence between XML minutes and CSV seconds.

## Cross-Source Workout Unit Normalization

Both Apple Health XML (legacy top-level `<Workout>` attributes and iOS 16+ `<WorkoutStatistics>` child elements) and SimpleHealthExportCSV embedded unit strings (e.g. `96.8736 kcal`, `800 m`) are normalized into canonical units:

- **Duration -> `min`**: converts `s`/`sec`/`second`/`seconds`, `h`/`hr`/`hour`/`hours`, `ms`/`millisecond`/`milliseconds`.
- **Distance -> `km`**: converts `m`/`meter`/`meters`, `mi`/`mile`/`miles`, `yd`/`yard`/`yards`, `ft`/`foot`/`feet` and stores the unit in `total_distance_unit`.
- **Energy -> `kcal`**: converts `Cal` (dietary Calorie = `1 kcal`), `cal` (gram-calorie = `1/1000 kcal`), `kJ`, `J` and stores the unit in `total_energy_burned_unit`.
- Unrecognized units preserve their original numeric values and unit strings unchanged.

## `--force` Flag

```bash
ahr ingest <CSV_BUNDLE> --db ./health_data.db --force
```

For SimpleHealthExportCSV inputs, `--force` bypasses **both** the `bundle_fingerprint` short-circuit **and** the 7-day watermark layer (useful for backfilling older historical records). Exact deduplication via `dedupe_key` still prevents duplicate rows.

## Transactions, Empty Files, and Error Logs

- **All-or-nothing transactions**: every `ahr ingest` run wraps `BatchWriter` flushes and the final `ingest_runs` insert in an explicit DuckDB transaction (`BEGIN TRANSACTION` ... `COMMIT`), rolling back automatically on any fatal error so partial batches never advance watermarks or corrupt counts.
- **Empty CSV tolerance**: 0-byte files, `sep=,`-only files, and header-only CSV files inside a bundle are treated as empty streams instead of aborting the bundle.
- **Lazy error logs**: `.ingest-errors.jsonl` is created only when at least one row fails normalization; clean 0-error runs leave no empty log file behind.

## Schema `v1.0` to `v1.1` Upgrade Notice

Schema `v1.1` introduces:

- `workouts.total_distance_unit` and `workouts.total_energy_burned_unit`
- `ingest_runs.bundle_fingerprint`
- Composite watermark indexes on `records(record_type, source_name, end_date)` and `workouts(workout_type, source_name, end_date)`
- Updated `\x1f`-delimited cross-source `dedupe_key` and fractional-second RFC3339 timestamps

Legacy `v1.0` databases are intentionally rejected with:

```text
incompatible database schema (found v1.0, expected v1.1): please remove the database file and re-ingest
```

Remove the old `.db` file (and any `.db.wal` file) and re-run `ahr ingest` to rebuild cleanly on `v1.1`.
