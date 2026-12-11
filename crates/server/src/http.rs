//! HTTP-сервер поверх TreeQL — для FastAPI/браузера.
//!
//! E3a.1: только GET /health (скелет). POST /query — в E3a.2.
//! Слушает 127.0.0.1:8080 по умолчанию (только localhost).

use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use treeql_storage::Database;

pub fn run_http(
    db: Arc<Mutex<Database>>,
    addr: &str,
) -> anyhow::Result<()> {
    let server = Server::http(addr)
        .map_err(|e| anyhow::anyhow!("HTTP bind {} failed: {}", addr, e))?;
    println!("[treeqld] HTTP listening on http://{}", addr);

    for request in server.incoming_requests() {
        if let Err(e) = handle_request(request, &db) {
            eprintln!("[treeqld] http error: {}", e);
        }
    }
    Ok(())
}

fn handle_request(
    request: Request,
    db: &Arc<Mutex<Database>>,
) -> anyhow::Result<()> {
    let method = request.method().clone();
    let url = request.url().to_string();

    // GET /health
    if method == Method::Get && url == "/health" {
        let body = r#"{"status":"ok"}"#;
        return respond_json(request, 200, body);
    }

    // Всё остальное — 404 (пока)
    let body = format!(
        r#"{{"error":"not found","method":"{}","path":"{}"}}"#,
        method.as_str(), url
    );
    let _ = db; // не используется в E3a.1
    respond_json(request, 404, &body)
}

fn respond_json(request: Request, status: u16, body: &str) -> anyhow::Result<()> {
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
        .map_err(|_| anyhow::anyhow!("bad header"))?;
    let response = Response::from_string(body.to_string())
        .with_status_code(StatusCode(status))
        .with_header(header);
    request.respond(response)?;
    Ok(())
}