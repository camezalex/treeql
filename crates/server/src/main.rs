//! treeqld — сервер TreeQL. Держит одну Database, обслуживает TCP-клиентов.
//!
//! Протокол: JSON, построчно (одна строка — запрос, одна — ответ).
//! Каждое соединение имеет свой active_txn (явная транзакция).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use treeql_protocol::{ColumnInfo, IndexInfo, Request, Response, SchemaInfo, TableInfo};
use treeql_storage::database::Database;
use treeql_storage::sql::{execute_parsed, parse};
use treeql_storage::TxnId;

fn main() -> anyhow::Result<()> {
    let mut db_path = PathBuf::from("treeql.db");
    let mut bind = "127.0.0.1:5433".to_string();

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                i += 1;
                if i >= args.len() {
                    anyhow::bail!("--db requires a path");
                }
                db_path = PathBuf::from(&args[i]);
            }
            "--bind" => {
                i += 1;
                if i >= args.len() {
                    anyhow::bail!("--bind requires an address");
                }
                bind = args[i].clone();
            }
            "-h" | "--help" => {
                println!("treeqld {} — сервер TreeQL", env!("CARGO_PKG_VERSION"));
                println!();
                println!("Usage: treeqld [OPTIONS]");
                println!();
                println!("Options:");
                println!("  --db <path>      Путь к файлу базы (default: treeql.db)");
                println!("  --bind <addr>    Адрес и порт (default: 127.0.0.1:5433)");
                println!("  -h, --help       Эта справка");
                return Ok(());
            }
            other => anyhow::bail!("unknown argument: {}", other),
        }
        i += 1;
    }

    let wal_path = db_path.with_extension("wal");
    let db = Database::open(&db_path, &wal_path)?;
    let db = Arc::new(Mutex::new(db));

    let listener = TcpListener::bind(&bind)?;
    println!("treeqld {} listening on {}", env!("CARGO_PKG_VERSION"), bind);
    println!("db: {:?}", db_path);

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("accept error: {}", e);
                continue;
            }
        };
        let db = db.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle_client(stream, db) {
                eprintln!("client error: {}", e);
            }
        });
    }

    Ok(())
}

fn handle_client(stream: TcpStream, db: Arc<Mutex<Database>>) -> anyhow::Result<()> {
    let reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let mut active_txn: Option<TxnId> = None;

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = Response::error(format!("bad request: {}", e));
                writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
                continue;
            }
        };
        let is_quit = matches!(req, Request::Quit);
        let resp = dispatch(&mut db.lock().unwrap(), req, &mut active_txn);
        writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
        if is_quit {
            break;
        }
    }

    if let Some(t) = active_txn {
        let _ = db.lock().unwrap().abort(t);
    }

    Ok(())
}

fn dispatch(db: &mut Database, req: Request, txn: &mut Option<TxnId>) -> Response {
    match req {
        Request::Sql { sql } => run_sql(db, &sql, txn),
        Request::Begin => run_sql(db, "BEGIN", txn),
        Request::Commit => run_sql(db, "COMMIT", txn),
        Request::Rollback => run_sql(db, "ROLLBACK", txn),
        Request::Tables => match db.list_tables() {
            Ok(tables) => {
                let infos: Vec<TableInfo> = tables
                    .into_iter()
                    .map(|t| TableInfo {
                        name: t.name,
                        columns: t.columns.len(),
                        rows: t.next_row_id.saturating_sub(1),
                    })
                    .collect();
                Response::Tables { tables: infos }
            }
            Err(e) => Response::error(e.to_string()),
        },
        Request::Schema { name } => match db.get_table(&name) {
            Ok(Some(t)) => {
                let columns = t
                    .columns
                    .iter()
                    .map(|c| ColumnInfo {
                        name: c.name.clone(),
                        kind: format!("{:?}", c.kind),
                    })
                    .collect();
                let indexes = t
                    .indexes
                    .iter()
                    .map(|i| IndexInfo {
                        name: i.name.clone(),
                        column: i.column.clone(),
                        unique: i.unique,
                    })
                    .collect();
                Response::Schema {
                    schema: SchemaInfo {
                        name: t.name,
                        columns,
                        indexes,
                    },
                }
            }
            Ok(None) => Response::error(format!("table '{}' not found", name)),
            Err(e) => Response::error(e.to_string()),
        },
        Request::Quit => Response::Bye,
    }
}

fn run_sql(db: &mut Database, sql: &str, txn: &mut Option<TxnId>) -> Response {
    let stmt = match parse(sql) {
        Ok(s) => s,
        Err(e) => return Response::error(e.to_string()),
    };
    match execute_parsed(db, stmt, txn) {
        Ok(r) => Response::from_query_result(r),
        Err(e) => Response::error(e.to_string()),
    }
}