//! Логика сервера TreeQL: обработка одного TCP-соединения и диспетчеризация.
//! Бинарь `main.rs` — тонкий, вызывает `handle_client`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use treeql_protocol::{ColumnInfo, IndexInfo, Request, Response, SchemaInfo, TableInfo};
use treeql_storage::database::Database;
use treeql_storage::sql::{execute_parsed, parse};
use treeql_storage::TxnId;
use std::collections::HashMap;


/// Хранилище пользователей: имя → bcrypt-хеш.
/// `None` — auth отключён (для локальной разработки).
#[derive(Clone)]
pub struct AuthStore(pub Option<Arc<HashMap<String, String>>>);

impl AuthStore {
    pub fn disabled() -> Self {
        Self(None)
    }

    pub fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self(Some(Arc::new(pairs.into_iter().collect())))
    }

    pub fn required(&self) -> bool {
        self.0.is_some()
    }

    pub fn verify(&self, user: &str, password: &str) -> bool {
        match &self.0 {
            None => true,   // auth отключён — пускаем всех
            Some(map) => match map.get(user) {
                Some(hash) => bcrypt::verify(password, hash).unwrap_or(false),
                None => false,
            },
        }
    }
}

pub fn handle_client(
    stream: TcpStream,
    db: Arc<Mutex<Database>>,
    auth: AuthStore,
) -> anyhow::Result<()> {
    let peer = stream.peer_addr().ok();
    let reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let mut active_txn: Option<TxnId> = None;
    let mut authenticated = !auth.required();   // если auth выключен — уже «аутентифицирован»
    let mut auth_attempts = 0u32;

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

        // Разбор запроса — до auth проверяем только Auth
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

        // Аутентификация (первый пакет)
        if !authenticated {
            match req {
                Request::Auth { user, password } => {
                    auth_attempts += 1;
                    if auth.verify(&user, &password) {
                        authenticated = true;
                        if let Some(p) = peer {
                            eprintln!("[treeqld] authenticated: {} from {}", user, p);
                        }
                        let resp = Response::AuthOk;
                        writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
                    } else {
                        if let Some(p) = peer {
                            eprintln!("[treeqld] auth failed for user '{}' from {} (attempt {})",
                                      user, p, auth_attempts);
                        }
                        let resp = Response::error("authentication failed");
                        writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
                        if auth_attempts >= 3 {
                            break;   // защита от перебора
                        }
                    }
                    continue;
                }
                _ => {
                    let resp = Response::error("not authenticated (send auth first)");
                    writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
                    continue;
                }
            }
        }

        // Обычная обработка (после auth)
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
        Request::Auth { .. } => Response::error("already authenticated"),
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

pub mod http;