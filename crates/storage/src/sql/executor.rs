//! Исполнитель: берёт Statement (AST) и выполняет его на Database.
//!
//! Один вызов `execute` = одна транзакция (begin → exec → commit | abort).
//! Формат строки на диске: значения колонок подряд по порядку схемы.

use super::parser::{AggFunc, BinOp, Expr, Literal, OrderBy, SelectItem, Statement};
use super::SqlError;
use crate::database::{Column, ColumnType, Database, IndexMeta, TableMeta};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use crate::wal::TxnId;


// ---------- Value ----------

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    U64(u64),
    I64(i64),
    F64(f64),
    Text(String),
    Null,
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::U64(n) => write!(f, "{}", n),
            Value::I64(n) => write!(f, "{}", n),
            Value::Text(s) => write!(f, "{}", s),
            Value::Null => write!(f, "NULL"),
            Value::F64(n) => write!(f, "{}", n),
        }
    }
}

// ---------- QueryResult ----------

#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub message: Option<String>,
}

impl QueryResult {
    fn select(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Self {
        Self { columns, rows, message: None }
    }
    fn message(msg: impl Into<String>) -> Self {
        Self { columns: vec![], rows: vec![], message: Some(msg.into()) }
    }
}

// ---------- Entry point ----------

pub fn execute(db: &mut Database, sql: &str) -> Result<QueryResult, SqlError> {
    let stmt = super::parse(sql)?;
    match &stmt {
        Statement::Begin | Statement::Commit | Statement::Rollback => {
            Err(SqlError::Execution(
                "transaction control requires interactive REPL".into(),
            ))
        }
        Statement::Explain { inner, analyze } => {
            run_explain(db, (**inner).clone(), *analyze)
        }
        _ => {
            let t = db.begin()?;
            match execute_in_txn(db, t, stmt) {
                Ok(r) => {
                    db.commit(t)?;
                    Ok(r)
                }
                Err(e) => {
                    let _ = db.abort(t);
                    Err(e)
                }
            }
        }
    }
}

/// Выполнить statement с учётом явной транзакции.
/// - `BEGIN`: открывает txn (ошибка, если уже открыта)
/// - `COMMIT` / `ROLLBACK`: закрывает активную (ошибка, если нет)
/// - прочее: использует активную или авто-коммитит
pub fn execute_parsed(
    db: &mut Database,
    stmt: Statement,
    active_txn: &mut Option<TxnId>,
) -> Result<QueryResult, SqlError> {
    match stmt {
        Statement::Begin => {
            if active_txn.is_some() {
                return Err(SqlError::Execution("already in a transaction".into()));
            }
            *active_txn = Some(db.begin()?);
            Ok(QueryResult::message("BEGIN"))
        }
        Statement::Commit => {
            let t = active_txn.take().ok_or_else(|| {
                SqlError::Execution("no active transaction (use BEGIN first)".into())
            })?;
            db.commit(t)?;
            Ok(QueryResult::message("COMMIT"))
        }
        Statement::Rollback => {
            let t = active_txn.take().ok_or_else(|| {
                SqlError::Execution("no active transaction (use BEGIN first)".into())
            })?;
            db.abort(t)?;
            Ok(QueryResult::message("ROLLBACK"))
        }
        Statement::Explain { inner, analyze } => {
            if active_txn.is_some() {
                return Err(SqlError::Execution(
                    "EXPLAIN not supported inside explicit transaction".into(),
                ));
            }
            run_explain(db, *inner, analyze)
        }
        other => {
            if let Some(t) = *active_txn {
                execute_in_txn(db, t, other)
            } else {
                let t = db.begin()?;
                match execute_in_txn(db, t, other) {
                    Ok(r) => {
                        db.commit(t)?;
                        Ok(r)
                    }
                    Err(e) => {
                        let _ = db.abort(t);
                        Err(e)
                    }
                }
            }
        }
    }
}

fn run_explain(
    db: &mut Database,
    inner: Statement,
    analyze: bool,
) -> Result<QueryResult, SqlError> {
    if !analyze {
        return explain_result(&inner, db);
    }
    let start = std::time::Instant::now();
    let txn = db.begin()?;
    let result = execute_in_txn(db, txn, inner.clone());
    let elapsed = start.elapsed();
    match result {
        Ok(r) => {
            db.commit(txn)?;
            let mut plan_msg = explain_result(&inner, db)?.message.unwrap_or_default();
            plan_msg = plan_msg.replacen(
                "Query plan:",
                &format!("Query plan (executed in {:.2} ms):", elapsed.as_secs_f64() * 1000.0),
                1,
            );
            let row_count = r.rows.len();
            let suffix = if let Some(msg) = r.message {
                format!("\nResult: {}", msg)
            } else {
                format!("\nResult: {} row(s)", row_count)
            };
            Ok(QueryResult::message(format!("{}{}", plan_msg, suffix)))
        }
        Err(e) => {
            let _ = db.abort(txn);
            Err(e)
        }
    }
}

fn execute_in_txn(
    db: &mut Database,
    txn: u64,
    stmt: Statement,
) -> Result<QueryResult, SqlError> {
    match stmt {
        Statement::CreateTable { name, columns } => {
            let auto_count = columns.iter().filter(|c| c.auto_increment).count();
            if auto_count > 1 {
                return Err(SqlError::Execution(format!(
                    "table '{}': only one AUTOINCREMENT column is allowed, got {}",
                    name, auto_count
                )));
            }
            let cols: Vec<Column> = columns
                .into_iter()
                .map(|c| Column::new_with_auto(c.name, c.kind, c.auto_increment))
                .collect();
            db.create_table(txn, &name, &cols)?;
            Ok(QueryResult::message(format!("Table '{}' created", name)))
        }

        Statement::DropTable { name } => {
            if db.drop_table(txn, &name)? {
                Ok(QueryResult::message(format!("Table '{}' dropped", name)))
            } else {
                Err(SqlError::Execution(format!("table '{}' not found", name)))
            }
        }

        Statement::Insert { table, columns, values } => {
            let meta = db
                .get_table(&table)?
                .ok_or_else(|| SqlError::Execution(format!("table '{}' not found", table)))?;

            // Оценить все values (в INSERT нет доступа к строке — литералы/арифметика)
            let raw_vals: Vec<Value> = values
                .iter()
                .map(|e| eval_expr(e, &[], &[]))
                .collect::<Result<_, _>>()?;

            // Построить полную строку в порядке схемы
                        // Построить полную строку в порядке схемы
            let mut vals: Vec<Value> = match &columns {
                None => {
                    // Без списка колонок — values 1:1 к схеме (как раньше)
                    if raw_vals.len() != meta.columns.len() {
                        return Err(SqlError::Execution(format!(
                            "expected {} values, got {}", meta.columns.len(), raw_vals.len()
                        )));
                    }
                    raw_vals
                }
                Some(cols) => {
                    if cols.len() != raw_vals.len() {
                        return Err(SqlError::Execution(format!(
                            "column list has {} entries but {} values given",
                            cols.len(), raw_vals.len()
                        )));
                    }
                    // Проверить на дубликаты в списке
                    let mut seen = std::collections::HashSet::new();
                    for c in cols {
                        if !seen.insert(c.clone()) {
                            return Err(SqlError::Execution(format!(
                                "column '{}' specified more than once", c
                            )));
                        }
                    }
                    // Определить позиции в схеме
                    let mut positions: Vec<Option<usize>> = vec![None; meta.columns.len()];
                    for (i, c) in cols.iter().enumerate() {
                        let pos = meta.columns.iter().position(|col| &col.name == c)
                            .ok_or_else(|| SqlError::Execution(format!(
                                "unknown column '{}'", c)))?;
                        positions[pos] = Some(i);
                    }
                    // Собрать строку: где значения нет — NULL (или ошибка, если не auto)
                    let mut out: Vec<Value> = Vec::with_capacity(meta.columns.len());
                    for maybe_idx in positions.iter() {
                        match maybe_idx {
                            Some(i) => out.push(raw_vals[*i].clone()),
                            None => {
                                // В E2b.3 здесь будет генерация id для AUTO_INCREMENT.
                                // Пока — заполняем NULL, но только если тип U64 или Text.
                                // NULL в encode_row превращается в 0 для U64 и "" для Text.
                                out.push(Value::Null);
                            }
                        }
                    }
                    out
                }
            };
            // ---------- AUTO_INCREMENT ----------
            // Для каждой auto-колонки: если значение NULL (не указано или явно NULL) —
            // сгенерировать max(existing) + 1.
            for (idx, col) in meta.columns.iter().enumerate() {
                if !col.auto_increment {
                    continue;
                }
                if !matches!(vals[idx], Value::Null) {
                    continue; // значение задано явно — не трогаем
                }
                let next = compute_next_auto_value(db, txn, &table, idx, &meta)?;
                vals[idx] = Value::U64(next);
            }
            let bytes = encode_row(&vals, &meta.columns)?;
            let row_id = db.insert_row(txn, &table, &bytes)?;
            let mut meta = meta;
            if update_indexes_for_row(db, txn, &mut meta, row_id, &vals, true)? {
                db.replace_table_meta(txn, &meta)?;
            }
            Ok(QueryResult::message(format!(
                "Inserted row {} into '{}'", row_id, table
            )))
        }

        Statement::Select {
            table, table_alias: _, columns, where_clause, group_by, having, order_by,
            limit, offset,
        } => {
            let meta = db
                .get_table(&table)?
                .ok_or_else(|| SqlError::Execution(format!("table '{}' not found", table)))?;

            let has_aggregates = columns.iter().any(|c| matches!(c, SelectItem::Aggregate { .. }));

            let raw: Vec<(u64, Vec<u8>)> =
                match try_index_lookup(db, txn, &meta, &where_clause)? {
                    Some(rows) => rows,
                    None => db.scan_rows_at(txn, &table)?,
                };
            let mut rows: Vec<Vec<Value>> = raw
                .into_iter()
                .map(|(_, bytes)| decode_row(&bytes, &meta.columns))
                .collect::<Result<_, _>>()?;

            if let Some(w) = &where_clause {
                let mut filtered = Vec::with_capacity(rows.len());
                for row in rows {
                    if value_truthy(&eval_expr(w, &row, &meta.columns)?)? {
                        filtered.push(row);
                    }
                }
                rows = filtered;
            }

            // ---------- Ветка агрегатов ----------
            if has_aggregates {
                let mut result = execute_aggregate_query(
                    columns, group_by, having, order_by, rows, &meta.columns,
                )?;
                result.rows = apply_limit_offset(result.rows, limit, offset);
                return Ok(result);
            }
            // ---------- Ветка обычного SELECT ----------
            let (headers, projection) = resolve_projection(&columns, &meta.columns)?;

            // ORDER BY: сначала как колонку таблицы, потом как alias
            if let Some(OrderBy { column, ascending }) = &order_by {
                let table_idx = meta.columns.iter().position(|c| &c.name == column);
                let alias_target: Option<OrderTarget> = if table_idx.is_none() {
                    resolve_order_by_target(column, &columns, &meta.columns)?
                } else {
                    None
                };

                match (table_idx, alias_target) {
                    (Some(idx), _) => {
                        rows.sort_by(|a, b| {
                            let ord = compare_values(&a[idx], &b[idx]).unwrap_or(Ordering::Equal);
                            if *ascending { ord } else { ord.reverse() }
                        });
                    }
                    (None, Some(OrderTarget::Column(idx))) => {
                        rows.sort_by(|a, b| {
                            let ord = compare_values(&a[idx], &b[idx]).unwrap_or(Ordering::Equal);
                            if *ascending { ord } else { ord.reverse() }
                        });
                    }
                    (None, Some(OrderTarget::Expr(expr))) => {
                        let mut keyed: Vec<(Value, Vec<Value>)> = rows
                            .into_iter()
                            .map(|row| {
                                let key = eval_expr(&expr, &row, &meta.columns)
                                    .unwrap_or(Value::Null);
                                (key, row)
                            })
                            .collect();
                        keyed.sort_by(|a, b| {
                            let ord = compare_values(&a.0, &b.0).unwrap_or(Ordering::Equal);
                            if *ascending { ord } else { ord.reverse() }
                        });
                        rows = keyed.into_iter().map(|(_, row)| row).collect();
                    }
                    (None, None) => {
                        return Err(SqlError::Execution(format!(
                            "unknown ORDER BY column '{}'", column)));
                    }
                }
            }

            // Проекция: колонки клонируем, выражения вычисляем
            let projected: Vec<Vec<Value>> = rows
                .into_iter()
                .map(|row| {
                    projection
                        .iter()
                        .map(|item| match item {
                            ProjectionItem::Column(i) => Ok(row[*i].clone()),
                            ProjectionItem::Expr(e) => eval_expr(e, &row, &meta.columns),
                        })
                        .collect::<Result<Vec<_>, SqlError>>()
                })
                .collect::<Result<_, _>>()?;

            let projected = apply_limit_offset(projected, limit, offset);
            Ok(QueryResult::select(headers, projected))
        }
        Statement::Update { table, assignments, where_clause } => {
            let meta = db
                .get_table(&table)?
                .ok_or_else(|| SqlError::Execution(format!("table '{}' not found", table)))?;

            // Валидация: все колонки из SET существуют
            let mut set_indices = Vec::with_capacity(assignments.len());
            for (col, _) in &assignments {
                let idx = meta
                    .columns
                    .iter()
                    .position(|c| &c.name == col)
                    .ok_or_else(|| SqlError::Execution(format!("unknown column '{}'", col)))?;
                set_indices.push(idx);
            }

            let raw = db.scan_rows_at(txn, &table)?;
            let mut updated = 0u64;

            for (row_id, bytes) in raw {
                let row = decode_row(&bytes, &meta.columns)?;
                let matches = match &where_clause {
                    None => true,
                    Some(w) => value_truthy(&eval_expr(w, &row, &meta.columns)?)?,
                };
                if !matches {
                    continue;
                }

                // Клонируем строку, применяем присваивания
                let mut new_row = row.clone();
                for ((_, expr), &idx) in assignments.iter().zip(set_indices.iter()) {
                    new_row[idx] = eval_expr(expr, &row, &meta.columns)?;
                }

                // Убрать из индексов по старым значениям
                let mut meta_mut = meta.clone();
                let ch1 = update_indexes_for_row(db, txn, &mut meta_mut, row_id, &row, false)?;
                let new_bytes = encode_row(&new_row, &meta.columns)?;
                if db.update_row(txn, &table, row_id, &new_bytes)? {
                    let ch2 = update_indexes_for_row(db, txn, &mut meta_mut, row_id, &new_row, true)?;
                    if ch1 || ch2 {
                        db.replace_table_meta(txn, &meta_mut)?;
                    }
                    updated += 1;
                } else if ch1 {
                    db.replace_table_meta(txn, &meta_mut)?;
                }
            }

            Ok(QueryResult::message(format!(
                "Updated {} rows in '{}'", updated, table
            )))
        }        
        Statement::Delete { table, where_clause } => {
            let meta = db
                .get_table(&table)?
                .ok_or_else(|| SqlError::Execution(format!("table '{}' not found", table)))?;

            let raw = db.scan_rows_at(txn, &table)?;
            let mut deleted = 0u64;
            for (row_id, bytes) in raw {
                let row = decode_row(&bytes, &meta.columns)?;
                let matches = match &where_clause {
                    None => true,
                    Some(w) => value_truthy(&eval_expr(w, &row, &meta.columns)?)?,
                };
                if matches {
                    let mut meta_mut = meta.clone();
                    if update_indexes_for_row(db, txn, &mut meta_mut, row_id, &row, false)? {
                        db.replace_table_meta(txn, &meta_mut)?;
                    }
                    if db.delete_row(txn, &table, row_id)? {
                        deleted += 1;
                    }
                }
            }
            Ok(QueryResult::message(format!(
                "Deleted {} rows from '{}'", deleted, table
            )))
        }
        Statement::Vacuum => {
            let removed = db.vacuum(txn)?;
            Ok(QueryResult::message(format!("VACUUM: {} dead version(s) removed", removed)))
        }
        Statement::Explain { .. } => Err(SqlError::Execution(
            "nested EXPLAIN is not allowed".into()
        )),
        Statement::Begin | Statement::Commit | Statement::Rollback => {
            Err(SqlError::Execution(
                "transaction control must go through execute_parsed".into()
            ))
        }
        Statement::CreateIndex { name, table, column, unique } => {
            let meta = db
                .get_table(&table)?
                .ok_or_else(|| SqlError::Execution(format!("table '{}' not found", table)))?;

            if meta.indexes.iter().any(|i| i.name == name) {
                return Err(SqlError::Execution(format!("index '{}' already exists", name)));
            }

            let col_idx = meta
                .columns
                .iter()
                .position(|c| c.name == column)
                .ok_or_else(|| SqlError::Execution(format!("unknown column '{}'", column)))?;

            if meta.columns[col_idx].kind != ColumnType::U64 {
                return Err(SqlError::Execution(
                    "indexes on non-INTEGER columns are not supported in v1".into(),
                ));
            }

            // Собрать пары (column_value → [row_id, ...])
            let mut pairs: std::collections::BTreeMap<u64, Vec<u64>> =
                std::collections::BTreeMap::new();
            let raw = db.scan_rows_at(txn, &table)?;
            for (row_id, bytes) in raw {
                let row = decode_row(&bytes, &meta.columns)?;
                if let Value::U64(v) = &row[col_idx] {
                    pairs.entry(*v).or_default().push(row_id);
                }
            }

            // Построить B-tree индекса
            // Построить B-tree индекса — одна операция, финальный root
            let empty_root = db.create_index_btree(txn)?;
            let mut bulk: Vec<(u64, Vec<u8>)> = Vec::with_capacity(pairs.len());
            for (key, row_ids) in pairs {
                let mut packed = Vec::with_capacity(row_ids.len() * 8);
                for r in &row_ids {
                    packed.extend_from_slice(&r.to_le_bytes());
                }
                bulk.push((key, packed));
            }
            let idx_root = db.bulk_insert_btree(txn, empty_root, bulk)?;

            // Обновить метаданные таблицы
            db.add_index_meta(txn, meta.id, IndexMeta {
                name: name.clone(),
                column: column.clone(),
                root: idx_root,
                unique,
            })?;

            Ok(QueryResult::message(format!(
                "Index '{}' created on {}({})", name, table, column
            )))
        }

        Statement::DropIndex { name } => {
            // Найти таблицу, которая содержит этот индекс
            let tables = db.list_tables()?;
            let mut owner: Option<TableMeta> = None;
            for t in &tables {
                if t.indexes.iter().any(|i| i.name == name) {
                    owner = Some(t.clone());
                    break;
                }
            }
            let mut meta = owner
                .ok_or_else(|| SqlError::Execution(format!("index '{}' not found", name)))?;
            meta.indexes.retain(|i| i.name != name);
            db.replace_table_meta(txn, &meta)?;
            Ok(QueryResult::message(format!("Index '{}' dropped", name)))
        }
    }
}

// ---------- Projection ----------

enum ProjectionItem {
    Column(usize),
    Expr(Expr),
}

fn resolve_projection(
    items: &[SelectItem],
    columns: &[Column],
) -> Result<(Vec<String>, Vec<ProjectionItem>), SqlError> {
    if items.len() == 1 && matches!(items[0], SelectItem::Star) {
        let headers = columns.iter().map(|c| c.name.clone()).collect();
        let indices = (0..columns.len()).map(ProjectionItem::Column).collect();
        return Ok((headers, indices));
    }
    let mut headers = Vec::with_capacity(items.len());
    let mut projection = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Column { name, alias } => {
                let i = columns
                    .iter()
                    .position(|c| &c.name == name)
                    .ok_or_else(|| SqlError::Execution(format!("unknown column '{}'", name)))?;
                headers.push(alias.clone().unwrap_or_else(|| name.clone()));
                projection.push(ProjectionItem::Column(i));
            }
            SelectItem::Expr { expr, alias } => {
                let h = alias.clone().unwrap_or_else(|| format!("expr_{}", headers.len() + 1));
                headers.push(h);
                projection.push(ProjectionItem::Expr(expr.clone()));
            }
            SelectItem::Star => {
                return Err(SqlError::Execution(
                    "'*' cannot be combined with other columns".into(),
                ));
            }
            SelectItem::Aggregate { .. } => {
                return Err(SqlError::Execution(
                    "internal: aggregate reached projection".into()
                ));
            }
        }
    }
    Ok((headers, projection))
}

