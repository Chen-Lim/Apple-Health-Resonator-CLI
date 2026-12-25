use anyhow::Result;

use crate::domain::{InspectConfig, InspectSummary};
use crate::storage::connection::open_db_ro;
use crate::storage::query::fetch_inspect_summary;
use crate::storage::schema::ensure_schema_v1_1;

pub fn run_inspect(config: InspectConfig) -> Result<InspectSummary> {
    let conn = open_db_ro(&config.db_path)?;
    ensure_schema_v1_1(&conn)?;
    fetch_inspect_summary(&conn)
}
