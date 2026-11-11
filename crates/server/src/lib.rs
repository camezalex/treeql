//! Логика сервера TreeQL: обработка одного TCP-соединения и диспетчеризация.
//! Бинарь `main.rs` — тонкий, вызывает `handle_client`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use treeql_protocol::{ColumnInfo, IndexInfo, Request, Response, SchemaInfo, TableInfo};
use treeql_storage::database::Database;
use treeql_storage::sql::{execute_parsed, parse};
use treeql_storage::TxnId;

pub fn handle_client(
    stream: TcpStream,
    db: Arc<Mutex<Database>>,
) -> anyhow::Result<()> {
    let peer = stream.peer_addr().ok();
    let reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let mut active_txn: Option<TxnId> = None;

    for line_result in reader.lines() {
        let line = match line_result {
            Ok(l) => l,
            Err(e) => {
                if let Some(p) = peer {
                    eprintln!("[treeqld] client disconnected (unclean) {}: {}", p, e);
                }
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                if let Some(p) = peer {
                    eprintln!("[treeqld] bad request from {}: {}", p, e);
                }
                let resp = Response::error(format!("bad request: {}", e));
                writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
                continue;
            }
        };
        let is_quit = matches!(req, Request::Quit);
        let resp = dispatch(&mut db.lock().unwrap(), req, &mut active_txn);
        writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
        if is_quit {
            if let Some(p) = peer {
                eprintln!("[treeqld] client quit: {}", p);
            }
            break;
        }
    }

    if let Some(t) = active_txn {
        let _ = db.lock().unwrap().abort(t);
        if let Some(p) = peer {
            eprintln!("[treeqld] aborted uncommitted txn for {}", p);
        }
    }

    if let Some(p) = peer {
        eprintln!("[treeqld] client disconnected: {}", p);
    }

    Ok(())
}

pub fn dispatch(
    db: &mut Database,
    req: Request,
    txn: &mut Option<TxnId>,
) -> Response {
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

pub fn run_sql(db: &mut Database, sql: &str, txn: &mut Option<TxnId>) -> Response {
    let stmt = match parse(sql) {
        Ok(s) => s,
        Err(e) => return Response::error(e.to_string()),
    };
    match execute_parsed(db, stmt, txn) {
        Ok(r) => Response::from_query_result(r),
        Err(e) => Response::error(e.to_string()),
    }
}