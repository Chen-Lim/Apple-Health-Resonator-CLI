# AGENTS.md

Guidance for AI agents working with the `ahr` CLI in this repository.

## Scope

Use `ahr` when the task is to import Apple Health exports, inspect a generated DuckDB database, summarize its contents, or answer questions with read-only SQL.

`ahr` is a local CLI. It imports Apple Health `export.xml` / `export.zip` or `SimpleHealthExportCSV` bundles (`.zip` or unpacked directory) into DuckDB (schema `v1.1`) and exposes bounded read-only commands for agent use.

## Ground Rules

- Always use an explicit `--db` path.
- If the database does not exist, ingest before querying (read commands fail cleanly without creating empty files).
- If an existing database uses legacy schema `v1.0`, remove it and re-ingest on `v1.1`.
- Run `inspect` once before exploratory querying.
- Prefer `stats` when you only need quick counts or top categories.
- Use bounded read-only SQL only.
- Never start with an unbounded `SELECT *` on an unfamiliar database.
- Always include an SQL `LIMIT`, even if `--limit` is also set.
- Do not assume tables or columns beyond those documented here.
- Do not assume nested workout data exists (only top-level workout totals, including backfilled iOS 16+ `<WorkoutStatistics>` energy/distance, are stored).

## Standard Workflow

1. Confirm the DuckDB database path.
2. If needed, run `ahr ingest`.
3. Run `ahr inspect` for orientation.
4. Run `ahr stats` if summary metrics are useful.
5. Run `ahr query` with a narrow, read-only SQL statement.

## Command Contract

```bash
ahr ingest <PATH> [--db <DB>] [--log <PATH>] [--batch-size <N>] [--quiet] [--force]
ahr inspect --db <DB>
ahr stats --db <DB>
ahr query --db <DB> --sql "<SQL>" [--limit <N>]
```

- `--force` (for SimpleHealthExportCSV bundles) bypasses both the SHA-256 `bundle_fingerprint` guard and the 7-day watermark layer while preserving `dedupe_key` deduplication.
- `--quiet` suppresses the progress spinner and per-row warning logs.

If `ahr` is not installed globally, run from the repo root:

```bash
cargo run -- <subcommand> ...
```

Useful checks:

```bash
ahr --help
ahr --version
```

## Output Expectations

- `inspect`: pretty JSON for orientation.
- `stats`: compact JSON summary.
- `query`: compact JSON array of row objects.
- Diagnostic logs are emitted to `stderr`; `stdout` contains only command output / pure JSON.

`query` always returns a JSON array preserving `SELECT` column order (with duplicate column names disambiguated via `_2`, `_3`, etc.). `NULL` and non-finite floats become `null`. Text stays text. Numeric values (including `HUGEINT` fitting `i64` and exact `DECIMAL`) stay numeric; high-precision decimals/hugeints that would lose precision in JSON floats fall back to exact strings. `DATE`, `TIMESTAMP`, `TIME`, and `INTERVAL` serialize to readable ISO/SQL strings.

## Schema Summary (`v1.1`)

### `records`

General health records.

Columns:

`record_type`, `value_text`, `value_num`, `unit`, `source_name`, `source_version`, `device`, `creation_date`, `start_date`, `end_date`, `dedupe_key`

Useful filters:

- `record_type`
- `source_name`
- `start_date`
- `(record_type, source_name, end_date)`

### `workouts`

Top-level workout sessions only (with units normalized to `min`, `km`, and `kcal` when recognized).

Columns:

`workout_type`, `duration`, `duration_unit`, `total_distance`, `total_distance_unit`, `total_energy_burned`, `total_energy_burned_unit`, `source_name`, `creation_date`, `start_date`, `end_date`, `dedupe_key`

Useful filters:

- `workout_type`
- `start_date`
- `(workout_type, source_name, end_date)`

### `ingest_runs`

Import history, counters, and CSV bundle fingerprints.

Columns:

`started_at`, `finished_at`, `input_path`, `records_inserted`, `workouts_inserted`, `records_skipped`, `errors_count`, `schema_version`, `bundle_fingerprint`

## SQL Safety

Read commands (`inspect`, `stats`, `query`) open DuckDB with `AccessMode::ReadOnly`, `enable_external_access = false`, and `enable_autoload_extension = false` — preventing both writes and file-reading / extension-loading table functions (such as `read_text`, `read_csv`, `read_parquet`, `glob`).

`ahr query` accepts:

- a single `SELECT`
- `WITH ... SELECT`
- standard read-only scalar functions such as `REPLACE(...)`

`ahr query` rejects:

- multiple statements
- mutating SQL such as `INSERT`, `UPDATE`, `DELETE`, `DROP`
- operational statements such as `PRAGMA`, `ATTACH`, `COPY`, `INSTALL`, `LOAD`
- external file/network table functions blocked by the read-only sandbox
- empty SQL or unterminated quotes/comments

The CLI does not support bind parameters. Write complete SQL with inline literals.

## Query Conventions

- Select only the columns needed.
- Add `ORDER BY` whenever recency, ranking, or chronology matters.
- Use explicit date predicates on `start_date` or `end_date`.
- Alias computed columns to stable names.
- Prefer UTC RFC3339 timestamps in predicates, for example `2024-03-01T00:00:00Z`.

Example:

```sql
SELECT record_type, value_num, unit, start_date
FROM records
WHERE record_type = 'HKQuantityTypeIdentifierStepCount'
ORDER BY start_date DESC
LIMIT 20
```
