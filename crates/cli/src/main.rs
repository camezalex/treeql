//! TreeQL CLI — командная строка для работы с базой.
//!
//! Запуск:
//!   cargo run -p treeql-cli --bin treeql
//!   cargo run -p treeql-cli --bin treeql -- --db mydata.db
//!   cargo run -p treeql-cli --bin treeql -- -e "SELECT * FROM users"
//!
//! В интерактивном режиме:
//!   treeql> CREATE TABLE users (id INTEGER, name TEXT);
//!   treeql> INSERT INTO users VALUES (1, 'alice');
//!   treeql> SELECT * FROM users;

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use treeql_storage::database::Database;
use treeql_storage::sql::{execute, execute_parsed, parse, QueryResult, SqlError};
use treeql_storage::TxnId;
mod remote;
mod dump;
use remote::RemoteBackend;


fn main() {
    let mut db_path = PathBuf::from("treeql.db");
    let mut execute_sql: Option<String> = None;
    let mut connect_addr: Option<String> = None;
    let mut dump_flag = false;
    let mut restore_file: Option<std::path::PathBuf> = None;
    let mut output_file: Option<std::path::PathBuf> = None;

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dump" => { dump_flag = true; }
            "--db" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --db requires a path");
                    std::process::exit(1);
                }
                db_path = PathBuf::from(&args[i]);
            }
            "-e" | "--execute" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --execute requires SQL");
                    std::process::exit(1);
                }
                execute_sql = Some(args[i].clone());
            }
            "--connect" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --connect requires addr:port");
                    std::process::exit(1);
                }
                connect_addr = Some(args[i].clone());
            }
            "-f" | "--from-file" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("-f requires a file path");
                    std::process::exit(1);
                }
                restore_file = Some(std::path::PathBuf::from(&args[i]));
            }
            "-h" | "--help" => {
                print_help();
                return;
            }
            "-o" | "--output" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("-o requires a file path");
                    std::process::exit(1);
                }
                output_file = Some(std::path::PathBuf::from(&args[i]));
            }
            other => {
                eprintln!("unknown argument: {}", other);
                eprintln!("try: treeql --help");
                std::process::exit(1);
            }
        }
        i += 1;
    }

    if let Some(addr) = connect_addr {
        // --- Remote mode ---
        let mut backend = match RemoteBackend::connect(&addr) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("error: cannot connect to {}: {}", addr, e);
                std::process::exit(1);
            }
        };
        if let Some(sql) = execute_sql {
            let ok = run_one_shot_remote(&mut backend, &sql);
            backend.quit();
            if !ok { std::process::exit(1); }
            return;
        }
        println!("TreeQL {} — подключено к {}", env!("CARGO_PKG_VERSION"), addr);
        println!("Введите .help для справки, .quit для выхода.");
        interactive_loop_remote(&mut backend);
        backend.quit();
        return;
    }
    if restore_file.is_some() && dump_flag {
        eprintln!("--from-file and --dump are mutually exclusive");
        std::process::exit(1);
    }
    if restore_file.is_some() && connect_addr.is_some() {
       eprintln!("--from-file not supported with --connect");
       std::process::exit(1);
    }
    if restore_file.is_some() && execute_sql.is_some() {
        eprintln!("--from-file and -e are mutually exclusive");
        std::process::exit(1);
    }
    if dump_flag && connect_addr.is_some() {
        eprintln!("--dump not supported with --connect (use local mode)");
        std::process::exit(1);
    }
    if output_file.is_some() && !dump_flag {
        eprintln!("-o/--output requires --dump");
        std::process::exit(1);
    }

    // --- Local mode (как было) ---
    let wal_path = db_path.with_extension("wal");
    let mut db = match Database::open(&db_path, &wal_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: failed to open database: {}", e);
            std::process::exit(1);
        }
    };



    if dump_flag {
        match dump::dump_database(&mut db) {
            Ok(s) => {
                if let Some(path) = &output_file {
                    if let Err(e) = std::fs::write(path, s.as_bytes()) {
                        eprintln!("cannot write {}: {}", path.display(), e);
                        std::process::exit(1);
                    }
                    eprintln!("Dumped to {}", path.display());
                } else {
                    print!("{}", s);
                }
                return;
            }
            Err(e) => {
                eprintln!("dump failed: {}", e);
                std::process::exit(1);
            }
        }
    }
    if let Some(path) = restore_file {
        match dump::restore_database_from_file(&mut db, &path) {
            Ok(n) => {
                println!("Restored {} statement(s) from {}", n, path.display());
                return;
            }
            Err(e) => {
                eprintln!("restore failed: {}", e);
                std::process::exit(1);
            }
        }
    }

    if let Some(sql) = execute_sql {
        let ok = run_one_shot(&mut db, &sql);
        flush_on_exit(&mut db);
        if !ok { std::process::exit(1); }
        return;
    }

    println!("TreeQL {} — база: {:?}", env!("CARGO_PKG_VERSION"), db_path);
    println!("Введите .help для справки, .quit для выхода.");
    interactive_loop(&mut db);
    flush_on_exit(&mut db);
}

