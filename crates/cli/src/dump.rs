//! Логический дамп БД в SQL-текст.
//!
//! Формат: CREATE TABLE / INSERT (явный список колонок) / CREATE INDEX.
//! ID для AUTO_INCREMENT пишутся явно — при restore значения сохраняются.

use treeql_storage::database::{ColumnType, Database};
use treeql_storage::sql::executor::{decode_row, Value};

pub fn dump_database(db: &mut Database) -> anyhow::Result<String> {
    let mut out = String::new();
    out.push_str("-- TreeQL dump\n");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    out.push_str(&format!("-- Generated (unix): {}\n\n", now));

    let tables = db.list_tables()?;
    for meta in &tables {
        // ---------- CREATE TABLE ----------
        out.push_str(&format!("CREATE TABLE {} (", meta.name));
        for (i, col) in meta.columns.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let kind = match col.kind {
                ColumnType::U64 => "INTEGER",
                ColumnType::I64 => "INTEGER",
                ColumnType::Text => "TEXT",
            };
            out.push_str(&format!("{} {}", col.name, kind));
            if col.auto_increment {
                out.push_str(" AUTOINCREMENT");
            }
        }
        out.push_str(");\n");

        // ---------- INSERT (с явным списком колонок) ----------
        if !meta.columns.is_empty() {
            let col_list = meta
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let rows = db.scan_rows(&meta.name)?;
            for (_, bytes) in rows {
                let vals = decode_row(&bytes, &meta.columns)?;
                out.push_str(&format!(
                    "INSERT INTO {} ({}) VALUES (",
                    meta.name, col_list
                ));
                for (i, v) in vals.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&value_to_sql(v));
                }
                out.push_str(");\n");
            }
        }

        // ---------- CREATE INDEX ----------
        for idx in &meta.indexes {
            let unique = if idx.unique { "UNIQUE " } else { "" };
            out.push_str(&format!(
                "CREATE {}INDEX {} ON {} ({});\n",
                unique, idx.name, meta.name, idx.column
            ));
        }
        out.push('\n');
    }
    Ok(out)
}

fn value_to_sql(v: &Value) -> String {
    match v {
        Value::U64(n) => n.to_string(),
        Value::I64(n) => n.to_string(),
        Value::F64(n) => n.to_string(),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Null => "NULL".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use treeql_storage::sql::executor::execute;
    use treeql_storage::sql::parse;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data.db");
        let wal = dir.path().join("wal.log");
        (dir, data, wal)
    }

    #[test]
    fn dump_empty_db() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let out = dump_database(&mut db).unwrap();
        assert!(out.contains("-- TreeQL dump"));
        assert!(!out.contains("CREATE TABLE"));
    }

    #[test]
    fn dump_create_table() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        let out = dump_database(&mut db).unwrap();
        assert!(out.contains("CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT);"));
    }

    #[test]
    fn dump_inserts_rows() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO users VALUES (1, 'alice')").unwrap();
        execute(&mut db, "INSERT INTO users VALUES (2, 'bob')").unwrap();
        let out = dump_database(&mut db).unwrap();
        assert!(out.contains("INSERT INTO users (id, name) VALUES (1, 'alice');"));
        assert!(out.contains("INSERT INTO users (id, name) VALUES (2, 'bob');"));
    }

    #[test]
    fn dump_text_quoting() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 'it''s')").unwrap();
        let out = dump_database(&mut db).unwrap();
        // Внутри дампа текст 'it''s' экранируется: 'it''''s'
        assert!(out.contains("'it''s'"), "dump was: {}", out);
    }

    #[test]
    fn dump_with_index() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE UNIQUE INDEX ux ON t (id)").unwrap();
        let out = dump_database(&mut db).unwrap();
        assert!(out.contains("CREATE UNIQUE INDEX ux ON t (id);"));
    }

    #[test]
    fn dump_parses_back() {
        // Каждая непустая строка дампа (не комментарий) должна парситься.
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO users (name) VALUES ('alice')").unwrap();
        execute(&mut db, "INSERT INTO users (name) VALUES ('bob')").unwrap();
        execute(&mut db, "CREATE INDEX idx_users_id ON users (id)").unwrap();
        let out = dump_database(&mut db).unwrap();
        for line in out.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("--") {
                continue;
            }
            parse(line).unwrap_or_else(|e| panic!("dump line failed to parse: {}\n{}", line, e));
        }
    }

    #[test]
    fn dump_roundtrip_preserves_data() {
        // Полный roundtrip: dump → выполнить в чистой БД → сравнить.
        let (_d1, data1, wal1) = setup();
        let (_d2, data2, wal2) = setup();
        let mut db1 = Database::open(&data1, &wal1).unwrap();
        execute(&mut db1, "CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        execute(&mut db1, "INSERT INTO users (name) VALUES ('alice')").unwrap();
        execute(&mut db1, "INSERT INTO users (name) VALUES ('bob')").unwrap();
        let dump = dump_database(&mut db1).unwrap();

        let mut db2 = Database::open(&data2, &wal2).unwrap();
        for line in dump.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("--") {
                continue;
            }
            execute(&mut db2, line).unwrap_or_else(|e| panic!("restore failed on: {}\n{}", line, e));
        }

        let r1 = execute(&mut db1, "SELECT * FROM users ORDER BY id").unwrap();
        let r2 = execute(&mut db2, "SELECT * FROM users ORDER BY id").unwrap();
        assert_eq!(r1.columns, r2.columns);
        assert_eq!(r1.rows, r2.rows);
    }
}