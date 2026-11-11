//! RemoteBackend: клиент к treeqld по TCP.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use treeql_protocol::{
    Request, Response, SchemaInfo, TableInfo, Value as PValue,
};
use treeql_storage::sql::{QueryResult, Value as SValue};

pub struct RemoteBackend {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    pub in_txn: bool,
}

impl RemoteBackend {
    pub fn connect(addr: &str) -> std::io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Self { reader, writer: stream, in_txn: false })
    }

    fn send(&mut self, req: &Request) -> Result<Response, String> {
        let line = serde_json::to_string(req).map_err(|e| e.to_string())?;
        writeln!(self.writer, "{}", line).map_err(|e| e.to_string())?;
        let mut resp_line = String::new();
        self.reader.read_line(&mut resp_line).map_err(|e| e.to_string())?;
        serde_json::from_str(&resp_line).map_err(|e| format!("bad server response: {}", e))
    }

    pub fn run_sql(&mut self, sql: &str) -> Result<QueryResult, String> {
        let resp = self.send(&Request::Sql { sql: sql.to_string() })?;
        Self::to_query_result(resp)
    }

    pub fn begin(&mut self) -> Result<(), String> {
        let resp = self.send(&Request::Begin)?;
        match resp {
            Response::Ok { .. } => { self.in_txn = true; Ok(()) }
            Response::Error { error } => Err(error),
            other => Err(format!("unexpected: {:?}", other)),
        }
    }

    pub fn commit(&mut self) -> Result<(), String> {
        let resp = self.send(&Request::Commit)?;
        match resp {
            Response::Ok { .. } => { self.in_txn = false; Ok(()) }
            Response::Error { error } => Err(error),
            other => Err(format!("unexpected: {:?}", other)),
        }
    }

    pub fn rollback(&mut self) -> Result<(), String> {
        let resp = self.send(&Request::Rollback)?;
        match resp {
            Response::Ok { .. } => { self.in_txn = false; Ok(()) }
            Response::Error { error } => Err(error),
            other => Err(format!("unexpected: {:?}", other)),
        }
    }

    pub fn list_tables(&mut self) -> Result<Vec<TableInfo>, String> {
        match self.send(&Request::Tables)? {
            Response::Tables { tables } => Ok(tables),
            Response::Error { error } => Err(error),
            other => Err(format!("unexpected: {:?}", other)),
        }
    }

    pub fn get_schema(&mut self, name: &str) -> Result<SchemaInfo, String> {
        match self.send(&Request::Schema { name: name.to_string() })? {
            Response::Schema { schema } => Ok(schema),
            Response::Error { error } => Err(error),
            other => Err(format!("unexpected: {:?}", other)),
        }
    }

    pub fn quit(&mut self) {
        let _ = self.send(&Request::Quit);
    }

    fn to_query_result(resp: Response) -> Result<QueryResult, String> {
        match resp {
            Response::Ok { columns, rows, message } => {
                let rows: Vec<Vec<SValue>> = rows
                    .into_iter()
                    .map(|row| row.into_iter().map(from_protocol_value).collect())
                    .collect();
                Ok(QueryResult { columns, rows, message })
            }
            Response::Error { error } => Err(error),
            other => Err(format!("unexpected: {:?}", other)),
        }
    }
}

fn from_protocol_value(v: PValue) -> SValue {
    match v {
        PValue::U64(n) => SValue::U64(n),
        PValue::I64(n) => SValue::I64(n),
        PValue::F64(n) => SValue::F64(n),
        PValue::Text(s) => SValue::Text(s),
        PValue::Null => SValue::Null,
    }
}

pub fn format_schema(schema: &SchemaInfo) -> String {
    let mut out = format!("Table: {}\n", schema.name);
    for c in &schema.columns {
        out.push_str(&format!("  {:20} {}\n", c.name, c.kind));
    }
    if !schema.indexes.is_empty() {
        out.push_str("Indexes:\n");
        for i in &schema.indexes {
            let kind = if i.unique { " UNIQUE" } else { "" };
            out.push_str(&format!("  {}{} on ({})\n", i.name, kind, i.column));
        }
    }
    out
}

pub fn format_tables(tables: &[TableInfo]) -> String {
    if tables.is_empty() {
        return "(no tables)".into();
    }
    tables
        .iter()
        .map(|t| format!("{} ({} columns, {} rows so far)", t.name, t.columns, t.rows))
        .collect::<Vec<_>>()
        .join("\n")
}