fn interactive_loop(db: &mut Database) {
    let stdin = io::stdin();
    let mut buf = String::new();
    let mut active_txn: Option<TxnId> = None;
    loop {
        if buf.is_empty() {
            print!("treeql> ");
        } else {
            print!("    ...> ");
        }
        if io::stdout().flush().is_err() {
            break;
        }

        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => break,
        }

        // Мета-команды работают только если буфер пуст
        // (иначе `;` в SQL-строке может быть случайно перехвачен)
        if buf.is_empty() {
            // Отрезаем хвостовую ';' — .schema users; должно работать
            let trimmed = line.trim().trim_end_matches(';').trim();
            if trimmed.is_empty() {
                continue;
            }
            match trimmed {
                ".quit" | ".exit" => break,
                ".help" => { print_repl_help(); continue; }
                ".tables" => { list_tables(db); continue; }
                _ if trimmed.starts_with(".schema ") => {
                    let name = trimmed[".schema ".len()..].trim();
                    show_schema(db, name);
                    continue;
                }
                _ => {}
            }
        }

        buf.push_str(&line);

        if statement_complete(&buf) {
            let sql = std::mem::take(&mut buf);
            let sql = sql.trim();
            if !sql.is_empty() {
                let _ = run_in_repl(db, sql, &mut active_txn);
            }
        }
    }
    if let Some(t) = active_txn.take() {
        eprintln!("warning: aborting uncommitted transaction");
        let _ = db.abort(t);
    }
}

/// Разбить текст на отдельные statements по `;` вне строковых литералов.
fn split_statements(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            if in_string && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                current.push_str("''");
                i += 2;
                continue;
            }
            in_string = !in_string;
            current.push('\'');
            i += 1;
        } else if b == b';' && !in_string {
            let t = current.trim().to_string();
            if !t.is_empty() { out.push(t); }
            current.clear();
            i += 1;
        } else {
            current.push(b as char);
            i += 1;
        }
    }
    let t = current.trim().to_string();
    if !t.is_empty() { out.push(t); }
    out
}

fn run_one_shot_remote(backend: &mut RemoteBackend, sql: &str) -> bool {
    for stmt in split_statements(sql) {
        match backend.run_sql(&stmt) {
            Ok(r) => print_result(&r),
            Err(e) => {
                eprintln!("SQL error: {}", e);
                return false;
            }
        }
    }
    true
}

fn interactive_loop_remote(backend: &mut RemoteBackend) {
    let stdin = io::stdin();
    let mut buf = String::new();
    loop {
        if buf.is_empty() {
            print!("treeql> ");
        } else {
            print!("    ...> ");
        }
        if io::stdout().flush().is_err() { break; }

        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }

        if buf.is_empty() {
            let trimmed = line.trim().trim_end_matches(';').trim();
            if trimmed.is_empty() { continue; }
            match trimmed {
                ".quit" | ".exit" => break,
                ".help" => { print_repl_help(); continue; }
                ".tables" => {
                    match backend.list_tables() {
                        Ok(t) => println!("{}", remote::format_tables(&t)),
                        Err(e) => eprintln!("error: {}", e),
                    }
                    continue;
                }
                _ if trimmed.starts_with(".schema ") => {
                    let name = trimmed[".schema ".len()..].trim();
                    match backend.get_schema(name) {
                        Ok(s) => print!("{}", remote::format_schema(&s)),
                        Err(e) => eprintln!("error: {}", e),
                    }
                    continue;
                }
                _ => {}
            }
        }

        buf.push_str(&line);
        if statement_complete(&buf) {
            let sql = std::mem::take(&mut buf);
            let sql = sql.trim();
            if sql.is_empty() { continue; }
            // Обработка BEGIN/COMMIT/ROLLBACK
            let upper = sql.trim_end_matches(';').trim().to_ascii_uppercase();
            match upper.as_str() {
                "BEGIN" => {
                    match backend.begin() {
                        Ok(()) => println!("BEGIN"),
                        Err(e) => eprintln!("SQL error: {}", e),
                    }
                    continue;
                }
                "COMMIT" => {
                    match backend.commit() {
                        Ok(()) => println!("COMMIT"),
                        Err(e) => eprintln!("SQL error: {}", e),
                    }
                    continue;
                }
                "ROLLBACK" => {
                    match backend.rollback() {
                        Ok(()) => println!("ROLLBACK"),
                        Err(e) => eprintln!("SQL error: {}", e),
                    }
                    continue;
                }
                _ => {}
            }
            match backend.run_sql(sql) {
                Ok(r) => print_result(&r),
                Err(e) => eprintln!("SQL error: {}", e),
            }
        }
    }

    if backend.in_txn {
        eprintln!("warning: aborting uncommitted transaction");
        let _ = backend.rollback();
    }
}