enum OrderTarget {
    Column(usize),
    Expr(Expr),
}

fn resolve_order_by_target(
    order_by_name: &str,
    items: &[SelectItem],
    meta_columns: &[Column],
) -> Result<Option<OrderTarget>, SqlError> {
    for item in items {
        match item {
            SelectItem::Column { name, alias: Some(a) } if a == order_by_name => {
                let idx = meta_columns
                    .iter()
                    .position(|c| &c.name == name)
                    .ok_or_else(|| SqlError::Execution(format!(
                        "unknown column '{}' (used as alias '{}')", name, a)))?;
                return Ok(Some(OrderTarget::Column(idx)));
            }
            SelectItem::Expr { expr, alias: Some(a) } if a == order_by_name => {
                return Ok(Some(OrderTarget::Expr(expr.clone())));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Найти `max(existing_value) + 1` для auto-increment-колонки.
/// O(N) scan: для маленькой таблицы (до ~10k строк) — приемлемо.
fn compute_next_auto_value(
    db: &mut Database,
    txn: TxnId,
    table: &str,
    col_idx: usize,
    meta: &TableMeta,
) -> Result<u64, SqlError> {
    let rows = db.scan_rows_at(txn, table)?;
    let mut max_val: u64 = 0;
    for (_rid, bytes) in rows {
        let row = decode_row(&bytes, &meta.columns)?;
        if let Value::U64(n) = &row[col_idx] {
            if *n > max_val {
                max_val = *n;
            }
        }
    }
    Ok(max_val + 1)
}

fn apply_limit_offset(
    rows: Vec<Vec<Value>>,
    limit: Option<u64>,
    offset: Option<u64>,
) -> Vec<Vec<Value>> {
    let off = offset.unwrap_or(0) as usize;
    match limit {
        Some(l) => rows.into_iter().skip(off).take(l as usize).collect(),
        None => rows.into_iter().skip(off).collect(),
    }
}

fn execute_aggregate_query(
    columns: Vec<SelectItem>,
    group_by: Vec<String>,
    having: Option<Expr>,                              // ← NEW
    order_by: Option<OrderBy>,
    rows: Vec<Vec<Value>>,
    columns_meta: &[Column],
) -> Result<QueryResult, SqlError> {
    // ---------- Без GROUP BY: одна строка со всеми агрегатами ----------
    if group_by.is_empty() {
        for item in &columns {
            if !matches!(item, SelectItem::Aggregate { .. }) {
                return Err(SqlError::Execution(
                    "cannot mix aggregate and non-aggregate columns without GROUP BY"
                        .into(),
                ));
            }
        }
        if order_by.is_some() {
            return Err(SqlError::Execution(
                "ORDER BY with aggregates requires GROUP BY".into(),
            ));
        }

        // HAVING без GROUP BY: одна «группа» = все строки.
        // Если HAVING ложно — результат пустой (0 строк).
        if let Some(h) = &having {
            if !eval_having(h, &rows, columns_meta)? {
                let mut headers = Vec::with_capacity(columns.len());
                for item in &columns {
                    if let SelectItem::Aggregate { func, arg, alias } = item {
                        let (default_h, _) =
                            compute_aggregate(*func, arg.as_deref(), &[], columns_meta)?;
                        headers.push(alias.clone().unwrap_or(default_h));
                    }
                }
                return Ok(QueryResult::select(headers, vec![]));
            }
        }

        let mut headers = Vec::with_capacity(columns.len());
        let mut result_row = Vec::with_capacity(columns.len());
        for item in &columns {
            if let SelectItem::Aggregate { func, arg, alias } = item {
                let (default_h, v) =
                    compute_aggregate(*func, arg.as_deref(), &rows, columns_meta)?;
                headers.push(alias.clone().unwrap_or(default_h));
                result_row.push(v);
            }
        }
        return Ok(QueryResult::select(headers, vec![result_row]));
    }

    /// Вычислить HAVING-выражение для одной группы.
/// Агрегаты считаются по `group_rows`, колонки берутся из первой строки группы
/// (все строки группы имеют одинаковые значения GROUP BY-колонок).
fn eval_having(
    having: &Expr,
    group_rows: &[Vec<Value>],
    columns_meta: &[Column],
) -> Result<bool, SqlError> {
    let v = eval_having_value(having, group_rows, columns_meta)?;
    value_truthy(&v)
}

fn eval_having_value(
    expr: &Expr,
    group_rows: &[Vec<Value>],
    columns_meta: &[Column],
) -> Result<Value, SqlError> {
    match expr {
        Expr::Literal(Literal::Int(n)) => {
            if *n < 0 { Ok(Value::I64(*n)) } else { Ok(Value::U64(*n as u64)) }
        }
        Expr::Literal(Literal::Str(s)) => Ok(Value::Text(s.clone())),
        Expr::Literal(Literal::Null) => Ok(Value::Null),
        Expr::Column(name) => {
            let idx = columns_meta
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| SqlError::Execution(format!("unknown column '{}'", name)))?;
            let first = group_rows.first().ok_or_else(|| {
                SqlError::Execution("empty group in HAVING".into())
            })?;
            Ok(first[idx].clone())
        }
        Expr::Aggregate { func, arg } => {
            let (_, v) = compute_aggregate(*func, arg.as_deref(), group_rows, columns_meta)?;
            Ok(v)
        }
        Expr::Neg(inner) => match eval_having_value(inner, group_rows, columns_meta)? {
            Value::U64(n) => Ok(Value::I64(-(n as i64))),
            Value::I64(n) => Ok(Value::I64(-n)),
            Value::F64(n) => Ok(Value::F64(-n)),
            other => Err(SqlError::Execution(format!("cannot negate {:?}", other))),
        },
        Expr::BinaryOp { left, op, right } => {
            let l = eval_having_value(left, group_rows, columns_meta)?;
            let r = eval_having_value(right, group_rows, columns_meta)?;
            match op {
                BinOp::And => {
                    let lv = value_truthy(&l)?;
                    let rv = value_truthy(&r)?;
                    Ok(Value::U64(if lv && rv { 1 } else { 0 }))
                }
                BinOp::Or => {
                    let lv = value_truthy(&l)?;
                    let rv = value_truthy(&r)?;
                    Ok(Value::U64(if lv || rv { 1 } else { 0 }))
                }
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => eval_arith(l, r, *op),
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq
                | BinOp::Gt | BinOp::GtEq => {
                    let cmp = compare_values(&l, &r)?;
                    let ok = match op {
                        BinOp::Eq => cmp == Ordering::Equal,
                        BinOp::NotEq => cmp != Ordering::Equal,
                        BinOp::Lt => cmp == Ordering::Less,
                        BinOp::LtEq => cmp != Ordering::Greater,
                        BinOp::Gt => cmp == Ordering::Greater,
                        BinOp::GtEq => cmp != Ordering::Less,
                        _ => unreachable!(),
                    };
                    Ok(Value::U64(if ok { 1 } else { 0 }))
                }
            }
        }
    }
}

    // ---------- С GROUP BY: валидация ----------

    // 1) Все group_by колонки существуют
    let mut group_indices = Vec::with_capacity(group_by.len());
    for col_name in &group_by {
        let idx = columns_meta
            .iter()
            .position(|c| &c.name == col_name)
            .ok_or_else(|| SqlError::Execution(format!(
                "unknown GROUP BY column '{}'", col_name)))?;
        group_indices.push(idx);
    }

    // 2) Все SelectItem::Column должны быть в group_by
    for item in &columns {
        if let SelectItem::Column { name, .. } = item {
            if !group_by.contains(name) {
                return Err(SqlError::Execution(format!(
                    "column '{}' must appear in GROUP BY or be wrapped in aggregate",
                    name
                )));
            }
        }
    }
    // Expr и Star с GROUP BY пока не поддерживаем
    for item in &columns {
        match item {
            SelectItem::Expr { .. } => {
                return Err(SqlError::Execution(
                    "expressions in SELECT with GROUP BY are not yet supported".into(),
                ));
            }
            SelectItem::Star => {
                return Err(SqlError::Execution(
                    "'*' is not allowed with GROUP BY".into(),
                ));
            }
            _ => {}
        }
    }

    // ---------- Заголовки ----------
    let mut headers = Vec::with_capacity(columns.len());
    for item in &columns {
        match item {
            SelectItem::Aggregate { func, arg, alias } => {
                let (default_h, _) =
                    compute_aggregate(*func, arg.as_deref(), &[], columns_meta)?;
                headers.push(alias.clone().unwrap_or(default_h));
            }
            SelectItem::Column { name, alias } => {
                headers.push(alias.clone().unwrap_or_else(|| name.clone()));
            }
            _ => unreachable!(),  // проверено выше
        }
    }

    // ---------- Группировка ----------
    let mut groups: BTreeMap<GroupKey, Vec<Vec<Value>>> = BTreeMap::new();
    for row in rows {
        let key = GroupKey(group_indices.iter().map(|&i| row[i].clone()).collect());
        groups.entry(key).or_default().push(row);
    }

    // ---------- Проекция по группам ----------
    let mut projected_rows = Vec::with_capacity(groups.len());
    for (_key, group_rows) in groups {
        // NEW: HAVING фильтрует группы
        if let Some(h) = &having {
            if !eval_having(h, &group_rows, columns_meta)? {
                continue;
            }
        }
        let mut result_row = Vec::with_capacity(columns.len());
        for item in &columns {
            match item {
                SelectItem::Aggregate { func, arg, alias: _ } => {
                    let (_, v) =
                        compute_aggregate(*func, arg.as_deref(), &group_rows, columns_meta)?;
                    result_row.push(v);
                }
                SelectItem::Column { name, alias: _ } => {
                    let idx = columns_meta
                        .iter()
                        .position(|c| &c.name == name)
                        .ok_or_else(|| SqlError::Execution(format!(
                            "unknown column '{}'", name)))?;
                    result_row.push(group_rows[0][idx].clone());
                }
                _ => unreachable!(),
            }
        }
        projected_rows.push(result_row);
    }

    // ---------- ORDER BY: по алиасу (headers) ----------
    if let Some(OrderBy { column, ascending }) = order_by {
        let idx = headers
            .iter()
            .position(|h| h == &column)
            .ok_or_else(|| SqlError::Execution(format!(
                "unknown ORDER BY column '{}' in aggregate result", column)))?;
        projected_rows.sort_by(|a, b| {
            let ord = compare_values(&a[idx], &b[idx]).unwrap_or(Ordering::Equal);
            if ascending { ord } else { ord.reverse() }
        });
    }

    Ok(QueryResult::select(headers, projected_rows))
}

// ---------- Eval ----------

fn eval_expr(expr: &Expr, row: &[Value], columns: &[Column]) -> Result<Value, SqlError> {
    match expr {
        Expr::Literal(Literal::Int(n)) => {
            if *n < 0 { Ok(Value::I64(*n)) } else { Ok(Value::U64(*n as u64)) }
        }
        Expr::Literal(Literal::Str(s)) => Ok(Value::Text(s.clone())),
        Expr::Literal(Literal::Null) => Ok(Value::Null),
        Expr::Column(name) => {
            let idx = columns
                .iter()
                .position(|c| &c.name == name)
                .ok_or_else(|| SqlError::Execution(format!("unknown column '{}'", name)))?;
            Ok(row[idx].clone())
        }
        Expr::Neg(inner) => {
            match eval_expr(inner, row, columns)? {
                Value::U64(n) => Ok(Value::I64(-(n as i64))),
                Value::I64(n) => Ok(Value::I64(-n)),
                Value::F64(n) => Ok(Value::F64(-n)),
                other => Err(SqlError::Execution(format!("cannot negate {:?}", other))),
            }
        }
        Expr::Aggregate { .. } => Err(SqlError::Execution(
            "aggregate functions are only allowed in HAVING (and not yet supported there)".into()
        )),
        Expr::BinaryOp { left, op, right } => {
            let l = eval_expr(left, row, columns)?;
            let r = eval_expr(right, row, columns)?;
            match op {
                BinOp::And => {
                    let lv = value_truthy(&l)?;
                    let rv = value_truthy(&r)?;
                    Ok(Value::U64(if lv && rv { 1 } else { 0 }))
                }
                BinOp::Or => {
                    let lv = value_truthy(&l)?;
                    let rv = value_truthy(&r)?;
                    Ok(Value::U64(if lv || rv { 1 } else { 0 }))
                }
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                    eval_arith(l, r, *op)
                }
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq
                | BinOp::Gt | BinOp::GtEq => {
                    let cmp = compare_values(&l, &r)?;
                    let ok = match op {
                        BinOp::Eq => cmp == Ordering::Equal,
                        BinOp::NotEq => cmp != Ordering::Equal,
                        BinOp::Lt => cmp == Ordering::Less,
                        BinOp::LtEq => cmp != Ordering::Greater,
                        BinOp::Gt => cmp == Ordering::Greater,
                        BinOp::GtEq => cmp != Ordering::Less,
                        _ => unreachable!(),
                    };
                    Ok(Value::U64(if ok { 1 } else { 0 }))
                }
            }
        }
    }
}

fn eval_arith(l: Value, r: Value, op: BinOp) -> Result<Value, SqlError> {
    let (a, b) = match (&l, &r) {
        (Value::U64(a), Value::U64(b)) => (*a as i64, *b as i64),
        (Value::I64(a), Value::I64(b)) => (*a, *b),
        (Value::U64(a), Value::I64(b)) => (*a as i64, *b),
        (Value::I64(a), Value::U64(b)) => (*a, *b as i64),
        _ => return Err(SqlError::Execution(format!(
            "cannot do arithmetic on {:?} and {:?}", l, r
        ))),
    };
    let result = match op {
        BinOp::Add => a.wrapping_add(b),
        BinOp::Sub => a.wrapping_sub(b),
        BinOp::Mul => a.wrapping_mul(b),
        BinOp::Div => {
            if b == 0 {
                return Err(SqlError::Execution("division by zero".into()));
            }
            a / b
        }
        _ => unreachable!(),
    };
    if result >= 0 {
        Ok(Value::U64(result as u64))
    } else {
        Ok(Value::I64(result))
    }
}

/// Извлечь из WHERE диапазон (start..end) для колонки с индексом.
/// Возвращает None, если условие не подходит под индекс (Str/Null/отрицательные,
/// AND/OR/NotEq, граничные вырожденные случаи).
struct IndexRange {
    column: String,
    start: u64,
    end: Option<u64>,
    condition: String,
}

// ---------- Группировка (E1.2b) ----------

#[derive(Clone)]
struct GroupKey(Vec<Value>);

impl PartialEq for GroupKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for GroupKey {}

impl PartialOrd for GroupKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GroupKey {
    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.0.len().min(other.0.len());
        for i in 0..n {
            match compare_values(&self.0[i], &other.0[i]) {
                Ok(o) if o != Ordering::Equal => return o,
                Ok(_) => continue,
                Err(_) => continue,   // несравнимые значения считаем равными
            }
        }
        self.0.len().cmp(&other.0.len())
    }
}

fn extract_range_from_where(expr: &Expr) -> Option<IndexRange> {
    let Expr::BinaryOp { left, op, right } = expr else {
        return None;
    };

    // Приводим к виду (колонка, литерал, оператор)
    let (col, lit, norm_op) = match (left.as_ref(), right.as_ref()) {
        (Expr::Column(c), Expr::Literal(l)) => (c.clone(), l.clone(), *op),
        (Expr::Literal(l), Expr::Column(c)) => {
            let rev = match op {
                BinOp::Lt => BinOp::Gt,
                BinOp::LtEq => BinOp::GtEq,
                BinOp::Gt => BinOp::Lt,
                BinOp::GtEq => BinOp::LtEq,
                BinOp::Eq => BinOp::Eq,
                _ => return None,   // NotEq / And / Or — не индексируем
            };
            (c.clone(), l.clone(), rev)
        }
        _ => return None,
    };

    let n = match lit {
        Literal::Int(v) if v >= 0 => v as u64,
        _ => return None,   // отрицательные, Str, Null → SeqScan
    };

    let (start, end, op_str) = match norm_op {
        BinOp::Eq   => (n, Some(n), "="),
        BinOp::Gt => {
            if n == u64::MAX { return None; }
            (n + 1, None, ">")
        }
        BinOp::GtEq => (n, None, ">="),
        BinOp::Lt => {
            if n == 0 { return None; }
            (0, Some(n - 1), "<")
        }
        BinOp::LtEq => (0, Some(n), "<="),
        _ => return None,
    };

    Some(IndexRange {
        column: col.clone(),
        start,
        end,
        condition: format!("{} {} {}", col, op_str, n),
    })
}

fn try_index_lookup(
    db: &mut Database,
    txn: TxnId,
    meta: &TableMeta,
    where_clause: &Option<Expr>,
) -> Result<Option<Vec<(u64, Vec<u8>)>>, SqlError> {
    let Some(expr) = where_clause else { return Ok(None); };
    let Some(range) = extract_range_from_where(expr) else { return Ok(None); };

    let Some(idx) = meta.indexes.iter().find(|i| i.column == range.column) else {
        return Ok(None);
    };

    // Индексы в v1 — только для U64
    let col_idx = meta
        .columns
        .iter()
        .position(|c| c.name == range.column)
        .ok_or_else(|| SqlError::Execution(format!(
            "index '{}' refers to unknown column '{}'", idx.name, idx.column
        )))?;
    if meta.columns[col_idx].kind != ColumnType::U64 {
        return Ok(None);
    }

    let pairs = db.scan_range_btree(idx.root, range.start, range.end)?;

    let mut out = Vec::new();
    for (_key, packed) in pairs {
        for chunk in packed.chunks_exact(8) {
            let rid = u64::from_le_bytes(chunk.try_into().unwrap());
            if let Some(bytes) = db.get_row_at(txn, &meta.name, rid)? {
                out.push((rid, bytes));
            }
        }
    }
    Ok(Some(out))
}

fn find_usable_index<'a>(
    meta: &'a TableMeta,
    where_clause: &Option<Expr>,
) -> Option<(&'a IndexMeta, String)> {
    let expr = where_clause.as_ref()?;
    let range = extract_range_from_where(expr)?;
    let idx = meta.indexes.iter().find(|i| i.column == range.column)?;
    let col_idx = meta.columns.iter().position(|c| c.name == range.column)?;
    if meta.columns[col_idx].kind != ColumnType::U64 {
        return None;
    }
    Some((idx, range.condition))
}

