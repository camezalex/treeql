//! Протокол клиент↔сервер TreeQL: JSON, построчно.

pub mod value;

pub use value::Value;

use serde::{Deserialize, Serialize};
use treeql_storage::sql::QueryResult;

/// Запрос от клиента к серверу.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    Sql { sql: String },
    Begin,
    Commit,
    Rollback,
    Tables,
    Schema { name: String },
    Quit,
    Auth { user: String, password: String },
}

/// Ответ сервера клиенту.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Ok {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
        message: Option<String>,
    },
    Tables {
        tables: Vec<TableInfo>,
    },
    Schema {
        schema: SchemaInfo,
    },
    Error {
        error: String,
    },
    Bye,
    AuthOk,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableInfo {
    pub name: String,
    pub columns: usize,
    pub rows: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaInfo {
    pub name: String,
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexInfo {
    pub name: String,
    pub column: String,
    pub unique: bool,
}

impl Response {
    pub fn from_query_result(r: QueryResult) -> Self {
        let rows = r
            .rows
            .into_iter()
            .map(|row| row.into_iter().map(Value::from).collect())
            .collect();
        Response::Ok {
            columns: r.columns,
            rows,
            message: r.message,
        }
    }

    pub fn error(s: impl Into<String>) -> Self {
        Response::Error { error: s.into() }
    }
}