//! Парсер: превращает токены в AST (Abstract Syntax Tree).
//!
//! Поддерживаемые операции:
//!   CREATE TABLE <name> (<col> <type>, ...)
//!   DROP TABLE <name>
//!   INSERT INTO <name> VALUES (<expr>, ...)
//!   SELECT (*|<cols>) FROM <name> [WHERE <expr>] [ORDER BY <col> [ASC|DESC]]
//!   DELETE FROM <name> [WHERE <expr>]
//!
//! Выражения в WHERE: сравнения (=, !=, <, <=, >, >=), AND, OR, скобки.

use super::lexer::{tokenize, Token};
use super::SqlError;
use crate::database::ColumnType;

// ---------- AST ----------

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable { name: String, columns: Vec<ColumnDef> },
    DropTable { name: String },
        Insert {
        table: String,
        columns: Option<Vec<String>>,                  // ← NEW
        values: Vec<Expr>,
    },
    Select {
        table: String,
        table_alias: Option<String>,                   // ← NEW
        columns: Vec<SelectItem>,
        where_clause: Option<Expr>,
        group_by: Vec<String>,                         // ← NEW
        having: Option<Expr>, 
        order_by: Option<OrderBy>,
        limit: Option<u64>,                            // ← NEW
        offset: Option<u64>, 
    },
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        where_clause: Option<Expr>,
    },
    Delete { table: String, where_clause: Option<Expr> },
    Explain { inner: Box<Statement>, analyze: bool },   
    CreateIndex { name: String, table: String, column: String, unique: bool },
    DropIndex { name: String },
    Vacuum,
    Begin,                                      // ← добавить
    Commit,                                     // ← добавить
    Rollback,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub kind: ColumnType,
    pub auto_increment: bool,                          // ← NEW
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Star,
    Column { name: String, alias: Option<String> },
    Aggregate { func: AggFunc, arg: Option<String>, alias: Option<String> },
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    Count, Sum, Avg, Min, Max,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Column(String),
    BinaryOp { left: Box<Expr>, op: BinOp, right: Box<Expr> },
    Neg(Box<Expr>),
    Aggregate { func: AggFunc, arg: Option<String> },  // ← NEW
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Int(i64),
    Str(String),
    Null,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Eq, NotEq, Lt, LtEq, Gt, GtEq,
    And, Or,
    Add, Sub, Mul, Div,                                // ← NEW
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderBy {
    pub column: String,
    pub ascending: bool,
}

// ---------- Парсер ----------