fn compute_aggregate(
    func: crate::sql::parser::AggFunc,
    col: Option<&str>,
    rows: &[Vec<Value>],
    columns: &[Column],
) -> Result<(String, Value), SqlError> {
    use crate::sql::parser::AggFunc;

    let col_idx = match col {
        Some(name) => Some(
            columns
                .iter()
                .position(|c| c.name == name)
                .ok_or_else(|| SqlError::Execution(format!("unknown column '{}'", name)))?,
        ),
        None => None,
    };

    match func {
        AggFunc::Count => {
            // Пока NULL не отличается от 0/"" — COUNT(col) == COUNT(*).
            // См. «Ограничения» в конце.
            let n = rows.len() as u64;
            let header = match col {
                Some(c) => format!("COUNT({})", c),
                None => "COUNT(*)".into(),
            };
            Ok((header, Value::U64(n)))
        }

        AggFunc::Sum => {
            let idx = col_idx.ok_or_else(|| SqlError::Execution("SUM requires a column".into()))?;
            let mut sum: i128 = 0;
            for row in rows {
                match &row[idx] {
                    Value::U64(n) => sum += *n as i128,
                    Value::I64(n) => sum += *n as i128,
                    Value::Null => {}
                    _ => return Err(SqlError::Execution(format!(
                        "SUM on non-numeric column '{}'", columns[idx].name))),
                }
            }
            let v = if sum >= 0 && sum <= u64::MAX as i128 {
                Value::U64(sum as u64)
            } else {
                Value::I64(sum as i64)
            };
            Ok((format!("SUM({})", columns[idx].name), v))
        }

        AggFunc::Avg => {
            let idx = col_idx.ok_or_else(|| SqlError::Execution("AVG requires a column".into()))?;
            let mut sum: f64 = 0.0;
            let mut count: u64 = 0;
            for row in rows {
                match &row[idx] {
                    Value::U64(n) => { sum += *n as f64; count += 1; }
                    Value::I64(n) => { sum += *n as f64; count += 1; }
                    Value::Null => {}
                    _ => return Err(SqlError::Execution(format!(
                        "AVG on non-numeric column '{}'", columns[idx].name))),
                }
            }
            let v = if count > 0 { Value::F64(sum / count as f64) } else { Value::Null };
            Ok((format!("AVG({})", columns[idx].name), v))
        }

        AggFunc::Min | AggFunc::Max => {
            let is_min = matches!(func, AggFunc::Min);
            let idx = col_idx.ok_or_else(|| SqlError::Execution(
                "MIN/MAX requires a column".into()))?;
            let mut best: Option<Value> = None;
            for row in rows {
                let v = &row[idx];
                if matches!(v, Value::Null) { continue; }
                best = Some(match best {
                    None => v.clone(),
                    Some(cur) => {
                        let cmp = compare_values(&cur, v)?;
                        let replace = if is_min {
                            cmp == Ordering::Greater
                        } else {
                            cmp == Ordering::Less
                        };
                        if replace { v.clone() } else { cur }
                    }
                });
            }
            let v = best.unwrap_or(Value::Null);
            let name = if is_min { "MIN" } else { "MAX" };
            Ok((format!("{}({})", name, columns[idx].name), v))
        }
    }
}

