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

/// Восстановить БД из SQL-файла (dump или рукописный).
///
/// Атомарно: открывается одна транзакция, все стейтменты выполняются в ней,
/// коммит в конце. При любой ошибке — abort, БД остаётся в исходном состоянии.
///
/// Стейтменты разделяются по `;` в конце строки (наши дампы — один стейтмент на строку).
/// Строки, начинающиеся с `--` или пустые, игнорируются. Многострочные стейтменты
/// (TEXT с `\n`) поддерживаются: строки аккумулируются, пока не встретится `;`.
pub fn restore_database_from_file(
    db: &mut Database,
    path: &std::path::Path,
) -> anyhow::Result<usize> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {}", path.display(), e))?;

    // ---------- Разбить на стейтменты ----------
    let mut stmts: Vec<(usize, String)> = Vec::new(); // (start_line, sql)
    let mut buffer = String::new();
    let mut start_line = 0usize;
    for (lineno, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("--") {
            continue;
        }
        if buffer.is_empty() {
            start_line = lineno + 1;
        } else {
            buffer.push('\n');
        }
        buffer.push_str(trimmed);
        if trimmed.ends_with(';') {
            stmts.push((start_line, buffer.clone()));
            buffer.clear();
        }
    }
    if !buffer.is_empty() {
        anyhow::bail!(
            "unterminated statement starting at line {}: {}",
            start_line,
            buffer
        );
    }

    if stmts.is_empty() {
        return Ok(0);
    }

    // ---------- Атомарное выполнение ----------
    let mut active: Option<u64> = Some(db.begin().map_err(|e| anyhow::anyhow!("begin: {}", e))?);
    let mut count = 0usize;
    for (lineno, sql) in &stmts {
        let stmt = match treeql_storage::sql::parse(sql) {
            Ok(s) => s,
            Err(e) => {
                if let Some(t) = active.take() {
                    let _ = db.abort(t);
                }
                anyhow::bail!("line {}: parse error: {}", lineno, e);
            }
        };
        if let Err(e) =
            treeql_storage::sql::executor::execute_parsed(db, stmt, &mut active)
        {
            if let Some(t) = active.take() {
                let _ = db.abort(t);
            }
            anyhow::bail!("line {}: exec error: {}", lineno, e);
        }
        count += 1;
    }
    if let Some(t) = active.take() {
        db.commit(t).map_err(|e| anyhow::anyhow!("commit: {}", e))?;
    }
    Ok(count)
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

    #[test]
    fn restore_empty_file() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.sql");
        std::fs::write(&path, "").unwrap();
        let n = restore_database_from_file(&mut db, &path).unwrap();
        assert_eq!(n, 0);
        assert!(db.list_tables().unwrap().is_empty());
    }

    #[test]
    fn restore_ignores_comments() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("comments.sql");
        std::fs::write(
            &path,
            "-- this is a comment\n\nCREATE TABLE t (id INTEGER);\n-- another\n",
        ).unwrap();
        let n = restore_database_from_file(&mut db, &path).unwrap();
        assert_eq!(n, 1);
        assert!(db.get_table("t").unwrap().is_some());
    }

    #[test]
    fn restore_roundtrip_via_file() {
        let (_d1, data1, wal1) = setup();
        let mut db1 = Database::open(&data1, &wal1).unwrap();
        execute(&mut db1, "CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        execute(&mut db1, "INSERT INTO users (name) VALUES ('alice')").unwrap();
        execute(&mut db1, "INSERT INTO users (name) VALUES ('bob')").unwrap();
        execute(&mut db1, "CREATE UNIQUE INDEX ux ON users (id)").unwrap();

        let dump = dump_database(&mut db1).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dump.sql");
        std::fs::write(&path, &dump).unwrap();

        let (_d2, data2, wal2) = setup();
        let mut db2 = Database::open(&data2, &wal2).unwrap();
        let n = restore_database_from_file(&mut db2, &path).unwrap();
        assert!(n > 0);

        let r1 = execute(&mut db1, "SELECT * FROM users ORDER BY id").unwrap();
        let r2 = execute(&mut db2, "SELECT * FROM users ORDER BY id").unwrap();
        assert_eq!(r1.columns, r2.columns);
        assert_eq!(r1.rows, r2.rows);
    }

    #[test]
    fn restore_atomic_on_error() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.sql");
        // 1-й стейтмент валидный, 2-й — синтаксически ошибочный.
        std::fs::write(
            &path,
            "CREATE TABLE t (id INTEGER);\nTHIS IS NOT SQL;\n",
        ).unwrap();
        let r = restore_database_from_file(&mut db, &path);
        assert!(r.is_err(), "expected error, got {:?}", r);
        // Первый CREATE TABLE должен был откатиться.
        assert!(
            db.list_tables().unwrap().is_empty(),
            "restore must be atomic: no tables should remain"
        );
    }

    #[test]
    fn restore_multiline_statement() {
        let (_d, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi.sql");
        // Стейтмент разбит на две строки; `;` только в конце.
        std::fs::write(
            &path,
            "CREATE TABLE t (\nid INTEGER,\nname TEXT\n);\nINSERT INTO t VALUES (1, 'x');\n",
        ).unwrap();
        let n = restore_database_from_file(&mut db, &path).unwrap();
        assert_eq!(n, 2);
        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0], vec![Value::U64(1), Value::Text("x".into())]);
    }
}