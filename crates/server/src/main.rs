//! treeqld — TCP-сервер TreeQL.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use treeql_server::handle_client;
use treeql_storage::database::Database;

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