fn value_truthy(v: &Value) -> Result<bool, SqlError> {
    match v {
        Value::U64(n) => Ok(*n != 0),
        Value::I64(n) => Ok(*n != 0),
        Value::Null => Ok(false),
        Value::Text(_) => Err(SqlError::Execution("expected boolean, got text".into())),
        Value::F64(n) => Ok(*n != 0.0),
    }
}

fn compare_values(l: &Value, r: &Value) -> Result<Ordering, SqlError> {
    match (l, r) {
        (Value::U64(a), Value::U64(b)) => Ok(a.cmp(b)),
        (Value::I64(a), Value::I64(b)) => Ok(a.cmp(b)),
        (Value::U64(a), Value::I64(b)) => {
            if *b < 0 { Ok(Ordering::Greater) } else { Ok(a.cmp(&(*b as u64))) }
        }
        (Value::I64(a), Value::U64(b)) => {
            if *a < 0 { Ok(Ordering::Less) } else { Ok((*a as u64).cmp(b)) }
        }
        (Value::Text(a), Value::Text(b)) => Ok(a.cmp(b)),
        (Value::Null, Value::Null) => Ok(Ordering::Equal),
        (Value::F64(a), Value::F64(b)) => Ok(a.partial_cmp(b).unwrap_or(Ordering::Equal)),
        (Value::F64(_), _) | (_, Value::F64(_)) => Err(SqlError::Execution(
            "cannot compare floating-point with non-float".into(),
        )),
        _ => Err(SqlError::Execution(format!(
            "cannot compare {:?} and {:?}", l, r
        ))),
    }
}

// ---------- Row encoding ----------

fn encode_row(values: &[Value], columns: &[Column]) -> Result<Vec<u8>, SqlError> {
    if values.len() != columns.len() {
        return Err(SqlError::Execution(format!(
            "expected {} values, got {}", columns.len(), values.len()
        )));
    }
    let mut buf = Vec::new();
    for (v, col) in values.iter().zip(columns) {
        match (v, col.kind) {
            (Value::U64(n), ColumnType::U64) => buf.extend_from_slice(&n.to_le_bytes()),
            (Value::I64(n), ColumnType::U64) => {
                if *n < 0 {
                    return Err(SqlError::Execution(format!(
                        "cannot insert negative {} into U64 column '{}'", n, col.name
                    )));
                }
                buf.extend_from_slice(&(*n as u64).to_le_bytes());
            }
            (Value::Null, ColumnType::U64) => buf.extend_from_slice(&0u64.to_le_bytes()),
            (Value::Text(s), ColumnType::Text) => {
                let b = s.as_bytes();
                buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
                buf.extend_from_slice(b);
            }
            (Value::Null, ColumnType::Text) => buf.extend_from_slice(&0u32.to_le_bytes()),
            (Value::F64(_), _) => {                      // ← ПЕРЕД catch-all
                return Err(SqlError::Execution(
                    "F64 values cannot be stored (computed only)".into()
                ));
            }
            (v, kind) => {                               // ← catch-all ПОСЛЕДНИМ
                return Err(SqlError::Execution(format!(
                    "type mismatch: {:?} for column '{}' ({:?})", v, col.name, kind
                )));
            }
        }
    }
    Ok(buf)
}

pub fn decode_row(bytes: &[u8], columns: &[Column]) -> Result<Vec<Value>, SqlError> {
    let mut out = Vec::with_capacity(columns.len());
    let mut pos = 0;
    for col in columns {
        match col.kind {
            ColumnType::U64 => {
                if pos + 8 > bytes.len() {
                    return Err(SqlError::Execution("corrupt row: short u64".into()));
                }
                let n = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
                pos += 8;
                out.push(Value::U64(n));
            }
            ColumnType::Text => {
                if pos + 4 > bytes.len() {
                    return Err(SqlError::Execution("corrupt row: short text header".into()));
                }
                let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                if pos + len > bytes.len() {
                    return Err(SqlError::Execution("corrupt row: text overflow".into()));
                }
                let s = String::from_utf8(bytes[pos..pos + len].to_vec())
                    .map_err(|e| SqlError::Execution(format!("invalid UTF-8: {}", e)))?;
                pos += len;
                out.push(Value::Text(s));
            }
            _ => {
                return Err(SqlError::Execution(format!(
                    "unsupported column type {:?}", col.kind
                )));
            }
        }
    }
    Ok(out)
}