/// Возвращает true, если в буфере есть `;` вне одинарных кавычек.
/// Поддерживает SQL-экранирование `''` внутри строки.
fn statement_complete(buf: &str) -> bool {
    let bytes = buf.as_bytes();
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                if in_string && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 1; // пропускаем экранированную кавычку
                } else {
                    in_string = !in_string;
                }
            }
            b';' if !in_string => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn format_sql_error(e: &SqlError) -> String {
    match e {
        SqlError::Lex(m) => format!("SQL error (lexer): {}", m),
        SqlError::Parse(m) => format!("SQL error (parser): {}", m),
        SqlError::Execution(m) => format!("SQL error: {}", m),
        SqlError::Database(e) => format!("database error: {}", e),
    }
}

fn run_one_shot(db: &mut Database, sql: &str) -> bool {
    for stmt in split_statements(sql) {
        match execute(db, &stmt) {
            Ok(r) => print_result(&r),
            Err(e) => {
                eprintln!("{}", format_sql_error(&e));
                return false;
            }
        }
    }
    true
}

fn run_in_repl(db: &mut Database, sql: &str, active_txn: &mut Option<TxnId>) -> bool {
    let sql = sql.trim().trim_end_matches(';').trim();
    if sql.is_empty() { return true; }
    let stmt = match parse(sql) {
        Ok(s) => s,
        Err(e) => { eprintln!("{}", format_sql_error(&e)); return false; }
    };
    match execute_parsed(db, stmt, active_txn) {
        Ok(r) => { print_result(&r); true }
        Err(e) => { eprintln!("{}", format_sql_error(&e)); false }
    }
}

fn print_result(result: &QueryResult) {
    if let Some(msg) = &result.message {
        println!("{}", msg);
        return;
    }
    if result.columns.is_empty() {
        println!("(empty result)");
        return;
    }

    let mut widths: Vec<usize> = result.columns.iter().map(|c| c.len()).collect();
    for row in &result.rows {
        for (i, v) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(v.to_string().len());
            }
        }
    }

    let separator: String = widths
        .iter()
        .map(|w| format!("+{}", "-".repeat(w + 2)))
        .collect::<String>()
        + "+";

    println!("{}", separator);
    let header: String = result
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!("| {:<w$} ", c, w = widths[i]))
        .collect::<String>()
        + "|";
    println!("{}", header);
    println!("{}", separator);

    for row in &result.rows {
        let line: String = row
            .iter()
            .enumerate()
            .map(|(i, v)| format!("| {:<w$} ", v.to_string(), w = widths[i]))
            .collect::<String>()
            + "|";
        println!("{}", line);
    }
    println!("{}", separator);
    let n = result.rows.len();
    println!("({} row{})", n, if n == 1 { "" } else { "s" });
}

fn list_tables(db: &mut Database) {
    match db.list_tables() {
        Ok(tables) if tables.is_empty() => println!("(no tables)"),
        Ok(tables) => {
            for t in tables {
                println!("{} ({} columns, {} rows so far)", t.name, t.columns.len(), t.next_row_id - 1);
            }
        }
        Err(e) => eprintln!("error: {}", e),
    }
}

