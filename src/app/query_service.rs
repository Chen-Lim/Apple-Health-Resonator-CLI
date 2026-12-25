use anyhow::Result;
use serde_json::{Map, Value};

use crate::domain::QueryConfig;
use crate::storage::connection::open_db_ro;
use crate::storage::query::run_select_query;
use crate::storage::schema::ensure_schema_v1_1;

pub fn run_query(config: QueryConfig) -> Result<Vec<Map<String, Value>>> {
    let conn = open_db_ro(&config.db_path)?;
    ensure_schema_v1_1(&conn)?;
    run_select_query(&conn, &config.sql, config.limit)
}
