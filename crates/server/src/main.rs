//! treeqld — TCP-сервер TreeQL.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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
    listener.set_nonblocking(true)?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_handler = shutdown.clone();
    ctrlc::set_handler(move || {
        eprintln!("\n[treeqld] shutdown requested (Ctrl+C)");
        shutdown_handler.store(true, Ordering::SeqCst);
    })?;

    println!("treeqld {} listening on {}", env!("CARGO_PKG_VERSION"), bind);
    println!("db: {:?}", db_path);
    println!("Ctrl+C to stop");

    let mut active_clients = 0u64;

    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }

        match listener.accept() {
            Ok((stream, peer)) => {
                if let Err(e) = stream.set_nonblocking(false) {
                    eprintln!("[treeqld] failed to set blocking mode: {}", e);
                    continue;
                }
                active_clients += 1;
                eprintln!("[treeqld] client connected: {} (active: {})", peer, active_clients);
                let db = db.clone();
                std::thread::spawn(move || {
                    let result = handle_client(stream, db);
                    if let Err(e) = result {
                        eprintln!("[treeqld] client error: {}", e);
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => {
                eprintln!("[treeqld] accept error: {}", e);
            }
        }
    }

    println!("[treeqld] shutting down, flushing database...");
    {
        let mut db = db.lock().unwrap();
        if let Err(e) = db.flush() {
            eprintln!("[treeqld] flush error on shutdown: {}", e);
        }
    }
    println!("[treeqld] stopped");
    Ok(())
}