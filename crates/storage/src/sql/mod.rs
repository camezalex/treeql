//! SQL-слой: лексер → парсер → исполнитель.

pub mod lexer;
pub mod parser;
pub mod executor;

pub use lexer::{tokenize, Token};
pub use parser::{
    parse, AggFunc, BinOp, ColumnDef, Expr, Literal, OrderBy, SelectItem, Statement,
};
pub use executor::{execute, execute_parsed, QueryResult, Value};

#[derive(Debug, thiserror::Error)]
pub enum SqlError {
    #[error("lexer: {0}")]
    Lex(String),
    #[error("parser: {0}")]
    Parse(String),
    #[error("executor: {0}")]
    Execution(String),
    #[error("database: {0}")]
    Database(#[from] crate::database::DatabaseError),
}