//! treeqld — TCP-сервер TreeQL.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use treeql_storage::database::Database;
use std::fs;
use treeql_server::{handle_client, AuthStore};
use treeql_server::http::run_http;

fn main() -> anyhow::Result<()> {
    let mut db_path = PathBuf::from("treeql.db");
    let mut bind = "127.0.0.1:5433".to_string();
    let mut users_path: Option<PathBuf> = None;
    let mut hash_password: Option<String> = None;
    let mut http_addr: Option<String> = None;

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
            "--http" => {
                i += 1;
                if i >= args.len() {
                    anyhow::bail!("--http requires an address:port");
                }
                http_addr = Some(args[i].clone());
            }
            "--users" => {
                i += 1;
                if i >= args.len() {
                    anyhow::bail!("--users requires a path");
                }
                users_path = Some(PathBuf::from(&args[i]));
            }
            "--hash-password" => {
                i += 1;
                if i >= args.len() {
                    anyhow::bail!("--hash-password requires a value");
                }
                hash_password = Some(args[i].clone());
            }
            "-h" | "--help" => {
                println!("treeqld {} — сервер TreeQL", env!("CARGO_PKG_VERSION"));
                println!();
                println!("Usage: treeqld [OPTIONS]");
                println!();
                println!("Options:");
                println!("  --db <path>      Путь к файлу базы (default: treeql.db)");
                println!("  --bind <addr>    Адрес и порт (default: 127.0.0.1:5433)");
                println!("  --http <addr:port>  HTTP API для FastAPI/браузера (по умолчанию выкл.)");
                println!("  -h, --help       Эта справка");
                println!("  --users <path>   Файл пользователей (user:bcrypt_hash per line)");
                println!("  --hash-password <pass>  Напечатать bcrypt-хеш и выйти");
                return Ok(());
            }
            other => anyhow::bail!("unknown argument: {}", other),
        }
        i += 1;
    }
    if let Some(pass) = hash_password {
        let hash = bcrypt::hash(&pass, bcrypt::DEFAULT_COST)?;
        println!("{}", hash);
        return Ok(());
    }

    let auth = match users_path {
        None => {
            println!("[treeqld] WARNING: authentication disabled (no --users)");
            AuthStore::disabled()
        }
        Some(path) => {
            let content = fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("cannot read users file {:?}: {}", path, e))?;
            let mut pairs = Vec::new();
            for (lineno, line) in content.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let mut parts = line.splitn(2, ':');
                let user = parts.next().ok_or_else(|| {
                    anyhow::anyhow!("line {}: empty username", lineno + 1)
                })?;
                let hash = parts.next().ok_or_else(|| {
                    anyhow::anyhow!("line {}: expected 'user:hash'", lineno + 1)
                })?;
                if !hash.starts_with("$2") {
                    anyhow::bail!("line {}: not a bcrypt hash (must start with $2)", lineno + 1);
                }
                pairs.push((user.to_string(), hash.to_string()));
            }
            if pairs.is_empty() {
                anyhow::bail!("users file {:?} contains no users", path);
            }
            println!("[treeqld] loaded {} user(s) from {:?}", pairs.len(), path);
            AuthStore::from_pairs(pairs)
        }
    };
    let wal_path = db_path.with_extension("wal");
    let db = Database::open(&db_path, &wal_path)?;
    let db = Arc::new(Mutex::new(db));


    if let Some(addr) = http_addr {
        let db_http = db.clone();
        std::thread::spawn(move || {
            if let Err(e) = run_http(db_http, &addr) {
                eprintln!("[treeqld] http server died: {}", e);
            }
        });
    }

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
                let auth = auth.clone();
                std::thread::spawn(move || {
                    let result = handle_client(stream, db, auth);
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