fn explain_result(stmt: &Statement, db: &mut Database) -> Result<QueryResult, SqlError> {
    let mut lines = Vec::new();
    build_plan(stmt, db, 0, &mut lines)?;
    let body = lines
        .iter()
        .map(|l| format!("  {}", l))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(QueryResult::message(format!("Query plan:\n{}", body)))
}

fn build_plan(
    stmt: &Statement,
    db: &mut Database,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), SqlError> {
    let indent = "  ".repeat(depth);
    match stmt {
        Statement::Explain { .. } => {
            return Err(SqlError::Execution("nested EXPLAIN is not allowed".into()));
        }
        Statement::CreateTable { name, columns } => {
            out.push(format!(
                "{}CreateTable(name=\"{}\", cols={})",
                indent, name, columns.len()
            ));
        }
        Statement::DropTable { name } => {
            out.push(format!("{}DropTable(name=\"{}\")", indent, name));
        }
        Statement::Insert { table, columns: _, values } => {
            require_table(db, table)?;
            out.push(format!(
                "{}Insert(table=\"{}\", values={})",
                indent, table, values.len()
            ));
        }
        Statement::Update { table, assignments, where_clause } => {
            require_table(db, table)?;
            out.push(format!(
                "{}Update(table=\"{}\", assignments={})",
                indent, table, assignments.len()
            ));
            if let Some(w) = where_clause {
                out.push(format!("{}  Filter({})", indent, format_expr(w)));
            }
            out.push(format!("{}  SeqScan(table=\"{}\")", indent, table));
        }
        Statement::Delete { table, where_clause } => {
            require_table(db, table)?;
            out.push(format!("{}Delete(table=\"{}\")", indent, table));
            if let Some(w) = where_clause {
                out.push(format!("{}  Filter({})", indent, format_expr(w)));
            }
            out.push(format!("{}  SeqScan(table=\"{}\")", indent, table));
        }
        Statement::Select {
            table, table_alias: _, columns, where_clause, order_by, ..
        } => {
            require_table(db, table)?;

            let proj: Vec<String> = columns
                .iter()
                .map(|c| match c {
                    SelectItem::Star => "*".to_string(),
                    SelectItem::Column { name, alias } => match alias {
                        Some(a) => format!("{} AS {}", name, a),
                        None => name.clone(),
                    },
                    SelectItem::Aggregate { func, arg, alias } => {
                        let name = match func {
                            AggFunc::Count => "COUNT",
                            AggFunc::Sum => "SUM",
                            AggFunc::Avg => "AVG",
                            AggFunc::Min => "MIN",
                            AggFunc::Max => "MAX",
                        };
                        let base = match arg {
                            Some(c) => format!("{}({})", name, c),
                            None => format!("{}(*)", name),
                        };
                        match alias {
                            Some(a) => format!("{} AS {}", base, a),
                            None => base,
                        }
                    }
                    SelectItem::Expr { expr, alias } => match alias {
                        Some(a) => format!("{} AS {}", format_expr(expr), a),
                        None => format_expr(expr),
                    },
                })
                .collect();
            out.push(format!("{}Project([{}])", indent, proj.join(", ")));

            if columns.iter().any(|c| matches!(c, SelectItem::Aggregate { .. })) {
                out.push(format!("{}  Aggregate(no GROUP BY)", indent));
            }

            if let Some(OrderBy { column, ascending }) = order_by {
                out.push(format!(
                    "{}  Sort(by=\"{}\", dir={})",
                    indent,
                    column,
                    if *ascending { "ASC" } else { "DESC" }
                ));
            }

            let meta_for_plan = db
                .get_table(table)?
                .ok_or_else(|| SqlError::Execution(format!("table '{}' not found", table)))?;
            if let Some((idx, cond)) = find_usable_index(&meta_for_plan, where_clause) {
                out.push(format!(
                    "{}  IndexScan(index=\"{}\", condition=\"{}\")",
                    indent, idx.name, cond
                ));
            } else {
                if let Some(w) = where_clause {
                    out.push(format!("{}  Filter({})", indent, format_expr(w)));
                }
                out.push(format!("{}  SeqScan(table=\"{}\")", indent, table));
            }
        }
        Statement::Vacuum => {
            out.push(format!("{}Vacuum()", indent));
        }
        Statement::Begin => {
            out.push(format!("{}Begin()", indent));
        }
        Statement::Commit => {
            out.push(format!("{}Commit()", indent));
        }
        Statement::Rollback => {
            out.push(format!("{}Rollback()", indent));
        }
        Statement::CreateIndex { name, table, column, unique } => {
            out.push(format!(
                "{}CreateIndex(name=\"{}\", table=\"{}\", column=\"{}\", unique={})",
                indent, name, table, column, unique
            ));
        }
        Statement::DropIndex { name } => {
            out.push(format!("{}DropIndex(name=\"{}\")", indent, name));
        }
    }
    Ok(())
}

fn require_table(db: &mut Database, name: &str) -> Result<(), SqlError> {
    if db.get_table(name)?.is_none() {
        return Err(SqlError::Execution(format!("table '{}' not found", name)));
    }
    Ok(())
}

fn format_expr(e: &Expr) -> String {
    match e {
        Expr::Literal(Literal::Int(n)) => format!("{}", n),
        Expr::Literal(Literal::Str(s)) => format!("'{}'", s),
        Expr::Literal(Literal::Null) => "NULL".into(),
        Expr::Column(n) => n.clone(),
        Expr::Neg(inner) => format!("-{}", format_expr(inner)),
        Expr::Aggregate { func, arg } => {
            let name = match func {
                AggFunc::Count => "COUNT",
                AggFunc::Sum => "SUM",
                AggFunc::Avg => "AVG",
                AggFunc::Min => "MIN",
                AggFunc::Max => "MAX",
            };
            match arg {
                Some(c) => format!("{}({})", name, c),
                None => format!("{}(*)", name),
            }
        }
        Expr::BinaryOp { left, op, right } => {
            let op_s = match op {
                BinOp::Eq => "=", BinOp::NotEq => "!=",
                BinOp::Lt => "<", BinOp::LtEq => "<=",
                BinOp::Gt => ">", BinOp::GtEq => ">=",
                BinOp::And => "AND", BinOp::Or => "OR",
                BinOp::Add => "+", BinOp::Sub => "-",
                BinOp::Mul => "*", BinOp::Div => "/",
            };
            format!("{} {} {}", format_expr(left), op_s, format_expr(right))
        }
    }
}

/// Возвращает `(root_changed, new_root)`. `root_changed == true`, если
/// при вставке произошёл split корня — тогда вызывающий должен обновить
/// метаданные таблицы (новый root).
fn update_index_entry(
    db: &mut Database,
    txn: TxnId,
    root: crate::page::PageId,
    key: u64,
    row_id: u64,
    add: bool,
    unique: bool,
) -> Result<(bool, crate::page::PageId), SqlError> {
    let existing = db.get_from_btree(root, key)?;
    let mut row_ids: Vec<u64> = existing
        .as_deref()
        .map(|bytes| {
            bytes
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect()
        })
        .unwrap_or_default();

    if add {
        if unique && !row_ids.is_empty() && !row_ids.contains(&row_id) {
            return Err(SqlError::Execution(format!(
                "unique constraint violated on index (key = {})", key
            )));
        }
        if row_ids.contains(&row_id) {
            return Ok((false, root));
        }
        row_ids.push(row_id);
        row_ids.sort_unstable();
    } else {
        let before = row_ids.len();
        row_ids.retain(|&r| r != row_id);
        if row_ids.is_empty() {
            db.delete_from_btree(txn, root, key)?;
            return Ok((false, root));
        }
        if row_ids.len() == before {
            return Ok((false, root));
        }
    }

    let mut packed = Vec::with_capacity(row_ids.len() * 8);
    for r in &row_ids {
        packed.extend_from_slice(&r.to_le_bytes());
    }
    let new_root = db.insert_into_btree(txn, root, key, &packed)?;
    Ok((new_root != root, new_root))
}

/// Обновить все индексы таблицы для одной строки.
/// Обновить все индексы. Если какой-то root изменился (split корня),
/// обновляет `meta.indexes[i].root`. Возвращает `true`, если meta изменилась —
/// вызывающий должен сохранить meta в каталоге (`db.replace_table_meta`).
fn update_indexes_for_row(
    db: &mut Database,
    txn: TxnId,
    meta: &mut TableMeta,
    row_id: u64,
    row: &[Value],
    add: bool,
) -> Result<bool, SqlError> {
    let mut changed = false;
    for idx in meta.indexes.iter_mut() {
        let col_idx = meta
            .columns
            .iter()
            .position(|c| c.name == idx.column)
            .ok_or_else(|| SqlError::Execution(format!(
                "index '{}' refers to unknown column '{}'", idx.name, idx.column
            )))?;
        if let Value::U64(v) = row[col_idx] {
            let (root_changed, new_root) =
                update_index_entry(db, txn, idx.root, v, row_id, add, idx.unique)?;
            if root_changed {
                idx.root = new_root;
                changed = true;
            }
        }
    }
    Ok(changed)
}