fn show_schema(db: &mut Database, name: &str) {
    match db.get_table(name) {
        Ok(Some(t)) => {
            println!("Table: {}", t.name);
            for c in &t.columns {
                println!("  {:20} {:?}", c.name, c.kind);
            }
            if !t.indexes.is_empty() {
                println!("Indexes:");
                for i in &t.indexes {
                    println!("  {} on ({})", i.name, i.column);
                }
            }
        }
        Ok(None) => eprintln!("table '{}' not found", name),
        Err(e) => eprintln!("error: {}", e),
    }
}

fn flush_on_exit(db: &mut Database) {
    if let Err(e) = db.flush() {
        eprintln!("warning: flush on exit failed: {}", e);
    }
}

fn print_help() {
    println!("TreeQL {} — учебная СУБД", env!("CARGO_PKG_VERSION"));
    println!();
    println!("Usage: treeql [OPTIONS]");
    println!();
    println!("Options:");
    println!("  --dump             Логический дамп в SQL (stdout)");
    println!("  --db <path>        Путь к файлу базы (default: treeql.db)");
    println!("  --connect <addr:port>  Подключиться к treeqld (удалённый режим)");
    println!("  -f, --from-file <path>  Восстановить БД из SQL-файла (атомарно)");
    println!("  -e, --execute <SQL> Выполнить SQL и выйти");
    println!("  -h, --help         Эта справка");
    println!("  -o, --output <path>  Записать вывод --dump в файл (UTF-8)");
    println!();
    println!("Interactive commands:");
    println!("  .help              Эта справка");
    println!("  .tables            Список таблиц");
    println!("  .schema <name>     Схема таблицы");
    println!("  .quit / .exit      Выход");
}

fn print_repl_help() {
    println!("Мета-команды:");
    println!("  .help              Эта справка");
    println!("  .tables            Список таблиц");
    println!("  .schema <name>     Схема таблицы");
    println!("  .quit / .exit      Выход");
    println!();
    println!("Поддерживаемый SQL:");
    println!("  CREATE TABLE <name> (<col> INTEGER|TEXT, ...)");
    println!("  DROP TABLE <name>");
    println!("  INSERT INTO <name> VALUES (<expr>, ...)");
    println!("  SELECT (*|<cols>) FROM <name> [WHERE <expr>] [ORDER BY <col> [ASC|DESC]]");
    println!("  DELETE FROM <name> [WHERE <expr>]");
    println!("  EXPLAIN <stmt>     Показать план выполнения запроса");
    println!("  CREATE INDEX <name> ON <table> (<column>)");
    println!("  DROP INDEX <name>");
    println!("  VACUUM                              Удалить мёртвые версии (MVCC GC)");
    println!("  BEGIN; COMMIT; ROLLBACK;          Явные транзакции");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_statement() {
        assert!(statement_complete("SELECT * FROM t;"));
        assert!(statement_complete("  SELECT 1;  "));
    }

    #[test]
    fn incomplete_statement() {
        assert!(!statement_complete("SELECT * FROM t"));
        assert!(!statement_complete(""));
        assert!(!statement_complete("SELECT"));
    }

    #[test]
    fn multiline_statement() {
        assert!(!statement_complete("SELECT id, name\n"));
        assert!(!statement_complete("SELECT id, name\nFROM t\n"));
        assert!(statement_complete("SELECT id, name\nFROM t\nWHERE id > 1;"));
    }

    #[test]
    fn semicolon_inside_string_does_not_terminate() {
        assert!(!statement_complete("INSERT INTO t VALUES (1, 'a;b'"));
        assert!(statement_complete("INSERT INTO t VALUES (1, 'a;b');"));
    }

    #[test]
    fn escaped_quote_inside_string() {
        // 'it''s' — одна строка с апострофом, ; снаружи
        assert!(statement_complete("INSERT INTO t VALUES ('it''s');"));
        // незакрытая строка — не завершено
        assert!(!statement_complete("SELECT * FROM t WHERE name = 'a;b"));
    }

    #[test]
    fn strip_trailing_semicolons() {
        assert_eq!("SELECT 1;".trim_end_matches(';').trim(), "SELECT 1");
        assert_eq!("SELECT 1;;".trim_end_matches(';').trim(), "SELECT 1");
        assert_eq!("SELECT 1".trim_end_matches(';').trim(), "SELECT 1");
    }
}