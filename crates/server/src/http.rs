//! HTTP-сервер поверх TreeQL — для FastAPI/браузера.
//!
//! E3a.2: GET /health + POST /query.
//! Слушает 127.0.0.1:8080 (только localhost).

use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use treeql_storage::Database;
use treeql_storage::sql::executor::{execute, Value};

#[derive(serde::Deserialize)]
struct QueryRequest {
    sql: String,
}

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

    if method == Method::Get && url == "/health" {
        return respond_json(request, 200, r#"{"status":"ok"}"#);
    }

    if method == Method::Post && url == "/query" {
        return handle_query(request, db);
    }

    let body = format!(
        r#"{{"error":"not found","method":"{}","path":"{}"}}"#,
        method.as_str(), url
    );
    respond_json(request, 404, &body)
}

fn handle_query(
    mut request: Request,
    db: &Arc<Mutex<Database>>,
) -> anyhow::Result<()> {
    let mut body = String::new();
    if let Err(e) = request.as_reader().read_to_string(&mut body) {
        let resp = serde_json::json!({"error": format!("read body: {}", e)});
        return respond_json(request, 400, &resp.to_string());
    }

    let req: QueryRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            let resp = serde_json::json!({"error": format!("bad json: {}", e)});
            return respond_json(request, 400, &resp.to_string());
        }
    };

    let result = {
        let mut guard = db.lock().unwrap();
        execute(&mut guard, &req.sql)
    };

    match result {
        Ok(qr) => {
            let rows: Vec<Vec<serde_json::Value>> = qr
                .rows
                .iter()
                .map(|row| row.iter().map(value_to_json).collect())
                .collect();
            let resp = serde_json::json!({
                "columns": qr.columns,
                "rows": rows,
                "message": qr.message,
            });
            respond_json(request, 200, &resp.to_string())
        }
        Err(e) => {
            let resp = serde_json::json!({"error": format!("{}", e)});
            respond_json(request, 400, &resp.to_string())
        }
    }
}

fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::U64(n) => serde_json::json!({"U64": n}),
        Value::I64(n) => serde_json::json!({"I64": n}),
        Value::F64(n) => serde_json::json!({"F64": n}),
        Value::Text(s) => serde_json::json!({"Text": s}),
        Value::Null => serde_json::json!({"Null": null}),
    }
}

fn respond_json(
    request: Request,
    status: u16,
    body: &str,
) -> anyhow::Result<()> {
    let header = Header::from_bytes(
        &b"Content-Type"[..],
        &b"application/json; charset=utf-8"[..],
    )
    .map_err(|_| anyhow::anyhow!("bad header"))?;
    let response = Response::from_string(body.to_string())
        .with_status_code(StatusCode(status))
        .with_header(header);
    request.respond(response)?;
    Ok(())
}