// ---------- Tests ----------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data.db");
        let wal = dir.path().join("wal.log");
        (dir, data, wal)
    }

    #[test]
    fn create_insert_select() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();

        execute(&mut db, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO users VALUES (1, 'alice')").unwrap();
        execute(&mut db, "INSERT INTO users VALUES (2, 'bob')").unwrap();

        let r = execute(&mut db, "SELECT * FROM users").unwrap();
        assert_eq!(r.columns, vec!["id", "name"]);
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0], vec![Value::U64(1), Value::Text("alice".into())]);
        assert_eq!(r.rows[1], vec![Value::U64(2), Value::Text("bob".into())]);
    }

    #[test]
    fn select_projection() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 'x')").unwrap();

        let r = execute(&mut db, "SELECT b FROM t").unwrap();
        assert_eq!(r.columns, vec!["b"]);
        assert_eq!(r.rows, vec![vec![Value::Text("x".into())]]);
    }

    #[test]
    fn select_where_filter() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, name TEXT)").unwrap();
        for (i, n) in [(1, "a"), (2, "b"), (3, "c")] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({}, '{}')", i, n)).unwrap();
        }

        let r = execute(&mut db, "SELECT * FROM t WHERE id > 1").unwrap();
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][0], Value::U64(2));

        let r = execute(&mut db, "SELECT * FROM t WHERE name = 'b'").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], Value::U64(2));
    }

    #[test]
    fn select_order_by() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER)").unwrap();
        for n in [5, 2, 8, 1] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        let r = execute(&mut db, "SELECT * FROM t ORDER BY n").unwrap();
        let vals: Vec<u64> = r.rows.iter().map(|row| match row[0] {
            Value::U64(n) => n,
            _ => unreachable!(),
        }).collect();
        assert_eq!(vals, vec![1, 2, 5, 8]);

        let r = execute(&mut db, "SELECT * FROM t ORDER BY n DESC").unwrap();
        let vals: Vec<u64> = r.rows.iter().map(|row| match row[0] {
            Value::U64(n) => n,
            _ => unreachable!(),
        }).collect();
        assert_eq!(vals, vec![8, 5, 2, 1]);
    }

    #[test]
    fn delete_matching() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for n in [1, 2, 3, 4] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        let r = execute(&mut db, "DELETE FROM t WHERE id >= 3").unwrap();
        assert!(r.message.unwrap().contains("Deleted 2"));

        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        assert_eq!(r.rows.len(), 2);
    }

    #[test]
    fn drop_table() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "DROP TABLE t").unwrap();
        assert!(execute(&mut db, "SELECT * FROM t").is_err());
    }

    #[test]
    fn error_on_missing_table() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        assert!(execute(&mut db, "SELECT * FROM ghosts").is_err());
    }

    #[test]
    fn error_on_wrong_arity_insert() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        assert!(execute(&mut db, "INSERT INTO t VALUES (1)").is_err());
        assert!(execute(&mut db, "INSERT INTO t VALUES (1, 'x', 3)").is_err());
    }

    #[test]
    fn full_scenario_persists() {
        let (_dir, data, wal) = setup();
        {
            let mut db = Database::open(&data, &wal).unwrap();
            execute(&mut db, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
            execute(&mut db, "INSERT INTO users VALUES (1, 'alice')").unwrap();
            execute(&mut db, "INSERT INTO users VALUES (2, 'bob')").unwrap();
            execute(&mut db, "INSERT INTO users VALUES (3, 'carol')").unwrap();
            execute(&mut db, "DELETE FROM users WHERE id = 2").unwrap();
            db.flush().unwrap();
        }
        {
            let mut db = Database::open(&data, &wal).unwrap();
            let r = execute(&mut db, "SELECT * FROM users ORDER BY id").unwrap();
            assert_eq!(r.rows.len(), 2);
            assert_eq!(r.rows[0], vec![Value::U64(1), Value::Text("alice".into())]);
            assert_eq!(r.rows[1], vec![Value::U64(3), Value::Text("carol".into())]);
        }
    }

    #[test]
    fn where_with_and_or() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b INTEGER)").unwrap();
        for (a, b) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({}, {})", a, b)).unwrap();
        }
        let r = execute(&mut db, "SELECT * FROM t WHERE a = 1 AND b = 2").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0], vec![Value::U64(1), Value::U64(2)]);

        let r = execute(&mut db, "SELECT * FROM t WHERE a = 1 OR b = 2").unwrap();
        assert_eq!(r.rows.len(), 3);
    }
    #[test]
    fn update_with_where() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 'a')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (2, 'b')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (3, 'c')").unwrap();

        let r = execute(&mut db, "UPDATE t SET name = 'X' WHERE id = 2").unwrap();
        assert!(r.message.unwrap().contains("Updated 1"));

        let r = execute(&mut db, "SELECT * FROM t ORDER BY id").unwrap();
        assert_eq!(r.rows[0][1], Value::Text("a".into()));
        assert_eq!(r.rows[1][1], Value::Text("X".into()));
        assert_eq!(r.rows[2][1], Value::Text("c".into()));
    }

    #[test]
    fn update_all_rows() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER)").unwrap();
        for i in 1..=3 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap();
        }
        let r = execute(&mut db, "UPDATE t SET n = 0").unwrap();
        assert!(r.message.unwrap().contains("Updated 3"));
        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        for row in &r.rows {
            assert_eq!(row[0], Value::U64(0));
        }
    }
    #[test]
    fn count_star() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for i in 1..=5 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT COUNT(*) FROM t").unwrap();
        assert_eq!(r.rows, vec![vec![Value::U64(5)]]);
        assert_eq!(r.columns, vec!["COUNT(*)"]);
    }

    #[test]
    fn count_with_where() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER)").unwrap();
        for i in 1..=10 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT COUNT(*) FROM t WHERE n > 6").unwrap();
        assert_eq!(r.rows, vec![vec![Value::U64(4)]]);
    }

    #[test]
    fn sum_and_avg() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER)").unwrap();
        for i in [10, 20, 30] { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT SUM(n) FROM t").unwrap();
        assert_eq!(r.rows, vec![vec![Value::U64(60)]]);
        let r = execute(&mut db, "SELECT AVG(n) FROM t").unwrap();
        assert_eq!(r.rows, vec![vec![Value::F64(20.0)]]);
    }

    #[test]
    fn min_and_max() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER, s TEXT)").unwrap();
        for (n, s) in [(5, "b"), (1, "c"), (9, "a")] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({}, '{}')", n, s)).unwrap();
        }
        let r = execute(&mut db, "SELECT MIN(n), MAX(n) FROM t").unwrap();
        assert_eq!(r.rows, vec![vec![Value::U64(1), Value::U64(9)]]);

        let r = execute(&mut db, "SELECT MIN(s), MAX(s) FROM t").unwrap();
        assert_eq!(r.rows, vec![vec![Value::Text("a".into()), Value::Text("c".into())]]);
    }

    #[test]
    fn multiple_aggregates_in_one_query() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER)").unwrap();
        for i in 1..=4 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT COUNT(*), SUM(n), MIN(n), MAX(n) FROM t").unwrap();
        assert_eq!(r.columns, vec!["COUNT(*)", "SUM(n)", "MIN(n)", "MAX(n)"]);
        assert_eq!(r.rows, vec![vec![Value::U64(4), Value::U64(10), Value::U64(1), Value::U64(4)]]);
    }

    #[test]
    fn mixing_aggregate_and_column_fails() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 'x')").unwrap();
        assert!(execute(&mut db, "SELECT COUNT(*), a FROM t").is_err());
    }

    #[test]
    fn explain_select_simple() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        let r = execute(&mut db, "EXPLAIN SELECT * FROM t").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("Project([*])"));
        assert!(msg.contains("SeqScan(table=\"t\")"));
    }

    #[test]
    fn explain_with_filter_and_sort() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        let r = execute(&mut db,
            "EXPLAIN SELECT id FROM t WHERE id > 5 ORDER BY id DESC").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("Project([id])"));
        assert!(msg.contains("Sort(by=\"id\", dir=DESC)"));
        assert!(msg.contains("Filter(id > 5)"));
        assert!(msg.contains("SeqScan(table=\"t\")"));
    }

    #[test]
    fn explain_with_aggregate() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        let r = execute(&mut db, "EXPLAIN SELECT COUNT(*) FROM t").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("Project([COUNT(*)])"));
        assert!(msg.contains("Aggregate(no GROUP BY)"));
    }

    #[test]
    fn explain_insert() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER)").unwrap();
        let r = execute(&mut db, "EXPLAIN INSERT INTO t VALUES (1, 2)").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("Insert(table=\"t\", values=2)"));
    }

    #[test]
    fn explain_missing_table_errors() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        assert!(execute(&mut db, "EXPLAIN SELECT * FROM ghosts").is_err());
    }

    #[test]
    fn explain_does_not_execute() {
        // EXPLAIN CREATE TABLE не должен создавать таблицу
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "EXPLAIN CREATE TABLE t (id INTEGER)").unwrap();
        assert!(db.get_table("t").unwrap().is_none());
    }

    #[test]
    fn create_index_and_show_in_meta() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO users VALUES (1, 'a')").unwrap();
        execute(&mut db, "INSERT INTO users VALUES (2, 'b')").unwrap();
        execute(&mut db, "INSERT INTO users VALUES (1, 'c')").unwrap();
        execute(&mut db, "CREATE INDEX idx_users_id ON users (id)").unwrap();
        let meta = db.get_table("users").unwrap().unwrap();
        assert_eq!(meta.indexes.len(), 1);
        assert_eq!(meta.indexes[0].name, "idx_users_id");
        assert_eq!(meta.indexes[0].column, "id");
    }

    #[test]
    fn create_index_on_text_fails() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (name TEXT)").unwrap();
        assert!(execute(&mut db, "CREATE INDEX idx ON t (name)").is_err());
    }

    #[test]
    fn duplicate_index_name_fails() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        assert!(execute(&mut db, "CREATE INDEX idx ON t (id)").is_err());
    }

    #[test]
    fn drop_index() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "DROP INDEX idx").unwrap();
        let meta = db.get_table("t").unwrap().unwrap();
        assert!(meta.indexes.is_empty());
    }

    #[test]
    fn indexes_persist_across_reopen() {
        let (_dir, data, wal) = setup();
        {
            let mut db = Database::open(&data, &wal).unwrap();
            execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
            execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
            db.flush().unwrap();
        }
        let mut db = Database::open(&data, &wal).unwrap();
        let meta = db.get_table("t").unwrap().unwrap();
        assert_eq!(meta.indexes.len(), 1);
        assert_eq!(meta.indexes[0].name, "idx");
    }

        #[test]
    fn insert_updates_index() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (42)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (42)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (7)").unwrap();

        // Читаем индекс напрямую
        let meta = db.get_table("t").unwrap().unwrap();
        let idx_root = meta.indexes[0].root;
        let list_42 = db.get_from_btree(idx_root, 42).unwrap().unwrap();
        let ids_42: Vec<u64> = list_42.chunks_exact(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(ids_42.len(), 2);

        let list_7 = db.get_from_btree(idx_root, 7).unwrap().unwrap();
        let ids_7: Vec<u64> = list_7.chunks_exact(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(ids_7.len(), 1);

        assert!(db.get_from_btree(idx_root, 999).unwrap().is_none());
    }

    #[test]
    fn delete_updates_index() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (42)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (42)").unwrap();

        execute(&mut db, "DELETE FROM t WHERE id = 42").unwrap();

        let meta = db.get_table("t").unwrap().unwrap();
        let idx_root = meta.indexes[0].root;
        assert!(db.get_from_btree(idx_root, 42).unwrap().is_none());
    }

    #[test]
    fn update_shifts_index_key() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (2)").unwrap();
        execute(&mut db, "UPDATE t SET id = 10 WHERE id = 1").unwrap();

        let meta = db.get_table("t").unwrap().unwrap();
        let idx_root = meta.indexes[0].root;

        // Старого ключа 1 нет, есть 2 и 10
        assert!(db.get_from_btree(idx_root, 1).unwrap().is_none());
        assert!(db.get_from_btree(idx_root, 2).unwrap().is_some());
        assert!(db.get_from_btree(idx_root, 10).unwrap().is_some());
    }

    #[test]
    fn index_survives_reopen_with_data() {
        let (_dir, data, wal) = setup();
        {
            let mut db = Database::open(&data, &wal).unwrap();
            execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
            execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
            execute(&mut db, "INSERT INTO t VALUES (100, 'a')").unwrap();
            execute(&mut db, "INSERT INTO t VALUES (200, 'b')").unwrap();
            db.flush().unwrap();
        }
        let mut db = Database::open(&data, &wal).unwrap();
        let meta = db.get_table("t").unwrap().unwrap();
        let idx_root = meta.indexes[0].root;
        assert!(db.get_from_btree(idx_root, 100).unwrap().is_some());
        assert!(db.get_from_btree(idx_root, 200).unwrap().is_some());
    }

        #[test]
    fn index_scan_returns_correct_rows() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        for i in 0..1000u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({}, 'v{}')", i, i)).unwrap();
        }
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();

        let r = execute(&mut db, "SELECT s FROM t WHERE id = 500").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], Value::Text("v500".into()));
    }

    #[test]
    fn index_scan_duplicates() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (7, 'a')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (7, 'b')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (7, 'c')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (8, 'd')").unwrap();

        let mut r = execute(&mut db, "SELECT s FROM t WHERE id = 7").unwrap();
        r.rows.sort_by(|a, b| format!("{:?}", a).cmp(&format!("{:?}", b)));
        assert_eq!(r.rows.len(), 3);
    }

    #[test]
    fn index_scan_no_match() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (42)").unwrap();
        let r = execute(&mut db, "SELECT * FROM t WHERE id = 999").unwrap();
        assert_eq!(r.rows.len(), 0);
    }

    #[test]
    fn index_scan_after_update_and_delete() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        for (n, s) in [(1, "a"), (2, "b"), (3, "c")] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({}, '{}')", n, s)).unwrap();
        }
        execute(&mut db, "UPDATE t SET id = 20 WHERE id = 2").unwrap();
        execute(&mut db, "DELETE FROM t WHERE id = 3").unwrap();

        assert!(execute(&mut db, "SELECT * FROM t WHERE id = 2").unwrap().rows.is_empty());
        let r = execute(&mut db, "SELECT s FROM t WHERE id = 20").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], Value::Text("b".into()));
        assert!(execute(&mut db, "SELECT * FROM t WHERE id = 3").unwrap().rows.is_empty());
    }

    #[test]
    fn non_indexed_where_falls_back_to_scan() {
        // WHERE name = 'x' при индексе по id — индекс не подходит
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 'hello')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (2, 'world')").unwrap();

        let r = execute(&mut db, "SELECT * FROM t WHERE s = 'hello'").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], Value::U64(1));
    }

    #[test]
    fn range_where_falls_back_to_scan() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        for n in 1..=10u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        let r = execute(&mut db, "SELECT * FROM t WHERE id > 5").unwrap();
        assert_eq!(r.rows.len(), 5);
    }

    #[test]
    fn explain_shows_index_scan() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        let r = execute(&mut db, "EXPLAIN SELECT * FROM t WHERE id = 5").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("IndexScan(index=\"idx\", condition=\"id = 5\")"));
        assert!(!msg.contains("SeqScan"));
    }

    #[test]
    fn explain_shows_seq_scan_when_no_index() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        // Без индекса
        let r = execute(&mut db, "EXPLAIN SELECT * FROM t WHERE id = 5").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("SeqScan"));
        assert!(!msg.contains("IndexScan"));
    }

    #[test]
    fn index_scan_with_order_by_and_projection() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (5, 'five')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (10, 'ten')").unwrap();

        let r = execute(&mut db, "SELECT id FROM t WHERE id = 10").unwrap();
        assert_eq!(r.columns, vec!["id"]);
        assert_eq!(r.rows, vec![vec![Value::U64(10)]]);
    }

    #[test]
    fn index_scan_range_greater() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        for n in 1..=10u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        let r = execute(&mut db, "SELECT id FROM t WHERE id > 5 ORDER BY id").unwrap();
        let ids: Vec<u64> = r.rows.iter().map(|row| match row[0] {
            Value::U64(n) => n, _ => unreachable!(),
        }).collect();
        assert_eq!(ids, vec![6, 7, 8, 9, 10]);
    }

    #[test]
    fn index_scan_range_between_bounds() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        for n in [1u64, 5, 10, 15, 20] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        // id >= 5 AND-случай пропускаем (AND в этой итерации не индексируется),
        // поэтому берём два отдельных запроса:
        let r = execute(&mut db, "SELECT id FROM t WHERE id >= 10 ORDER BY id").unwrap();
        let ids: Vec<u64> = r.rows.iter().map(|row| match row[0] {
            Value::U64(n) => n, _ => unreachable!(),
        }).collect();
        assert_eq!(ids, vec![10, 15, 20]);
    }

    #[test]
    fn index_scan_range_less() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        for n in 1..=10u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        let r = execute(&mut db, "SELECT id FROM t WHERE id < 5 ORDER BY id").unwrap();
        let ids: Vec<u64> = r.rows.iter().map(|row| match row[0] {
            Value::U64(n) => n, _ => unreachable!(),
        }).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
    }

    #[test]
    fn index_scan_range_no_match() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        for n in 1..=10u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        let r = execute(&mut db, "SELECT * FROM t WHERE id > 100").unwrap();
        assert_eq!(r.rows.len(), 0);
        let r = execute(&mut db, "SELECT * FROM t WHERE id < 0").unwrap();
        assert_eq!(r.rows.len(), 0);
    }

    #[test]
    fn explain_shows_index_scan_for_range() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();

        let r = execute(&mut db, "EXPLAIN SELECT * FROM t WHERE id > 10").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("IndexScan"));
        assert!(msg.contains("id > 10"));
        assert!(!msg.contains("SeqScan"));

        let r = execute(&mut db, "EXPLAIN SELECT * FROM t WHERE id <= 5").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("IndexScan"));
        assert!(msg.contains("id <= 5"));
    }

    #[test]
    fn range_scan_with_large_dataset() {
        // Нагрузочный: 1000 строк, диапазон [990, 999] должен вернуть 10 строк.
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for i in 0..1000u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap();
        }
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        let r = execute(&mut db, "SELECT id FROM t WHERE id > 989").unwrap();
        assert_eq!(r.rows.len(), 10);
    }

    #[test]
    fn negative_literal_falls_back_to_scan() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        for n in 1..=5u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        // U64 > -1 → все строки; индекс не нужен (fallback на SeqScan)
        let r = execute(&mut db, "SELECT id FROM t WHERE id > -1").unwrap();
        assert_eq!(r.rows.len(), 5);
    }

    #[test]
    fn unique_index_rejects_duplicate() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER, name TEXT)").unwrap();
        execute(&mut db, "CREATE UNIQUE INDEX ux ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 'a')").unwrap();
        let r = execute(&mut db, "INSERT INTO t VALUES (1, 'b')");
        assert!(r.is_err());
        // Первая строка не должна исчезнуть
        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        assert_eq!(r.rows.len(), 1);
    }

    #[test]
    fn unique_index_allows_distinct() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE UNIQUE INDEX ux ON t (id)").unwrap();
        for n in [1u64, 2, 3] {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        assert_eq!(execute(&mut db, "SELECT * FROM t").unwrap().rows.len(), 3);
    }

    #[test]
    fn non_unique_index_allows_duplicates() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE INDEX idx ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1)").unwrap();
        assert_eq!(execute(&mut db, "SELECT * FROM t").unwrap().rows.len(), 2);
    }

    #[test]
    fn unique_update_rejects_collision() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "CREATE UNIQUE INDEX ux ON t (id)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (2)").unwrap();
        let r = execute(&mut db, "UPDATE t SET id = 1 WHERE id = 2");
        assert!(r.is_err());
    }

    #[test]
    fn explain_analyze_runs_query() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (2)").unwrap();
        let r = execute(&mut db, "EXPLAIN ANALYZE SELECT * FROM t").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("executed in"));
        assert!(msg.contains("Result: 2 row(s)"));
    }

    #[test]
    fn explain_without_analyze_does_not_run() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        let r = execute(&mut db, "EXPLAIN INSERT INTO t VALUES (1)").unwrap();
        // Сообщение без "executed in"
        assert!(!r.message.unwrap().contains("executed in"));
        // И строка не вставилась
        assert_eq!(execute(&mut db, "SELECT * FROM t").unwrap().rows.len(), 0);
    }

    #[test]
    fn vacuum_removes_dead_versions() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1)").unwrap();
        // 5 последовательных UPDATE — каждый создаёт новую версию
        for v in [2u64, 3, 4, 5, 6] {
            execute(&mut db, &format!("UPDATE t SET id = {}", v)).unwrap();
        }
        // 5 updates → 6 версий, 5 из них удалены
        let r = execute(&mut db, "VACUUM").unwrap();
        let msg = r.message.unwrap();
        assert!(msg.contains("5 dead"));

        // Данные на месте
        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0][0], Value::U64(6));
    }

    #[test]
    fn vacuum_removes_deleted_rows() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for n in 1..=5u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        execute(&mut db, "DELETE FROM t WHERE id > 2").unwrap();
        let r = execute(&mut db, "VACUUM").unwrap();
        // Три удалённые строки → 3 мёртвые версии
        let msg = r.message.unwrap();
        assert!(msg.contains("3 dead"));

        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        assert_eq!(r.rows.len(), 2);
    }

    #[test]
    fn vacuum_keeps_visible_data() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for n in 1..=3u64 {
            execute(&mut db, &format!("INSERT INTO t VALUES ({})", n)).unwrap();
        }
        // Никаких мёртвых версий — нечего удалять
        let r = execute(&mut db, "VACUUM").unwrap();
        assert!(r.message.unwrap().contains("0 dead"));

        let r = execute(&mut db, "SELECT * FROM t ORDER BY id").unwrap();
        assert_eq!(r.rows.len(), 3);
    }

        use super::super::parser::parse;

    #[test]
    fn explicit_txn_commit_persists() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let mut active: Option<TxnId> = None;

        execute_parsed(&mut db, parse("CREATE TABLE t (id INTEGER)").unwrap(), &mut active).unwrap();
        execute_parsed(&mut db, parse("BEGIN").unwrap(), &mut active).unwrap();
        assert!(active.is_some());
        execute_parsed(&mut db, parse("INSERT INTO t VALUES (1)").unwrap(), &mut active).unwrap();
        execute_parsed(&mut db, parse("COMMIT").unwrap(), &mut active).unwrap();
        assert!(active.is_none());

        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        assert_eq!(r.rows.len(), 1);
    }

    #[test]
    fn explicit_txn_rollback_discards() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let mut active: Option<TxnId> = None;

        execute_parsed(&mut db, parse("CREATE TABLE t (id INTEGER)").unwrap(), &mut active).unwrap();
        execute_parsed(&mut db, parse("BEGIN").unwrap(), &mut active).unwrap();
        execute_parsed(&mut db, parse("INSERT INTO t VALUES (1)").unwrap(), &mut active).unwrap();
        execute_parsed(&mut db, parse("ROLLBACK").unwrap(), &mut active).unwrap();

        let r = execute(&mut db, "SELECT * FROM t").unwrap();
        assert_eq!(r.rows.len(), 0);
    }

    #[test]
    fn begin_twice_errors() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let mut active: Option<TxnId> = None;
        execute_parsed(&mut db, parse("BEGIN").unwrap(), &mut active).unwrap();
        let r = execute_parsed(&mut db, parse("BEGIN").unwrap(), &mut active);
        assert!(r.is_err());
        execute_parsed(&mut db, parse("ROLLBACK").unwrap(), &mut active).unwrap();
    }

    #[test]
    fn commit_without_begin_errors() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let mut active: Option<TxnId> = None;
        assert!(execute_parsed(&mut db, parse("COMMIT").unwrap(), &mut active).is_err());
    }

    #[test]
    fn select_inside_txn_sees_own_changes() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let mut active: Option<TxnId> = None;

        execute_parsed(&mut db, parse("CREATE TABLE t (id INTEGER)").unwrap(), &mut active).unwrap();
        execute_parsed(&mut db, parse("BEGIN").unwrap(), &mut active).unwrap();
        execute_parsed(&mut db, parse("INSERT INTO t VALUES (1)").unwrap(), &mut active).unwrap();
        let r = execute_parsed(&mut db, parse("SELECT * FROM t").unwrap(), &mut active).unwrap();
        assert_eq!(r.rows.len(), 1);
        execute_parsed(&mut db, parse("ROLLBACK").unwrap(), &mut active).unwrap();
    }

    // ---------- E1.2b: GROUP BY ----------

    #[test]
    fn group_by_count() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT, price INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 10)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 5)").unwrap();
        let r = execute(&mut db, "SELECT cat, COUNT(*) FROM t GROUP BY cat").unwrap();
        assert_eq!(r.columns, vec!["cat", "COUNT(*)"]);
        assert_eq!(r.rows.len(), 2);
        // BTreeMap сортирует ключи → 'a' < 'b'
        assert_eq!(r.rows[0], vec![Value::Text("a".into()), Value::U64(2)]);
        assert_eq!(r.rows[1], vec![Value::Text("b".into()), Value::U64(1)]);
    }

    #[test]
    fn group_by_sum() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT, price INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 10)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 5)").unwrap();
        let r = execute(&mut db, "SELECT cat, SUM(price) FROM t GROUP BY cat").unwrap();
        assert_eq!(r.rows[0], vec![Value::Text("a".into()), Value::U64(30)]);
        assert_eq!(r.rows[1], vec![Value::Text("b".into()), Value::U64(5)]);
    }

    #[test]
    fn group_by_with_where() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT, price INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 10)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 5)").unwrap();
        let r = execute(&mut db,
            "SELECT cat, COUNT(*) FROM t WHERE price > 5 GROUP BY cat").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0], vec![Value::Text("a".into()), Value::U64(2)]);
    }

    #[test]
    fn group_by_order_by_alias() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT, price INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 10)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 5)").unwrap();
        let r = execute(&mut db,
            "SELECT cat, SUM(price) AS total FROM t GROUP BY cat ORDER BY total").unwrap();
        assert_eq!(r.columns, vec!["cat", "total"]);
        assert_eq!(r.rows[0], vec![Value::Text("b".into()), Value::U64(5)]);
        assert_eq!(r.rows[1], vec![Value::Text("a".into()), Value::U64(30)]);
    }

    #[test]
    fn group_by_multiple_columns() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b INTEGER, v INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 1, 10)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 1, 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 2, 30)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (2, 1, 40)").unwrap();
        let r = execute(&mut db,
            "SELECT a, b, SUM(v) FROM t GROUP BY a, b").unwrap();
        assert_eq!(r.rows.len(), 3);  // (1,1)=30, (1,2)=30, (2,1)=40
    }

    #[test]
    fn group_by_non_grouped_column_fails() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (1, 2)").unwrap();
        // b не в GROUP BY и не в агрегате → ошибка
        let r = execute(&mut db, "SELECT a, b, COUNT(*) FROM t GROUP BY a");
        assert!(r.is_err());
    }

    // ---------- E1.2c: HAVING ----------

    #[test]
    fn having_count_gt() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b')").unwrap();
        let r = execute(&mut db,
            "SELECT cat, COUNT(*) FROM t GROUP BY cat HAVING COUNT(*) > 1").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0], vec![Value::Text("a".into()), Value::U64(2)]);
    }

    #[test]
    fn having_sum_gt() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT, price INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 10)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 5)").unwrap();
        let r = execute(&mut db,
            "SELECT cat, SUM(price) FROM t GROUP BY cat HAVING SUM(price) > 10").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0], vec![Value::Text("a".into()), Value::U64(30)]);
    }

    #[test]
    fn having_and_order_by() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT, price INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 10)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 5)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 15)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('c', 100)").unwrap();
        // SUM(price): a=30, b=20, c=100
        // HAVING > 20 → отбрасывает b (20 не > 20), оставляет a=30 и c=100
        let r = execute(&mut db,
            "SELECT cat, SUM(price) AS total FROM t GROUP BY cat \
             HAVING SUM(price) > 20 ORDER BY total DESC").unwrap();
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0], vec![Value::Text("c".into()), Value::U64(100)]);
        assert_eq!(r.rows[1], vec![Value::Text("a".into()), Value::U64(30)]);
    }

    #[test]
    fn having_filters_all_out() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a')").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b')").unwrap();
        let r = execute(&mut db,
            "SELECT cat, COUNT(*) FROM t GROUP BY cat HAVING COUNT(*) > 5").unwrap();
        assert_eq!(r.rows.len(), 0);
    }

    #[test]
    fn having_without_group_by_on_all_rows() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER)").unwrap();
        for i in 1..=3 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        // Одна группа = все строки. COUNT(*) = 3 > 2 → true
        let r = execute(&mut db, "SELECT COUNT(*) FROM t HAVING COUNT(*) > 2").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0], vec![Value::U64(3)]);
    }

    #[test]
    fn having_without_group_by_filters_out() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (n INTEGER)").unwrap();
        for i in 1..=3 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        // COUNT(*) = 3 > 10 → false → пусто
        let r = execute(&mut db, "SELECT COUNT(*) FROM t HAVING COUNT(*) > 10").unwrap();
        assert_eq!(r.rows.len(), 0);
    }

    // ---------- E2a: LIMIT / OFFSET ----------

    #[test]
    fn limit_only() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for i in 1..=10u64 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT id FROM t ORDER BY id LIMIT 3").unwrap();
        assert_eq!(r.rows.len(), 3);
        assert_eq!(r.rows[0], vec![Value::U64(1)]);
        assert_eq!(r.rows[2], vec![Value::U64(3)]);
    }

    #[test]
    fn limit_with_offset() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for i in 1..=10u64 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT id FROM t ORDER BY id LIMIT 3 OFFSET 5").unwrap();
        assert_eq!(r.rows.len(), 3);
        assert_eq!(r.rows[0], vec![Value::U64(6)]);
        assert_eq!(r.rows[2], vec![Value::U64(8)]);
    }

    #[test]
    fn offset_past_end_returns_empty() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for i in 1..=5u64 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT id FROM t OFFSET 100").unwrap();
        assert_eq!(r.rows.len(), 0);
    }

    #[test]
    fn limit_larger_than_result() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER)").unwrap();
        for i in 1..=3u64 { execute(&mut db, &format!("INSERT INTO t VALUES ({})", i)).unwrap(); }
        let r = execute(&mut db, "SELECT id FROM t LIMIT 100").unwrap();
        assert_eq!(r.rows.len(), 3);
    }

    #[test]
    fn limit_with_group_by() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (cat TEXT, price INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('a', 30)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('b', 20)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('c', 10)").unwrap();
        let r = execute(&mut db,
            "SELECT cat, SUM(price) AS total FROM t GROUP BY cat \
             ORDER BY total DESC LIMIT 2").unwrap();
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0], vec![Value::Text("a".into()), Value::U64(30)]);
        assert_eq!(r.rows[1], vec![Value::Text("b".into()), Value::U64(20)]);
    }

    // ---------- E2b.2: INSERT (cols) ----------

    #[test]
    fn insert_with_column_list() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t (b) VALUES ('hello')").unwrap();
        let r = execute(&mut db, "SELECT a, b FROM t").unwrap();
        assert_eq!(r.rows.len(), 1);
        // a не указан — NULL → 0
        assert_eq!(r.rows[0], vec![Value::U64(0), Value::Text("hello".into())]);
    }

    #[test]
    fn insert_with_columns_reordered() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t (b, a) VALUES ('x', 42)").unwrap();
        let r = execute(&mut db, "SELECT a, b FROM t").unwrap();
        assert_eq!(r.rows[0], vec![Value::U64(42), Value::Text("x".into())]);
    }

    #[test]
    fn insert_with_columns_full() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t (a, b) VALUES (1, 'q')").unwrap();
        let r = execute(&mut db, "SELECT a, b FROM t").unwrap();
        assert_eq!(r.rows[0], vec![Value::U64(1), Value::Text("q".into())]);
    }

    #[test]
    fn insert_with_unknown_column_fails() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER)").unwrap();
        let r = execute(&mut db, "INSERT INTO t (zzz) VALUES (1)");
        assert!(r.is_err());
    }

    #[test]
    fn insert_with_duplicate_column_fails() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        let r = execute(&mut db, "INSERT INTO t (a, a) VALUES (1, 2)");
        assert!(r.is_err());
    }

    #[test]
    fn insert_with_columns_value_count_mismatch() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        let r = execute(&mut db, "INSERT INTO t (a, b) VALUES (1)");
        assert!(r.is_err());
    }

    #[test]
    fn insert_without_column_list_still_works() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (7, 'z')").unwrap();
        let r = execute(&mut db, "SELECT a, b FROM t").unwrap();
        assert_eq!(r.rows[0], vec![Value::U64(7), Value::Text("z".into())]);
    }

    // ---------- E2b.3.3: AUTO_INCREMENT ----------

    #[test]
    fn auto_increment_first_insert_is_one() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO users (name) VALUES ('alice')").unwrap();
        let r = execute(&mut db, "SELECT id, name FROM users").unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0], vec![Value::U64(1), Value::Text("alice".into())]);
    }

    #[test]
    fn auto_increment_sequence() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO users (name) VALUES ('a')").unwrap();
        execute(&mut db, "INSERT INTO users (name) VALUES ('b')").unwrap();
        execute(&mut db, "INSERT INTO users (name) VALUES ('c')").unwrap();
        let r = execute(&mut db, "SELECT id FROM users ORDER BY id").unwrap();
        assert_eq!(r.rows, vec![
            vec![Value::U64(1)],
            vec![Value::U64(2)],
            vec![Value::U64(3)],
        ]);
    }

    #[test]
    fn auto_increment_with_explicit_id_jumps() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE users (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO users (name, id) VALUES ('a', 100)").unwrap();
        execute(&mut db, "INSERT INTO users (name) VALUES ('b')").unwrap();
        let r = execute(&mut db, "SELECT id FROM users ORDER BY id").unwrap();
        assert_eq!(r.rows, vec![
            vec![Value::U64(100)],
            vec![Value::U64(101)],
        ]);
    }

    #[test]
    fn auto_increment_with_null() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER AUTOINCREMENT, v INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (NULL, 42)").unwrap();
        let r = execute(&mut db, "SELECT id, v FROM t").unwrap();
        assert_eq!(r.rows[0], vec![Value::U64(1), Value::U64(42)]);
    }

    #[test]
    fn auto_increment_with_explicit_zero() {
        // В форме без колонок 0 — это явное значение, а не NULL → не генерируем
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (id INTEGER AUTOINCREMENT, v INTEGER)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES (0, 7)").unwrap();
        let r = execute(&mut db, "SELECT id, v FROM t").unwrap();
        assert_eq!(r.rows[0], vec![Value::U64(0), Value::U64(7)]);
    }

    #[test]
    fn two_autoincrement_columns_is_error() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        let r = execute(&mut db,
            "CREATE TABLE t (a INTEGER AUTOINCREMENT, b INTEGER AUTOINCREMENT)");
        assert!(r.is_err());
    }

    #[test]
    fn auto_increment_in_middle_of_schema() {
        // id может быть не первой колонкой
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (name TEXT, id INTEGER AUTOINCREMENT)").unwrap();
        execute(&mut db, "INSERT INTO t (name) VALUES ('x')").unwrap();
        let r = execute(&mut db, "SELECT id, name FROM t").unwrap();
        assert_eq!(r.rows[0], vec![Value::U64(1), Value::Text("x".into())]);
    }

    #[test]
    fn auto_increment_persists_across_reopen() {
        let (_dir, data, wal) = setup();
        {
            let mut db = Database::open(&data, &wal).unwrap();
            execute(&mut db, "CREATE TABLE t (id INTEGER AUTOINCREMENT, v INTEGER)").unwrap();
            execute(&mut db, "INSERT INTO t (v) VALUES (10)").unwrap();
            execute(&mut db, "INSERT INTO t (v) VALUES (20)").unwrap();
            db.flush().unwrap();
        }
        {
            let mut db = Database::open(&data, &wal).unwrap();
            execute(&mut db, "INSERT INTO t (v) VALUES (30)").unwrap();
            let r = execute(&mut db, "SELECT id FROM t ORDER BY id").unwrap();
            assert_eq!(r.rows, vec![
                vec![Value::U64(1)],
                vec![Value::U64(2)],
                vec![Value::U64(3)],
            ]);
        }
    }

    #[test]
    fn insert_select_cyrillic() {
        let (_dir, data, wal) = setup();
        let mut db = Database::open(&data, &wal).unwrap();
        execute(&mut db, "CREATE TABLE t (name TEXT)").unwrap();
        execute(&mut db, "INSERT INTO t VALUES ('Алиса')").unwrap();
        let r = execute(&mut db, "SELECT name FROM t").unwrap();
        assert_eq!(r.rows, vec![vec![Value::Text("Алиса".into())]]);
    }
}   