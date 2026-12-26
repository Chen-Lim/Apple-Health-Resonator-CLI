---
name: apple-health-resonator
description: >
  Use this skill whenever a user wants to work with Apple Health data using the `ahr` CLI tool
  (Apple Health Resonator). This includes: importing Apple Health export files (`export.xml`,
  `export.zip`, or SimpleHealthExportCSV bundles) into a local DuckDB database, inspecting or
  summarizing what health data exists, querying records or workouts with SQL, or analyzing any
  Apple Health metrics such as steps, heart rate, workouts, sleep, or other HealthKit data types.

  Trigger this skill whenever you see: an Apple Health export file, a SimpleHealthExportCSV zip,
  references to `ahr` or `health_data.db`, requests to analyze personal health data from Apple
  devices, or any task involving HKQuantityTypeIdentifier or Apple Watch health metrics. Always
  use this skill before writing any `ahr` commands — it contains the exact schema, output
  formats, and safety rules enforced by the CLI.
---

# Apple Health Resonator CLI Skill

`ahr` is a local Rust CLI that imports Apple Health data into **DuckDB** and exposes a read-only
query interface designed for Agent use. Since v1.0.0 it also accepts SimpleHealthExportCSV
bundles and performs incremental ingest.

**Binary name:** `ahr`
**If not installed globally:** `cargo run -- <subcommand>` from the repo root
**Verify:** `ahr --help` / `ahr --version`

---

## Required Workflow

Always follow this sequence unless the user explicitly asks to skip a step:

1. **Confirm the DB path** — establish an explicit `--db` path before doing anything else.
2. **Ingest** — if the DB doesn't exist yet (or the user has a new bundle to import), run `ahr ingest` on the export file or bundle.
3. **Inspect** — run `ahr inspect` once to confirm what data is present and the date range.
4. **Stats** (optional) — run `ahr stats` when you need record volumes or top types quickly.
5. **Query** — run `ahr query` with a bounded, read-only SQL statement.

Never start with an unbounded `SELECT *` on an unfamiliar database.

---

## Subcommands

### `ahr ingest`

```bash
ahr ingest <PATH> [--db <DB>] [--log <PATH>] [--batch-size <N>] [--quiet] [--force]
```

`<PATH>` is auto-detected:

| Input shape | Detection | Path |
|---|---|---|
| `*.xml` | extension | Apple Health XML stream |
| `*.zip` containing `export.xml` / `导出.xml` | scans entries | Apple Health zip |
| `*.zip` containing `*_SimpleHealthExportCSV.csv` | scans entries | SimpleHealthExportCSV bundle (incremental) |
| Directory containing `*_SimpleHealthExportCSV.csv` | filesystem scan | Unpacked SimpleHealthExportCSV (incremental) |

Flags:

- `--db` default `./health_data.db`
- `--log` overrides the ingest-error JSONL path (default sits next to the DB and is lazily created only if at least one row fails normalization; `--log /dev/null` suppresses on Unix)
- `--batch-size` default `10000`
- `--quiet` suppresses the progress spinner and per-row warning logs
- `--force` (CSV path only) bypasses **both** the SHA-256 `bundle_fingerprint` guard and the 7-day watermark layer (`dedupe_key` still prevents duplicates)

**Incremental cascade for SimpleHealthExportCSV input** — three layers, all derived from data already in the DB:

1. **Bundle level**: computes a content SHA-256 `bundle_fingerprint` (`csv_zip:v1\0` or `csv_dir:v1\0`) and checks `ingest_runs`; on hit the whole archive is skipped immediately without inserting a zero-row audit entry.
2. **Row-level 7-day lookback watermark**: preloads per-`(type, source_name)` latest `end_date` once inside the transaction and skips rows with `end_date < max_end_date - 7 days` (strict `<`, chronological UTC comparison); rows within the 7-day window pass through for exact deduplication.
3. **`dedupe_key` PK safety net**: surviving rows go through staging → `INSERT WHERE NOT EXISTS` inside an explicit DuckDB transaction.

XML / Apple Health zip paths are **not** affected by the watermark layer — they always go straight to the dedupe-by-key path (inside the same transactional guarantee).

CSV-mode runs print one extra summary line:

```
Files: 108 | Rows skipped (watermark): 250477
```

When the bundle-level guard fires you'll see this on stderr:

```
Archive already imported (matched a prior successful ingest_runs entry). Pass --force to re-import.
```

### `ahr inspect`

```bash
ahr inspect --db <PATH>
```

