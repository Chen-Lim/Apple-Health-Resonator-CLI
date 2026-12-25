use std::path::Path;

use anyhow::{bail, Context, Result};
use duckdb::{AccessMode, Config, Connection};

pub fn open_db_rw(path: &Path) -> Result<Connection> {
    Connection::open(path)
        .with_context(|| format!("failed to open DuckDB database at {}", path.display()))
}

pub fn open_db_ro(path: &Path) -> Result<Connection> {
    if !path.exists() {
        bail!("database file does not exist: {}", path.display());
    }
    let config = Config::default()
        .access_mode(AccessMode::ReadOnly)?
        .enable_external_access(false)?
        .enable_autoload_extension(false)?;
    Connection::open_with_flags(path, config).with_context(|| {
        format!(
            "failed to open DuckDB database in read-only mode at {}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn open_db_ro_fails_without_creating_missing_file() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("missing.db");

        let err = open_db_ro(&db_path).unwrap_err();
        assert!(
            err.to_string().contains("database file does not exist"),
            "unexpected error: {err}"
        );
        assert!(
            !db_path.exists(),
            "open_db_ro must not create a missing database file"
        );
    }

    #[test]
    fn open_db_ro_enforces_readonly_and_disables_external_access() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("health.db");
        let secret_file = dir.path().join("secret.txt");
        std::fs::write(&secret_file, "top-secret-data").unwrap();

        {
            let rw = open_db_rw(&db_path).unwrap();
            rw.execute_batch("CREATE TABLE items (id INTEGER); INSERT INTO items VALUES (42);")
                .unwrap();
        }

        let ro1 = open_db_ro(&db_path).unwrap();
        let ro2 = open_db_ro(&db_path).unwrap();

        // Concurrent read-only queries succeed.
        let v1: i32 = ro1
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        let v2: i32 = ro2
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(v1, 42);
        assert_eq!(v2, 42);

        // Writes are rejected at the DuckDB engine level.
        assert!(ro1.execute("INSERT INTO items VALUES (99)", []).is_err());
        assert!(ro1.execute("CREATE TABLE hacked (x INTEGER)", []).is_err());

        // External file reads are rejected at the DuckDB engine level.
        let escaped_path = secret_file.to_string_lossy().replace('\'', "''");
        let read_text_sql = format!("SELECT content FROM read_text('{escaped_path}')");
        assert!(ro1
            .query_row(&read_text_sql, [], |row| row.get::<_, String>(0))
            .is_err());
    }
}