pub fn parse(sql: &str) -> Result<Statement, SqlError> {
    let tokens = tokenize(sql)?;
    let mut p = Parser { tokens, pos: 0 };
    let stmt = p.parse_statement()?;
    p.expect_eof()?;
    Ok(stmt)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn advance(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        self.pos += 1;
        t
    }

    fn expect(&mut self, expected: &Token) -> Result<(), SqlError> {
        let got = self.peek().clone();
        if &got == expected {
            self.advance();
            Ok(())
        } else {
            Err(SqlError::Parse(format!("expected {:?}, got {:?}", expected, got)))
        }
    }

    fn expect_eof(&self) -> Result<(), SqlError> {
        if matches!(self.peek(), Token::Eof) {
            Ok(())
        } else {
            Err(SqlError::Parse(format!("unexpected trailing token: {:?}", self.peek())))
        }
    }

    fn expect_ident(&mut self) -> Result<String, SqlError> {
        match self.advance() {
            Token::Ident(s) => Ok(s),
            other => Err(SqlError::Parse(format!("expected identifier, got {:?}", other))),
        }
    }

    fn expect_non_negative_int(&mut self, what: &str) -> Result<u64, SqlError> {
        match self.advance() {
            Token::Int(n) if n >= 0 => Ok(n as u64),
            other => Err(SqlError::Parse(format!(
                "expected non-negative integer after {}, got {:?}", what, other))),
        }
    }    

    fn parse_optional_alias(&mut self) -> Result<Option<String>, SqlError> {
        if matches!(self.peek(), Token::As) {
            self.advance();
            Ok(Some(self.expect_ident()?))
        } else {
            Ok(None)
        }
    }

    // ---------- Statements ----------

    fn parse_statement(&mut self) -> Result<Statement, SqlError> {
        match self.peek() {
            Token::Explain => {
                self.advance();
                let analyze = if matches!(self.peek(), Token::Analyze) {
                    self.advance();
                    true
                } else {
                    false
                };
                let inner = self.parse_statement()?;
                Ok(Statement::Explain { inner: Box::new(inner), analyze })
            }
            Token::Create => {
                self.advance();
                let unique = if matches!(self.peek(), Token::Unique) {
                    self.advance();
                    true
                } else {
                    false
                };
                match self.advance() {
                    Token::Table => {
                        if unique {
                            return Err(SqlError::Parse(
                                "UNIQUE is only valid for INDEX, not TABLE".into(),
                            ));
                        }
                        self.parse_create_table_body()
                    }
                    Token::Index => self.parse_create_index_body(unique),
                    other => Err(SqlError::Parse(format!(
                        "expected TABLE or INDEX after CREATE, got {:?}", other))),
                }
            }
            Token::Drop => {
                self.advance();
                match self.advance() {
                    Token::Table => self.parse_drop_table_body(),
                    Token::Index => self.parse_drop_index_body(),
                    other => Err(SqlError::Parse(format!(
                        "expected TABLE or INDEX after DROP, got {:?}", other))),
                }
            }
            Token::Insert => self.parse_insert(),
            Token::Select => self.parse_select(),
            Token::Update => self.parse_update(),
            Token::Delete => self.parse_delete(),
            Token::Vacuum => {
                self.advance();
                self.eat_semicolon();
                Ok(Statement::Vacuum)
            }
            Token::Begin => {
                self.advance();
                self.eat_semicolon();
                Ok(Statement::Begin)
            }
            Token::Commit => {
                self.advance();
                self.eat_semicolon();
                Ok(Statement::Commit)
            }
            Token::Rollback => {
                self.advance();
                self.eat_semicolon();
                Ok(Statement::Rollback)
            }
            other => Err(SqlError::Parse(format!("expected a statement, got {:?}", other))),
        }
    }

    fn parse_create_table_body(&mut self) -> Result<Statement, SqlError> {
        let name = self.expect_ident()?;
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        loop {
            let col_name = self.expect_ident()?;
            let kind = match self.advance() {
                Token::Integer => ColumnType::U64,
                Token::Text => ColumnType::Text,
                other => return Err(SqlError::Parse(format!(
                    "expected column type (INTEGER or TEXT), got {:?}", other))),
            };
            // NEW: опциональный AUTOINCREMENT
            let auto_increment = if matches!(self.peek(), Token::AutoIncrement) {
                self.advance();
                if kind != ColumnType::U64 {
                    return Err(SqlError::Parse(
                        "AUTOINCREMENT is only allowed on INTEGER columns".into()));
                }
                true
            } else {
                false
            };
            columns.push(ColumnDef { name: col_name, kind, auto_increment });
            match self.peek() {
                Token::Comma => { self.advance(); }
                Token::RParen => { self.advance(); break; }
                other => return Err(SqlError::Parse(format!(
                    "expected ',' or ')', got {:?}", other))),
            }
        }
        self.eat_semicolon();
        Ok(Statement::CreateTable { name, columns })
    }

    fn parse_drop_table_body(&mut self) -> Result<Statement, SqlError> {
        let name = self.expect_ident()?;
        self.eat_semicolon();
        Ok(Statement::DropTable { name })
    }

    fn parse_create_index_body(&mut self, unique: bool) -> Result<Statement, SqlError> {
        let name = self.expect_ident()?;
        self.expect(&Token::On)?;
        let table = self.expect_ident()?;
        self.expect(&Token::LParen)?;
        let column = self.expect_ident()?;
        self.expect(&Token::RParen)?;
        self.eat_semicolon();
        Ok(Statement::CreateIndex { name, table, column, unique })
    }

    fn parse_drop_index_body(&mut self) -> Result<Statement, SqlError> {
        let name = self.expect_ident()?;
        self.eat_semicolon();
        Ok(Statement::DropIndex { name })
    }

    fn parse_insert(&mut self) -> Result<Statement, SqlError> {
        self.expect(&Token::Insert)?;
        self.expect(&Token::Into)?;
        let table = self.expect_ident()?;

        // NEW: опциональный список колонок (col1, col2, ...)
        let columns: Option<Vec<String>> = if matches!(self.peek(), Token::LParen) {
            self.advance();
            let mut cols = Vec::new();
            loop {
                cols.push(self.expect_ident()?);
                match self.peek() {
                    Token::Comma => { self.advance(); }
                    Token::RParen => { self.advance(); break; }
                    other => return Err(SqlError::Parse(format!(
                        "expected ',' or ')' in column list, got {:?}", other))),
                }
            }
            Some(cols)
        } else {
            None
        };

        self.expect(&Token::Values)?;
        self.expect(&Token::LParen)?;
        let mut values = Vec::new();
        loop {
            values.push(self.parse_expr()?);
            match self.peek() {
                Token::Comma => { self.advance(); }
                Token::RParen => { self.advance(); break; }
                other => return Err(SqlError::Parse(format!(
                    "expected ',' or ')', got {:?}", other))),
            }
        }
        self.eat_semicolon();
        Ok(Statement::Insert { table, columns, values })
    }

    fn parse_select(&mut self) -> Result<Statement, SqlError> {
        self.expect(&Token::Select)?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_select_item()?);
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&Token::From)?;
        let table = self.expect_ident()?;
        let table_alias = self.parse_optional_alias()?;

        let where_clause = if matches!(self.peek(), Token::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        // ---------- NEW: GROUP BY col1, col2 ----------
        let group_by = if matches!(self.peek(), Token::Group) {
            self.advance();
            self.expect(&Token::By)?;
            let mut cols = Vec::new();
            loop {
                cols.push(self.expect_ident()?);
                if matches!(self.peek(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            cols
        } else {
            Vec::new()
        };

        // ---------- NEW: HAVING expr ----------
        let having = if matches!(self.peek(), Token::Having) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let order_by = if matches!(self.peek(), Token::Order) {
            self.advance();
            self.expect(&Token::By)?;
            let col = self.expect_ident()?;
            let ascending = match self.peek() {
                Token::Asc  => { self.advance(); true }
                Token::Desc => { self.advance(); false }
                _ => true,
            };
            Some(OrderBy { column: col, ascending })
        } else {
            None
        };

        // ---------- LIMIT / OFFSET (в любом порядке, каждый — один раз) ----------
        let mut limit: Option<u64> = None;
        let mut offset: Option<u64> = None;
        loop {
            if matches!(self.peek(), Token::Limit) && limit.is_none() {
                self.advance();
                limit = Some(self.expect_non_negative_int("LIMIT")?);
            } else if matches!(self.peek(), Token::Offset) && offset.is_none() {
                self.advance();
                offset = Some(self.expect_non_negative_int("OFFSET")?);
            } else {
                break;
            }
        }

        self.eat_semicolon();
        Ok(Statement::Select {
            table,
            table_alias,
            columns,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, SqlError> {
        // 1) Звёздочка
        if matches!(self.peek(), Token::Star) {
            self.advance();
            return Ok(SelectItem::Star);
        }

        // 2) Агрегат: IDENT '(' ... ')'
        if let Token::Ident(name) = self.peek().clone() {
            if self.tokens.get(self.pos + 1) == Some(&Token::LParen) {
                let func = match name.to_ascii_uppercase().as_str() {
                    "COUNT" => AggFunc::Count,
                    "SUM"   => AggFunc::Sum,
                    "AVG"   => AggFunc::Avg,
                    "MIN"   => AggFunc::Min,
                    "MAX"   => AggFunc::Max,
                    other => return Err(SqlError::Parse(format!("unknown function '{}'", other))),
                };
                self.advance(); // имя функции
                self.advance(); // '('

                let arg: Option<String> = if matches!(self.peek(), Token::Star) {
                    if !matches!(func, AggFunc::Count) {
                        return Err(SqlError::Parse("'*' allowed only inside COUNT(*)".into()));
                    }
                    self.advance();
                    None
                } else {
                    Some(self.expect_ident()?)
                };
                self.expect(&Token::RParen)?;
                let alias = self.parse_optional_alias()?;
                return Ok(SelectItem::Aggregate { func, arg, alias });
            }
        }

        // 3) Выражение (колонка, литерал, арифметика) с опциональным alias
        let expr = self.parse_additive()?;
        let alias = self.parse_optional_alias()?;

        // Голая колонка без алиаса — оставляем совместимый вариант Column
        match expr {
            Expr::Column(name) => Ok(SelectItem::Column { name, alias }),
            other => Ok(SelectItem::Expr { expr: other, alias }),
        }
    }

    fn parse_update(&mut self) -> Result<Statement, SqlError> {
        self.expect(&Token::Update)?;
        let table = self.expect_ident()?;
        self.expect(&Token::Set)?;
        let mut assignments = Vec::new();
        loop {
            let col = self.expect_ident()?;
            self.expect(&Token::Eq)?;
            let val = self.parse_expr()?;
            assignments.push((col, val));
            if matches!(self.peek(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        let where_clause = if matches!(self.peek(), Token::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.eat_semicolon();
        Ok(Statement::Update { table, assignments, where_clause })
    }

    fn parse_delete(&mut self) -> Result<Statement, SqlError> {
        self.expect(&Token::Delete)?;
        self.expect(&Token::From)?;
        let table = self.expect_ident()?;
        let where_clause = if matches!(self.peek(), Token::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.eat_semicolon();
        Ok(Statement::Delete { table, where_clause })
    }

    // ---------- Выражения (WHERE) ----------

    fn parse_expr(&mut self) -> Result<Expr, SqlError> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Token::Or) {
            self.advance();
            let right = self.parse_and()?;
            left = Expr::BinaryOp { left: Box::new(left), op: BinOp::Or, right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_comparison()?;
        while matches!(self.peek(), Token::And) {
            self.advance();
            let right = self.parse_comparison()?;
            left = Expr::BinaryOp { left: Box::new(left), op: BinOp::And, right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_comparison(&mut self) -> Result<Expr, SqlError> {
        let left = self.parse_additive()?;
        let op = match self.peek() {
            Token::Eq    => BinOp::Eq,
            Token::NotEq => BinOp::NotEq,
            Token::Lt    => BinOp::Lt,
            Token::LtEq  => BinOp::LtEq,
            Token::Gt    => BinOp::Gt,
            Token::GtEq  => BinOp::GtEq,
            _ => return Ok(left),
        };
        self.advance();
        let right = self.parse_additive()?;
        Ok(Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) })
    }

    // 5 + 3 - 2  →  ((5 + 3) - 2)
    fn parse_additive(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek() {
                Token::Plus  => BinOp::Add,
                Token::Minus => BinOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) };
        }
        Ok(left)
    }

    // 2 * 3 / 4  →  ((2 * 3) / 4)
    fn parse_multiplicative(&mut self) -> Result<Expr, SqlError> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Token::Star  => BinOp::Mul,
                Token::Slash => BinOp::Div,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) };
        }
        Ok(left)
    }

    // -5, -(-5)
    fn parse_unary(&mut self) -> Result<Expr, SqlError> {
        if matches!(self.peek(), Token::Minus) {
            self.advance();
            let inner = self.parse_unary()?;
            return Ok(Expr::Neg(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, SqlError> {
        match self.peek().clone() {
            Token::Int(n)  => { self.advance(); Ok(Expr::Literal(Literal::Int(n))) }
            Token::Str(s)  => { self.advance(); Ok(Expr::Literal(Literal::Str(s))) }
            Token::Null    => { self.advance(); Ok(Expr::Literal(Literal::Null)) }
            Token::Ident(name) => {
                // IDENT '(' ... ')' → агрегат в выражении (только для HAVING)
                if self.tokens.get(self.pos + 1) == Some(&Token::LParen) {
                    let func = match name.to_ascii_uppercase().as_str() {
                        "COUNT" => AggFunc::Count,
                        "SUM"   => AggFunc::Sum,
                        "AVG"   => AggFunc::Avg,
                        "MIN"   => AggFunc::Min,
                        "MAX"   => AggFunc::Max,
                        other => return Err(SqlError::Parse(format!(
                            "unknown function '{}'", other))),
                    };
                    self.advance(); // имя функции
                    self.advance(); // '('
                    let arg: Option<String> = if matches!(self.peek(), Token::Star) {
                        if !matches!(func, AggFunc::Count) {
                            return Err(SqlError::Parse(
                                "'*' allowed only inside COUNT(*)".into()));
                        }
                        self.advance();
                        None
                    } else {
                        Some(self.expect_ident()?)
                    };
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Aggregate { func, arg });
                }
                self.advance();
                Ok(Expr::Column(name))
            }
            Token::LParen  => {
                self.advance();
                let e = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            other => Err(SqlError::Parse(format!(
                "expected literal, column, or '(', got {:?}", other))),
        }
    }

    fn eat_semicolon(&mut self) {
        if matches!(self.peek(), Token::Semicolon) {
            self.advance();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_create_table() {
        let s = parse("CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
        assert_eq!(s, Statement::CreateTable {
            name: "users".into(),
            columns: vec![
                ColumnDef { name: "id".into(), kind: ColumnType::U64, auto_increment: false },
                ColumnDef { name: "name".into(), kind: ColumnType::Text, auto_increment: false },
            ],
        });
    }

    #[test]
    fn parse_simple_select() {
        let s = parse("SELECT * FROM users").unwrap();
        assert_eq!(s, Statement::Select {
            table: "users".into(),
            columns: vec![SelectItem::Star],
            where_clause: None,
            order_by: None,
            table_alias: None,
            group_by: vec![],
            having: None,
            limit: None,
            offset: None,
        });
    }

    #[test]
    fn parse_select_with_columns() {
        let s = parse("SELECT id, name FROM users").unwrap();
        assert_eq!(s, Statement::Select {
            table: "users".into(),
            columns: vec![
                SelectItem::Column { name: "id".into(), alias: None },
                SelectItem::Column { name: "name".into(), alias: None },
            ],
            where_clause: None,
            order_by: None,
            table_alias: None,
            group_by: vec![],
            having: None,
            limit: None,
            offset: None,
        });
    }

    #[test]
    fn parse_select_with_where() {
        let s = parse("SELECT * FROM users WHERE id = 42").unwrap();
        let Statement::Select { where_clause, .. } = s else { panic!() };
        assert_eq!(where_clause, Some(Expr::BinaryOp {
            left: Box::new(Expr::Column("id".into())),
            op: BinOp::Eq,
            right: Box::new(Expr::Literal(Literal::Int(42))),
        }));
    }

    #[test]
    fn parse_where_and_or() {
        let s = parse("SELECT * FROM t WHERE a = 1 AND b < 2 OR c >= 3").unwrap();
        let Statement::Select { where_clause, .. } = s else { panic!() };
        // (a = 1 AND b < 2) OR c >= 3
        let w = where_clause.unwrap();
        match w {
            Expr::BinaryOp { op: BinOp::Or, .. } => {}
            other => panic!("expected OR at top, got {:?}", other),
        }
    }

    #[test]
    fn parse_order_by() {
        let s = parse("SELECT * FROM t ORDER BY name DESC").unwrap();
        let Statement::Select { order_by, .. } = s else { panic!() };
        assert_eq!(order_by, Some(OrderBy { column: "name".into(), ascending: false }));
    }

    #[test]
    fn parse_insert() {
        let s = parse("INSERT INTO users VALUES (1, 'alice', NULL)").unwrap();
        assert_eq!(s, Statement::Insert {
            table: "users".into(),
            columns: None,
            values: vec![
                Expr::Literal(Literal::Int(1)),
                Expr::Literal(Literal::Str("alice".into())),
                Expr::Literal(Literal::Null),
            ],
        });
    }

    #[test]
    fn parse_delete() {
        let s = parse("DELETE FROM users WHERE id > 10").unwrap();
        assert!(matches!(s, Statement::Delete { .. }));
    }

    #[test]
    fn parse_drop() {
        let s = parse("DROP TABLE users").unwrap();
        assert_eq!(s, Statement::DropTable { name: "users".into() });
    }

    #[test]
    fn parse_error_on_garbage() {
        assert!(parse("GARBAGE HERE").is_err());
        assert!(parse("SELECT FROM users").is_err());
        assert!(parse("CREATE TABLE t (id)").is_err()); // нет типа колонки
    }

    #[test]
    fn parse_with_semicolon() {
        assert!(parse("SELECT * FROM users;").is_ok());
    }

    #[test]
    fn parse_update_with_where() {
        let s = parse("UPDATE users SET name = 'bob' WHERE id = 42").unwrap();
        assert_eq!(s, Statement::Update {
            table: "users".into(),
            assignments: vec![("name".into(), Expr::Literal(Literal::Str("bob".into())))],
            where_clause: Some(Expr::BinaryOp {
                left: Box::new(Expr::Column("id".into())),
                op: BinOp::Eq,
                right: Box::new(Expr::Literal(Literal::Int(42))),
            }),
        });
    }

    #[test]
    fn parse_update_multiple_assignments() {
        let s = parse("UPDATE t SET a = 1, b = 'x'").unwrap();
        let Statement::Update { assignments, where_clause, .. } = s else { panic!() };
        assert_eq!(assignments.len(), 2);
        assert!(where_clause.is_none());
    }

    #[test]
    fn parse_count_star() {
        let s = parse("SELECT COUNT(*) FROM users").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        assert_eq!(columns, vec![SelectItem::Aggregate { func: AggFunc::Count, arg: None, alias: None }]);
    }

    #[test]
    fn parse_count_column() {
        let s = parse("SELECT COUNT(id) FROM users").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        assert_eq!(columns, vec![SelectItem::Aggregate { func: AggFunc::Count, arg: Some("id".into()), alias: None }]);
    }

    #[test]
    fn parse_sum_avg_min_max() {
        let s = parse("SELECT SUM(a), AVG(b), MIN(c), MAX(d) FROM t").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        assert_eq!(columns.len(), 4);
        assert!(matches!(columns[0], SelectItem::Aggregate { func: AggFunc::Sum, arg: Some(_), .. }));
        assert!(matches!(columns[1], SelectItem::Aggregate { func: AggFunc::Avg, arg: Some(_), .. }));
        assert!(matches!(columns[2], SelectItem::Aggregate { func: AggFunc::Min, arg: Some(_), .. }));
        assert!(matches!(columns[3], SelectItem::Aggregate { func: AggFunc::Max, arg: Some(_), .. }));
    }

    #[test]
    fn parse_unknown_function_is_error() {
        assert!(parse("SELECT FOO(x) FROM t").is_err());
        assert!(parse("SELECT SUM(*) FROM t").is_err());
    }

    #[test]
    fn parse_explain() {
        let s = parse("EXPLAIN SELECT * FROM users").unwrap();
        assert!(matches!(s, Statement::Explain { .. }));
        let s = parse("EXPLAIN INSERT INTO t VALUES (1)").unwrap();
        assert!(matches!(s, Statement::Explain { .. }));
    }

    #[test]
    fn parse_create_index() {
        let s = parse("CREATE INDEX idx_users_id ON users (id)").unwrap();
        assert_eq!(s, Statement::CreateIndex {
            name: "idx_users_id".into(),
            table: "users".into(),
            column: "id".into(),
            unique: false,
        });
    }

    #[test]
    fn parse_drop_index() {
        let s = parse("DROP INDEX idx_users_id").unwrap();
        assert_eq!(s, Statement::DropIndex { name: "idx_users_id".into() });
    }

    #[test]
    fn parse_create_unique_index() {
        let s = parse("CREATE UNIQUE INDEX idx ON t (id)").unwrap();
        match s {
            Statement::CreateIndex { unique, .. } => assert!(unique),
            _ => panic!(),
        }
        let s = parse("CREATE INDEX idx ON t (id)").unwrap();
        match s {
            Statement::CreateIndex { unique, .. } => assert!(!unique),
            _ => panic!(),
        }
    }

    #[test]
    fn parse_explain_analyze() {
        let s = parse("EXPLAIN ANALYZE SELECT * FROM t").unwrap();
        match s {
            Statement::Explain { analyze, .. } => assert!(analyze),
            _ => panic!(),
        }
        let s = parse("EXPLAIN SELECT * FROM t").unwrap();
        match s {
            Statement::Explain { analyze, .. } => assert!(!analyze),
            _ => panic!(),
        }
    }

    #[test]
    fn parse_vacuum() {
        let s = parse("VACUUM").unwrap();
        assert_eq!(s, Statement::Vacuum);
        let s = parse("VACUUM;").unwrap();
        assert_eq!(s, Statement::Vacuum);
    }

    #[test]
    fn parse_begin_commit_rollback() {
        assert_eq!(parse("BEGIN").unwrap(), Statement::Begin);
        assert_eq!(parse("BEGIN;").unwrap(), Statement::Begin);
        assert_eq!(parse("COMMIT").unwrap(), Statement::Commit);
        assert_eq!(parse("ROLLBACK").unwrap(), Statement::Rollback);
    }

    #[test]
    fn parse_arith_precedence() {
        let s = parse("SELECT 1 + 2 * 3 FROM t").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        let SelectItem::Expr { expr, .. } = &columns[0] else { panic!() };
        match expr {
            Expr::BinaryOp { op: BinOp::Add, right, .. } => {
                assert!(matches!(**right, Expr::BinaryOp { op: BinOp::Mul, .. }));
            }
            other => panic!("expected Add at root, got {:?}", other),
        }
    }

    #[test]
    fn parse_unary_minus() {
        let s = parse("SELECT -5 FROM t").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        match &columns[0] {
            SelectItem::Expr { expr: Expr::Neg(_), alias: None } => {}
            other => panic!("expected Neg, got {:?}", other),
        }
    }

    #[test]
    fn parse_column_alias() {
        let s = parse("SELECT id AS user_id FROM users").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        assert_eq!(columns, vec![SelectItem::Column {
            name: "id".into(), alias: Some("user_id".into()),
        }]);
    }

    #[test]
    fn parse_expr_alias() {
        let s = parse("SELECT price * qty AS total FROM orders").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        match &columns[0] {
            SelectItem::Expr { expr: Expr::BinaryOp { op: BinOp::Mul, .. },
                               alias: Some(a) } => assert_eq!(a, "total"),
            other => panic!("expected Expr(Mul) AS total, got {:?}", other),
        }
    }

    #[test]
    fn parse_table_alias() {
        // В E1.1 `u.id` (квалифицированные имена) ещё не поддерживаются —
        // проверим только сам факт `FROM users AS u`.
        let s = parse("SELECT id FROM users AS u").unwrap();
        let Statement::Select { table, table_alias, .. } = s else { panic!() };
        assert_eq!(table, "users");
        assert_eq!(table_alias, Some("u".into()));
    }

    #[test]
    fn parse_update_arithmetic() {
        let s = parse("UPDATE counters SET value = value + 1 WHERE id = 5").unwrap();
        let Statement::Update { assignments, .. } = s else { panic!() };
        let (col, expr) = &assignments[0];
        assert_eq!(col, "value");
        assert!(matches!(expr, Expr::BinaryOp { op: BinOp::Add, .. }));
    }

    #[test]
    fn parse_count_star_alias() {
        let s = parse("SELECT COUNT(*) AS n FROM users").unwrap();
        let Statement::Select { columns, .. } = s else { panic!() };
        assert_eq!(columns, vec![SelectItem::Aggregate {
            func: AggFunc::Count, arg: None, alias: Some("n".into()),
        }]);
    }

    #[test]
    fn parse_group_by_single() {
        let s = parse("SELECT category, COUNT(*) FROM products GROUP BY category").unwrap();
        let Statement::Select { group_by, having, .. } = s else { panic!() };
        assert_eq!(group_by, vec!["category"]);
        assert!(having.is_none());
    }

    #[test]
    fn parse_group_by_multiple() {
        let s = parse("SELECT a, b, COUNT(*) FROM t GROUP BY a, b").unwrap();
        let Statement::Select { group_by, .. } = s else { panic!() };
        assert_eq!(group_by, vec!["a", "b"]);
    }

    #[test]
    fn parse_group_by_with_where_and_order() {
        let s = parse(
            "SELECT cat, SUM(price) AS total FROM t WHERE price > 0 \
             GROUP BY cat ORDER BY total DESC"
        ).unwrap();
        let Statement::Select { where_clause, group_by, having, order_by, columns, .. } = s
            else { panic!() };
        assert!(where_clause.is_some());
        assert_eq!(group_by, vec!["cat"]);
        assert!(having.is_none());
        let OrderBy { column, ascending } = order_by.unwrap();
        assert_eq!(column, "total");
        assert!(!ascending);
        // и проверим, что alias агрегата сохранился
        match &columns[1] {
            SelectItem::Aggregate { func: AggFunc::Sum, alias: Some(a), .. } => {
                assert_eq!(a, "total");
            }
            other => panic!("expected Aggregate Sum AS total, got {:?}", other),
        }
    }

    #[test]
    fn parse_having() {
        let s = parse(
            "SELECT cat, COUNT(*) FROM t GROUP BY cat HAVING COUNT(*) > 1"
        ).unwrap();
        let Statement::Select { group_by, having, .. } = s else { panic!() };
        assert_eq!(group_by, vec!["cat"]);
        let h = having.expect("HAVING должен быть Some");
        match h {
            Expr::BinaryOp { op: BinOp::Gt, .. } => {}
            other => panic!("expected Gt in HAVING, got {:?}", other),
        }
    }

    #[test]
    fn parse_where_group_having_order_all_together() {
        let s = parse(
            "SELECT cat, SUM(price) AS total FROM t WHERE price > 0 \
             GROUP BY cat HAVING SUM(price) > 100 ORDER BY total"
        ).unwrap();
        let Statement::Select { where_clause, group_by, having, order_by, .. } = s
            else { panic!() };
        assert!(where_clause.is_some());
        assert_eq!(group_by, vec!["cat"]);
        assert!(having.is_some());
        assert!(order_by.is_some());
    }

    #[test]
    fn parse_no_group_by_is_empty_vec() {
        let s = parse("SELECT * FROM t").unwrap();
        let Statement::Select { group_by, having, .. } = s else { panic!() };
        assert!(group_by.is_empty());
        assert!(having.is_none());
    }

    #[test]
    fn parse_having_with_aggregate_in_expr() {
        let s = parse("SELECT cat, COUNT(*) FROM t GROUP BY cat HAVING SUM(price) > 100").unwrap();
        let Statement::Select { having, .. } = s else { panic!() };
        let h = having.expect("HAVING должен быть Some");
        match h {
            Expr::BinaryOp { left, op: BinOp::Gt, .. } => {
                assert!(matches!(*left, Expr::Aggregate { func: AggFunc::Sum, arg: Some(_) }));
            }
            other => panic!("expected Gt with Aggregate left, got {:?}", other),
        }
    }

    #[test]
    fn parse_limit_only() {
        let s = parse("SELECT * FROM t LIMIT 10").unwrap();
        let Statement::Select { limit, offset, .. } = s else { panic!() };
        assert_eq!(limit, Some(10));
        assert_eq!(offset, None);
    }

    #[test]
    fn parse_limit_offset() {
        let s = parse("SELECT * FROM t LIMIT 10 OFFSET 20").unwrap();
        let Statement::Select { limit, offset, .. } = s else { panic!() };
        assert_eq!(limit, Some(10));
        assert_eq!(offset, Some(20));
    }

    #[test]
    fn parse_offset_before_limit() {
        let s = parse("SELECT * FROM t OFFSET 20 LIMIT 10").unwrap();
        let Statement::Select { limit, offset, .. } = s else { panic!() };
        assert_eq!(limit, Some(10));
        assert_eq!(offset, Some(20));
    }

    #[test]
    fn parse_offset_only() {
        let s = parse("SELECT * FROM t OFFSET 5").unwrap();
        let Statement::Select { limit, offset, .. } = s else { panic!() };
        assert_eq!(limit, None);
        assert_eq!(offset, Some(5));
    }

    #[test]
    fn parse_limit_with_order_by() {
        let s = parse("SELECT * FROM t ORDER BY id DESC LIMIT 3 OFFSET 1").unwrap();
        let Statement::Select { limit, offset, order_by, .. } = s else { panic!() };
        assert_eq!(limit, Some(3));
        assert_eq!(offset, Some(1));
        assert!(order_by.is_some());
    }

    #[test]
    fn parse_negative_limit_is_error() {
        assert!(parse("SELECT * FROM t LIMIT -5").is_err());
    }

    #[test]
    fn parse_limit_with_group_by() {
        let s = parse(
            "SELECT cat, COUNT(*) AS n FROM t GROUP BY cat HAVING COUNT(*) > 1 ORDER BY n DESC LIMIT 3"
        ).unwrap();
        let Statement::Select { group_by, having, order_by, limit, .. } = s else { panic!() };
        assert_eq!(group_by, vec!["cat"]);
        assert!(having.is_some());
        let OrderBy { column, ascending } = order_by.unwrap();
        assert_eq!(column, "n");
        assert!(!ascending);
        assert_eq!(limit, Some(3));
    }

    #[test]
    fn parse_auto_increment_column() {
        let s = parse("CREATE TABLE t (id INTEGER AUTOINCREMENT, name TEXT)").unwrap();
        let Statement::CreateTable { columns, .. } = s else { panic!() };
        assert_eq!(columns.len(), 2);
        assert!(columns[0].auto_increment);
        assert!(!columns[1].auto_increment);
    }

    #[test]
    fn parse_auto_increment_underscore_form() {
        let s = parse("CREATE TABLE t (id INTEGER AUTO_INCREMENT)").unwrap();
        let Statement::CreateTable { columns, .. } = s else { panic!() };
        assert!(columns[0].auto_increment);
    }

    #[test]
    fn parse_auto_increment_on_text_is_error() {
        assert!(parse("CREATE TABLE t (id TEXT AUTOINCREMENT)").is_err());
    }

    #[test]
    fn parse_insert_with_column_list() {
        let s = parse("INSERT INTO users (name) VALUES ('alice')").unwrap();
        let Statement::Insert { table, columns, values } = s else { panic!() };
        assert_eq!(table, "users");
        assert_eq!(columns, Some(vec!["name".into()]));
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn parse_insert_with_multiple_columns() {
        let s = parse("INSERT INTO users (name, email) VALUES ('a', 'b')").unwrap();
        let Statement::Insert { columns, .. } = s else { panic!() };
        assert_eq!(columns, Some(vec!["name".into(), "email".into()]));
    }

    #[test]
    fn parse_insert_without_column_list() {
        let s = parse("INSERT INTO users VALUES (1, 'alice')").unwrap();
        let Statement::Insert { columns, .. } = s else { panic!() };
        assert!(columns.is_none());
    }
}