Returns **pretty JSON** — use for orientation. See [Output Shapes](#output-shapes) below.

### `ahr stats`

```bash
ahr stats --db <PATH>
```

Returns **compact JSON** — use for fast summary checks before querying.

### `ahr query`

```bash
ahr query --db <PATH> --sql "<SQL>" [--limit <N>]
```

- Returns a compact **JSON array** of row objects.
- `--limit` default `1000`. Always add an explicit SQL `LIMIT` too — `--limit` caps rows fetched after execution starts, so a SQL `LIMIT` is better for performance.
- No bind parameters — write inline literals.
- Read-only enforced at both the SQL lexer and DuckDB engine levels. See [SQL Safety Rules](#sql-safety-rules).

---

## Output Shapes

Tracing logs are routed to `stderr` so `stdout` stays pure JSON.

### `inspect` output

```json
{
  "tables": ["ingest_runs", "records", "workouts"],
  "record_count": 123,
  "workout_count": 8,
  "date_range": { "start": "2024-01-01T00:00:00Z", "end": "2024-03-31T23:59:59Z" },
  "sources": ["Apple Watch", "iPhone"],
  "record_types": ["HKQuantityTypeIdentifierStepCount"]
}
```

### `stats` output

```json
{
  "total_records": 123,
  "total_workouts": 8,
  "top_types": [{"record_type": "HKQuantityTypeIdentifierStepCount", "count": 100}],
  "top_sources": [{"source_name": "Apple Watch", "count": 110}],
  "recent_activity": true
}
```

- `top_types` / `top_sources`: top 10 each.
- `recent_activity`: `true` if any `start_date` is within the last 30 days.

### `query` output

```json
[{"record_type": "HKQuantityTypeIdentifierStepCount", "value_num": 1234.0, "start_date": "2024-01-15T00:30:00Z"}]
```

- Always a JSON array (empty array `[]` for no results, never `null`).
- Preserves `SELECT` column order; duplicate column names are disambiguated (`col`, `col_2`, ...).
- `NULL` and non-finite floats (`NaN`, `Infinity`) → `null`; integers and `HUGEINT` fitting `i64` → JSON integer; `DOUBLE` and lossless `DECIMAL` → JSON number (high-precision `DECIMAL`/`HUGEINT` overflow → exact string); `DATE`/`TIMESTAMP`/`TIME`/`INTERVAL` → ISO/SQL strings; `BLOB` → lowercase hex.

---

## Database Schema (DuckDB `v1.1`)

> Legacy `v1.0` databases are rejected across all commands; remove the old `.db` file and re-run `ahr ingest`.

### `records`

| Column | Type | Notes |
|---|---|---|
| `record_type` | VARCHAR NOT NULL | e.g. `HKQuantityTypeIdentifierStepCount` |
| `value_text` | VARCHAR | raw value text; CSV category shorthands aligned to `HKCategoryValue*` |
| `value_num` | DOUBLE | finite numeric values only (`NaN`/`Inf` filtered to `NULL`) |
| `unit` | VARCHAR | e.g. `count`, `km`, `count/min` |
| `source_name` | VARCHAR | e.g. `Apple Watch` |
| `source_version` | VARCHAR | |
| `device` | VARCHAR | |
| `creation_date` | VARCHAR | UTC RFC3339 |
| `start_date` | VARCHAR NOT NULL | UTC RFC3339 (preserves non-zero fractional seconds) |
| `end_date` | VARCHAR NOT NULL | UTC RFC3339 (preserves non-zero fractional seconds) |
| `dedupe_key` | VARCHAR PRIMARY KEY | sha256 of `\x1f`-delimited `(type, source, start, end, canonical_value, unit)` |

**Index-backed filters:** `(record_type, start_date)`, `(source_name, start_date)`, `(record_type, source_name, end_date)`

### `workouts`

| Column | Type | Notes |
|---|---|---|
| `workout_type` | VARCHAR NOT NULL | e.g. `HKWorkoutActivityTypeRunning` |
| `duration` | DOUBLE | normalized to `min` when unit is recognized |
| `duration_unit` | VARCHAR | canonical `min` (or raw unknown unit) |
| `total_distance` | DOUBLE | normalized to `km` (backfilled from iOS 16+ `<WorkoutStatistics>` if absent on `<Workout>`) |
| `total_distance_unit` | VARCHAR | canonical `km` (or raw unknown unit) |
| `total_energy_burned` | DOUBLE | normalized to `kcal` (`Cal` = `kcal`, `cal` = `kcal/1000`, `kJ`/`J` converted; backfilled from `<WorkoutStatistics>`) |
| `total_energy_burned_unit` | VARCHAR | canonical `kcal` (or raw unknown unit) |
| `source_name` | VARCHAR | |
| `creation_date` | VARCHAR | UTC RFC3339 |
| `start_date` | VARCHAR NOT NULL | UTC RFC3339 |
| `end_date` | VARCHAR NOT NULL | UTC RFC3339 |
| `dedupe_key` | VARCHAR PRIMARY KEY | sha256 of `\x1f`-delimited `(workout_type, source_name, start_date, end_date)` |

**Index-backed filters:** `(workout_type, start_date)`, `(workout_type, source_name, end_date)`

> ⚠️ Only top-level workout fields (and `<WorkoutStatistics>` energy/distance totals) are stored. `WorkoutEvent`, `WorkoutRoute`, and `MetadataEntry` are not queryable.

### `ingest_runs`

Tracks import history: `started_at`, `finished_at`, `input_path`, `records_inserted`, `workouts_inserted`, `records_skipped`, `errors_count`, `schema_version`, `bundle_fingerprint`. The CSV bundle-level guard queries this table by `bundle_fingerprint`.

---

## SQL Safety Rules

Read commands (`inspect`, `stats`, `query`) open DuckDB in `READ_ONLY` mode with `enable_external_access = false` and `enable_autoload_extension = false` (blocking writes, extension loading, and file-reading table functions such as `read_text`, `read_csv`, `read_parquet`, `glob`). The CLI also validates SQL before execution:

**Allowed:**
- Single `SELECT` statement
- `WITH ... SELECT` (CTE resolving to a SELECT)
- Standard read-only scalar functions including `REPLACE(...)`

**Rejected:**
- Multiple statements (`SELECT 1; DROP TABLE records`)
- Non-read-only SQL (`INSERT`, `UPDATE`, `DELETE`, `DROP`, `PRAGMA`, `ATTACH`, `COPY`, `INSTALL`, `LOAD`, etc.)
- Empty SQL or unterminated string literals / identifiers / comments
- Anything whose first keyword is not `SELECT` or `WITH`

---

## Query Patterns

For more examples and edge cases, read → [`references/query-patterns.md`](references/query-patterns.md)

**Latest records of one type:**
```sql
SELECT record_type, value_num, unit, start_date, source_name
FROM records
WHERE record_type = 'HKQuantityTypeIdentifierStepCount'
ORDER BY start_date DESC
LIMIT 20
```

**Daily aggregate:**
```sql
SELECT substr(start_date, 1, 10) AS day, SUM(value_num) AS total_steps
FROM records
WHERE record_type = 'HKQuantityTypeIdentifierStepCount'
GROUP BY substr(start_date, 1, 10)
ORDER BY day DESC
LIMIT 30
```

**Recent workouts:**
```sql
SELECT workout_type, duration, duration_unit, total_distance, total_distance_unit, total_energy_burned, total_energy_burned_unit, start_date
FROM workouts
ORDER BY start_date DESC
LIMIT 20
```

**Date-filtered query:**
```sql
SELECT record_type, value_num, unit, start_date
FROM records
WHERE record_type = 'HKQuantityTypeIdentifierHeartRate'
  AND start_date >= '2024-03-01T00:00:00Z'
  AND start_date <  '2024-04-01T00:00:00Z'
ORDER BY start_date DESC
LIMIT 100
```

**Most recent ingest_runs (useful for confirming an incremental import landed):**
```sql
SELECT started_at, input_path, records_inserted, workouts_inserted, records_skipped, errors_count, schema_version, bundle_fingerprint
FROM ingest_runs
ORDER BY started_at DESC
LIMIT 5
```

---

## Time Format

All datetimes in the DB are **UTC RFC3339**: `2024-01-15T00:30:00Z` (with non-zero fractional seconds preserved when present in the input, e.g. `2024-01-15T00:30:00.123Z`).

Apple Health's original timezone-offset format (`2024-01-15 08:30:00 +0800`, with optional fractional seconds) is normalized on ingest. SimpleHealthExportCSV uses the same wire format and is normalized identically, so XML and CSV rows are directly comparable.

When writing date predicates, compare against UTC timestamps or ISO date prefixes (`substr(start_date, 1, 10)`). In DuckDB, `strftime` takes `(timestamp, format)` — e.g. `strftime(CAST(start_date AS TIMESTAMP), '%Y-W%W')`.

---

## Error Recovery

| Error message | Fix |
|---|---|
| `database file does not exist: ...` | Run `ahr ingest` first or verify `--db` path |
| `incompatible database schema (found v1.0, expected v1.1): please remove the database file and re-ingest` | Remove the legacy `v1.0` `.db` file and re-run `ahr ingest` |
| `database is not initialized with ahr schema v1.1 ...` | Run `ahr ingest` against this `--db` path |
| `multiple SQL statements are not allowed` | Remove everything after the first `;` |
| `only SELECT statements are allowed` | Rewrite as a single `SELECT` or `WITH ... SELECT` |
| `forbidden keyword in query: <KW>` | Remove mutating or operational keywords (`INSERT`, `DELETE`, `PRAGMA`, `ATTACH`, `COPY`, etc.) |
| `query must not be empty` | Provide a non-empty `SELECT` statement |
| `unsupported input format` | `ingest` only accepts `.xml`, `.zip`, or a directory of SimpleHealthExportCSV files |
| `zip archive ... contains neither an Apple Health export xml nor SimpleHealthExportCSV files` | The zip isn't a recognized bundle; verify its contents |
| stderr: `Archive already imported ...` | The CSV bundle's SHA-256 `bundle_fingerprint` was already imported. Add `--force` to re-import (bypasses fingerprint and 7-day watermark); otherwise this is the expected idempotent path |
| Empty result | Run `inspect` to check counts and date range; loosen date filters before assuming data is absent |

---

## What `ahr` Does NOT Do

- No GUI, no visualization, no cloud sync.
- No automatic SQL generation — you write the SQL.
- No embeddings or vector search.
- No nested workout details (`WorkoutEvent`, `WorkoutRoute`, `MetadataEntry`).
- No bind parameters in queries — use inline literals.
- No write-side SQL or external file access in `ahr query` — mutations only happen through `ahr ingest`.
