use serde::{Deserialize, Serialize};
use treeql_storage::sql::Value as StorageValue;

/// Значение, сериализуемое в JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    U64(u64),
    I64(i64),
    F64(f64),
    Text(String),
    Null,
}

impl From<StorageValue> for Value {
    fn from(v: StorageValue) -> Self {
        match v {
            StorageValue::U64(n) => Value::U64(n),
            StorageValue::I64(n) => Value::I64(n),
            StorageValue::F64(n) => Value::F64(n),
            StorageValue::Text(s) => Value::Text(s),
            StorageValue::Null => Value::Null,
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::U64(n) => write!(f, "{}", n),
            Value::I64(n) => write!(f, "{}", n),
            Value::F64(n) => write!(f, "{}", n),
            Value::Text(s) => write!(f, "{}", s),
            Value::Null => write!(f, "NULL"),
        }
    }
}