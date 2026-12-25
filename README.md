[![CI](https://github.com/Chen-Lim/Apple-Health-Resonator-CLI/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Chen-Lim/Apple-Health-Resonator-CLI/actions/workflows/ci.yml?query=branch%3Amain)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust Version](https://img.shields.io/badge/rust-2021-blue.svg)](https://www.rust-lang.org/)

If you are AI Agent, this is for you [AI Agent Guide](./AGENTS.md)

[中文说明](#中文说明) | [English](#english) | [AI Agent Guide](./AGENTS.md)

## 中文说明

### 项目简介

**Apple Health Resonator (`ahr`)** 是一个本地优先的命令行工具，用于将 Apple Health 数据导入 **DuckDB**，并通过受控的只读接口进行检查、统计和查询。它接受两类输入：

- Apple Health 官方导出的 `export.xml` / `export.zip`（含 iOS 16+ `<WorkoutStatistics>` 与中文 `导出.xml`）
- iOS app **SimpleHealthExportCSV** 导出的 zip 包及其解压目录（自动识别并做事务化增量导入）

适合两类场景：

- 个人在本地整理和分析健康数据
- AI Agent 在受控边界内读取和查询数据库

### 核心特性

- **本地处理**：不依赖云端服务，数据始终保留在本机。
- **流式导入与事务保护**：流式解析大型 `export.xml`、`export.zip` 与 `SimpleHealthExportCSV` zip，单次导入封装在 DuckDB 事务内，失败自动回滚。
- **稳定 Schema (`v1.1`)**：生成可预测的 DuckDB 结构，保留 workout 距离/能量单位并统一标准化为 `min`/`km`/`kcal`。
- **跨源去重与时间标准化**：XML 与 CSV 共享一致的 `dedupe_key`、类别枚举值与 UTC RFC3339 时间格式。
- **三层增量导入**：兼容 `SimpleHealthExportCSV` zip / 解压目录，依次通过 SHA-256 `bundle_fingerprint`、按 `(type, source_name)` 的 7 天回看水位线与 `dedupe_key` 主键去重，详见 [`docs/incremental-ingest.md`](./docs/incremental-ingest.md)。
- **面向 Agent 的输出**：`inspect` 提供格式化 JSON，`stats` 和 `query` 提供紧凑 JSON；`query` 保留 `SELECT` 列顺序并正确序列化衍生 DuckDB 类型，日志输出到 `stderr` 以保持 `stdout` 纯净。
- **多层只读查询防护**：在 DuckDB 引擎层强制只读并禁用外部文件/扩展访问，结合词法级 SQL 校验阻止写入、多语句及 `ATTACH`/`PRAGMA`/`read_text` 等越权访问。

### 安装

目前发布的预编译二进制面向 **Apple Silicon macOS**。

**Homebrew**

```bash
brew install Chen-Lim/tap/ahr
```

**手动下载**

从 [Releases](https://github.com/Chen-Lim/Apple-Health-Resonator-CLI/releases) 下载对应版本的 Apple Silicon 二进制文件，并将其加入 `PATH`。

**源码编译**

```bash
cargo build --release
./target/release/ahr --help
```

### 快速开始

1. 首次导入：用 Apple Health 官方 `export.zip` 一次性建库：

```bash
ahr ingest /path/to/export.zip --db ./health_data.db --log ./health_data.ingest-errors.jsonl
```

2. 日常增量：把 SimpleHealthExportCSV 导出的 zip 直接喂给同一个 DB，重复执行即可——已存在的数据会被自动跳过：

```bash
ahr ingest ./HealthAll_2026-04-26_xx-xx_SimpleHealthExportCSV.zip --db ./health_data.db
```

3. 查看数据库摘要：

```bash
ahr inspect --db ./health_data.db
```

4. 执行只读 SQL 查询：

```bash
ahr query --db ./health_data.db --sql "SELECT record_type, value_num, start_date FROM records ORDER BY start_date DESC LIMIT 20" --limit 20
```

### CLI 概览

```bash
ahr ingest <PATH> [--db <DB>] [--log <PATH>] [--batch-size <N>] [--quiet] [--force]
ahr inspect --db <DB>
ahr stats   --db <DB>
ahr query   --db <DB> --sql "<SQL>" [--limit <N>]
```

- `<PATH>` 接受：`*.xml`、`*.zip`（官方导出或 SimpleHealthExportCSV bundle，后缀大小写不敏感）、或解压后的 SimpleHealthExportCSV 目录。
- `--force`：对 SimpleHealthExportCSV 输入同时跳过 `bundle_fingerprint` 重复包检测与 7 天水位线过滤（仍由 `dedupe_key` 主键防止重复写入）。
- 默认数据库路径为 `./health_data.db`，默认 batch size `10000`，`query` 默认 `--limit 1000`；错误日志仅在实际出现解析错误时惰性创建。
- 增量导入与 `v1.0` → `v1.1` 重建说明见 [`docs/incremental-ingest.md`](./docs/incremental-ingest.md)。

### 数据模型 (`v1.1`)

- `records`：一般健康记录，例如步数、心率、睡眠等。
- `workouts`：顶层 workout 会话数据（含 `total_distance_unit`、`total_energy_burned_unit`）。
- `ingest_runs`：每次导入的元数据、计数信息与 `bundle_fingerprint`。

> 注意：Schema `v1.1` 不兼容旧版 `v1.0` 数据库；如打开旧库将提示删除旧 `.db` 文件后重新 `ahr ingest`。

更完整的 Agent 使用约束、输出格式和 schema 说明见 [AGENTS.md](./AGENTS.md)。

## English

### Overview

**Apple Health Resonator (`ahr`)** is a local-first CLI for importing Apple Health data into DuckDB and querying it through a controlled, read-only interface. It accepts two kinds of input:

- Apple Health's official `export.xml` / `export.zip` (including iOS 16+ `<WorkoutStatistics>` and Chinese `导出.xml`)
- The zip bundles (and unpacked directories) produced by the iOS app **SimpleHealthExportCSV** — auto-detected and ingested incrementally inside transactions

It is suitable for:

- individuals exploring their own health data locally
- AI agents that need a bounded, predictable database workflow

### Features

- **Local-first**: no cloud sync; data stays on the machine.
- **Streaming ingestion & transactions**: stream-parses large `export.xml`, `export.zip`, and `SimpleHealthExportCSV` zip bundles inside an explicit DuckDB transaction with automatic rollback on failure.
- **Stable schema (`v1.1`)**: writes to a predictable DuckDB structure with workout distance/energy unit columns normalized to `min`/`km`/`kcal`.
- **Cross-source deduplication & normalization**: consistent `dedupe_key`, aligned `HKCategoryValue*` enums, and UTC RFC3339 timestamps across XML and CSV.
- **Three-layer incremental ingest**: reads SimpleHealthExportCSV bundles (zip or unpacked directory) with SHA-256 `bundle_fingerprint`, per-`(type, source_name)` 7-day lookback watermarks, and `dedupe_key` primary keys — see [`docs/incremental-ingest.md`](./docs/incremental-ingest.md).
- **Agent-oriented output**: `inspect` returns pretty JSON; `stats` and `query` return compact JSON; `query` preserves `SELECT` column order and accurately serializes derived DuckDB types, while tracing logs go to `stderr` so `stdout` stays clean.
- **Defense-in-depth read-only sandbox**: opens read commands in DuckDB `READ_ONLY` mode with external access and extension autoloading disabled, paired with a hardened SQL lexer blocking writes, multi-statement input, `ATTACH`, `PRAGMA`, and `read_text`.

### Installation

Prebuilt binaries are currently provided for **Apple Silicon macOS**.

**Homebrew**

```bash
brew install Chen-Lim/tap/ahr
```

**Manual download**

Download the appropriate Apple Silicon binary from [Releases](https://github.com/Chen-Lim/Apple-Health-Resonator-CLI/releases) and add it to your `PATH`.

**Build from source**

```bash
cargo build --release
./target/release/ahr --help
```

### Quick Start

1. Backfill: ingest the official Apple Health `export.zip` once to seed the DB:

```bash
ahr ingest /path/to/export.zip --db ./health_data.db --log ./health_data.ingest-errors.jsonl
```

2. Daily incremental: feed SimpleHealthExportCSV bundles into the same DB — re-running the same command is safe; already-imported bundles and rows are skipped automatically:

```bash
ahr ingest ./HealthAll_2026-04-26_xx-xx_SimpleHealthExportCSV.zip --db ./health_data.db
```

3. Inspect database coverage:

```bash
ahr inspect --db ./health_data.db
```

4. Run a read-only SQL query:

```bash
ahr query --db ./health_data.db --sql "SELECT record_type, value_num, start_date FROM records ORDER BY start_date DESC LIMIT 20" --limit 20
```

### CLI Summary

```bash
ahr ingest <PATH> [--db <DB>] [--log <PATH>] [--batch-size <N>] [--quiet] [--force]
ahr inspect --db <DB>
ahr stats   --db <DB>
ahr query   --db <DB> --sql "<SQL>" [--limit <N>]
```

- `<PATH>` accepts: `*.xml`, `*.zip` (Apple Health official **or** SimpleHealthExportCSV bundle, case-insensitive extensions), or an unpacked SimpleHealthExportCSV directory.
- `--force`: for SimpleHealthExportCSV input, bypasses **both** the SHA-256 `bundle_fingerprint` guard and the 7-day watermark layer (`dedupe_key` still prevents duplicate rows).
- Defaults: DB path `./health_data.db`, batch size `10000`, `query --limit 1000`. Error logs are created lazily only when invalid rows occur.
- See [`docs/incremental-ingest.md`](./docs/incremental-ingest.md) for the incremental ingest design and `v1.0` -> `v1.1` rebuild notes.

### Data Model (`v1.1`)

- `records`: general health records such as steps, heart rate, and sleep metrics.
- `workouts`: top-level workout session data (including `total_distance_unit` and `total_energy_burned_unit`).
- `ingest_runs`: metadata, counters, and `bundle_fingerprint` for each ingestion run.

> Note: Schema `v1.1` rejects legacy `v1.0` databases with an actionable rebuild message; remove the old `.db` file and re-run `ahr ingest`.

For exact agent operating rules, output shapes, SQL safety rules, and schema details, see [AGENTS.md](./AGENTS.md).

## AI Agent Guide

Agent-specific operating rules, output contracts, and query patterns are documented in [AGENTS.md](./AGENTS.md).
