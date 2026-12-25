use anyhow::Result;

use crate::domain::{StatsConfig, StatsSummary};
use crate::storage::connection::open_db_ro;
use crate::storage::query::fetch_stats_summary;
use crate::storage::schema::ensure_schema_v1_1;

pub fn run_stats(config: StatsConfig) -> Result<StatsSummary> {
    let conn = open_db_ro(&config.db_path)?;
    ensure_schema_v1_1(&conn)?;
    fetch_stats_summary(&conn)
}
