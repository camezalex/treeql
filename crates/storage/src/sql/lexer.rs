//! Лексер: превращает строку SQL в список токенов.
//!
//! Пример: "SELECT * FROM users" →
//!   [Select, Star, From, Ident("users"), Eof]

use super::SqlError;

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Ключевые слова
    Create, Table, Insert, Into, Values, Select, From, Where,
    Order, By, Asc, Desc, Delete, Drop, Null, Not,
    Group, Having, Limit, Offset,
    And, Or, Update, Set, Explain, Index, On, Unique, Analyze,
    Vacuum, Begin, Commit, Rollback,
    As,
    // Типы колонок
    Integer, Text,
    AutoIncrement,
    // Знаки препинания / операторы
    LParen, RParen, Comma, Semicolon, Star,
    Plus, Minus, Slash,
    Eq, Lt, Gt, LtEq, GtEq, NotEq,
    // Литералы
    Int(i64),
    Str(String),
    // Идентификатор (имя таблицы/колонки)
    Ident(String),
    // Конец ввода
    Eof,
}

pub fn tokenize(src: &str) -> Result<Vec<Token>, SqlError> {
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];

        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Односимвольная пунктуация
        match b {
            b'(' => { tokens.push(Token::LParen); i += 1; continue; }
            b')' => { tokens.push(Token::RParen); i += 1; continue; }
            b',' => { tokens.push(Token::Comma); i += 1; continue; }
            b';' => { tokens.push(Token::Semicolon); i += 1; continue; }
            b'*' => { tokens.push(Token::Star); i += 1; continue; }
            b'+' => { tokens.push(Token::Plus); i += 1; continue; }
            b'-' => { tokens.push(Token::Minus); i += 1; continue; }
            b'/' => { tokens.push(Token::Slash); i += 1; continue; }
            b'=' => { tokens.push(Token::Eq); i += 1; continue; }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' { tokens.push(Token::LtEq); i += 2; }
                else if i + 1 < bytes.len() && bytes[i + 1] == b'>' { tokens.push(Token::NotEq); i += 2; }
                else { tokens.push(Token::Lt); i += 1; }
                continue;
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' { tokens.push(Token::GtEq); i += 2; }
                else { tokens.push(Token::Gt); i += 1; }
                continue;
            }
            b'!' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' { tokens.push(Token::NotEq); i += 2; }
                else { return Err(SqlError::Lex("unexpected '!'; use '!=' or '<>'".into())); }
                continue;
            }
            _ => {}
        }

        // Строки в одинарных кавычках: 'alice', 'it''s', 'Алиса'
        if b == b'\'' {
            let mut s = String::new();
            i += 1;
            loop {
                if i >= bytes.len() {
                    return Err(SqlError::Lex("unterminated string literal".into()));
                }
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        s.push('\''); i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    // Читаем ОДИН UTF-8 символ (1-4 байта), а не один байт.
                    // Раньше было `bytes[i] as char` — это трактовало каждый байт
                    // как Latin-1 и удваивало кодировку.
                    let first = bytes[i];
                    let char_len: usize = if first < 0x80 {
                        1
                    } else if first & 0xE0 == 0xC0 {
                        2
                    } else if first & 0xF0 == 0xE0 {
                        3
                    } else if first & 0xF8 == 0xF0 {
                        4
                    } else {
                        return Err(SqlError::Lex(format!(
                            "invalid UTF-8 byte 0x{:02X} in string literal", first
                        )));
                    };
                    if i + char_len > bytes.len() {
                        return Err(SqlError::Lex(
                            "truncated UTF-8 sequence in string literal".into()
                        ));
                    }
                    let ch = std::str::from_utf8(&bytes[i..i + char_len])
                        .map_err(|_| SqlError::Lex(
                            "invalid UTF-8 sequence in string literal".into()
                        ))?;
                    s.push_str(ch);
                    i += char_len;
                }
            }
            tokens.push(Token::Str(s));
            continue;
        }

        // Целые числа: 0, 42, 100
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() { i += 1; }
            let s = std::str::from_utf8(&bytes[start..i]).unwrap();
            let n: i64 = s.parse().map_err(|_| SqlError::Lex(format!("integer out of range: '{}'", s)))?;
            tokens.push(Token::Int(n));
            continue;
        }

        // Идентификаторы и ключевые слова
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') { i += 1; }
            let word = std::str::from_utf8(&bytes[start..i]).unwrap();
            let tok = match word.to_ascii_uppercase().as_str() {
                "CREATE"  => Token::Create,
                "TABLE"   => Token::Table,
                "INSERT"  => Token::Insert,
                "INTO"    => Token::Into,
                "VALUES"  => Token::Values,
                "SELECT"  => Token::Select,
                "FROM"    => Token::From,
                "WHERE"   => Token::Where,
                "ORDER"   => Token::Order,
                "BY"      => Token::By,
                "GROUP"   => Token::Group,
                "HAVING"  => Token::Having,
                "LIMIT"   => Token::Limit,
                "OFFSET"  => Token::Offset,
                "ASC"     => Token::Asc,
                "DESC"    => Token::Desc,
                "DELETE"  => Token::Delete,
                "DROP"    => Token::Drop,
                "NULL"    => Token::Null,
                "NOT"     => Token::Not,
                "INTEGER" => Token::Integer,
                "INT"     => Token::Integer,
                "TEXT"    => Token::Text,
                "VARCHAR" => Token::Text,
                "AUTOINCREMENT" | "AUTO_INCREMENT" => Token::AutoIncrement,
                "AND"     => Token::And,
                "OR"      => Token::Or,
                "UPDATE"  => Token::Update,
                "SET"     => Token::Set,
                "EXPLAIN" => Token::Explain,
                "INDEX"   => Token::Index,
                "ON"      => Token::On,
                "UNIQUE"  => Token::Unique,
                "ANALYZE" => Token::Analyze,
                "VACUUM"  => Token::Vacuum,
                "BEGIN"    => Token::Begin,
                "COMMIT"   => Token::Commit,
                "ROLLBACK" => Token::Rollback,
                "AS"       => Token::As,
                _ => Token::Ident(word.to_string()),
            };
            tokens.push(tok);
            continue;
        }

        return Err(SqlError::Lex(format!("unexpected character: '{}'", b as char)));
    }

    tokens.push(Token::Eof);
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Token> { tokenize(s).unwrap() }

    #[test]
    fn keywords_case_insensitive() {
        assert_eq!(toks("select SELECT Select"),
            vec![Token::Select, Token::Select, Token::Select, Token::Eof]);
    }

    #[test]
    fn simple_select() {
        assert_eq!(toks("SELECT * FROM users"), vec![
            Token::Select, Token::Star, Token::From, Token::Ident("users".into()), Token::Eof,
        ]);
    }

    #[test]
    fn insert_into_values() {
        assert_eq!(toks("INSERT INTO users VALUES (1, 'alice')"), vec![
            Token::Insert, Token::Into, Token::Ident("users".into()), Token::Values,
            Token::LParen, Token::Int(1), Token::Comma, Token::Str("alice".into()), Token::RParen,
            Token::Eof,
        ]);
    }

    #[test]
    fn integers_and_minus_token() {
        assert_eq!(toks("0 42 -7"),
            vec![Token::Int(0), Token::Int(42), Token::Minus, Token::Int(7), Token::Eof]);
    }

    #[test]
    fn arithmetic_operators() {
        assert_eq!(toks("a + b - c * d / e"), vec![
            Token::Ident("a".into()), Token::Plus,
            Token::Ident("b".into()), Token::Minus,
            Token::Ident("c".into()), Token::Star,
            Token::Ident("d".into()), Token::Slash,
            Token::Ident("e".into()), Token::Eof,
        ]);
    }

    #[test]
    fn strings_and_escapes() {
        assert_eq!(toks("'hello' 'it''s'"),
            vec![Token::Str("hello".into()), Token::Str("it's".into()), Token::Eof]);
    }

    #[test]
    fn comparison_operators() {
        assert_eq!(toks("= < > <= >= != <>"), vec![
            Token::Eq, Token::Lt, Token::Gt, Token::LtEq, Token::GtEq,
            Token::NotEq, Token::NotEq, Token::Eof,
        ]);
    }

    #[test]
    fn create_table_types() {
        assert_eq!(toks("CREATE TABLE t (id INTEGER, name TEXT)"), vec![
            Token::Create, Token::Table, Token::Ident("t".into()), Token::LParen,
            Token::Ident("id".into()), Token::Integer, Token::Comma,
            Token::Ident("name".into()), Token::Text, Token::RParen,
            Token::Eof,
        ]);
    }

    #[test]
    fn unterminated_string_is_error() {
        assert!(tokenize("'oops").is_err());
    }

    #[test]
    fn unknown_char_is_error() {
        assert!(tokenize("@").is_err());
    }

    #[test]
    fn group_by_having_tokens() {
        assert_eq!(toks("GROUP BY x HAVING y"), vec![
            Token::Group, Token::By,
            Token::Ident("x".into()),
            Token::Having,
            Token::Ident("y".into()),
            Token::Eof,
        ]);
    }

    #[test]
    fn limit_offset_tokens() {
        assert_eq!(toks("LIMIT 10 OFFSET 20"), vec![
            Token::Limit, Token::Int(10), Token::Offset, Token::Int(20), Token::Eof,
        ]);
    }

    #[test]
    fn autoincrement_token() {
        assert_eq!(toks("AUTOINCREMENT"), vec![Token::AutoIncrement, Token::Eof]);
        assert_eq!(toks("auto_increment"), vec![Token::AutoIncrement, Token::Eof]);
    }

    #[test]
    fn cyrillic_string_literal() {
        assert_eq!(toks("'Алиса'"), vec![
            Token::Str("Алиса".into()), Token::Eof,
        ]);
    }

    #[test]
    fn cyrillic_with_escaped_quote() {
        assert_eq!(toks("'О''Брайен'"), vec![
            Token::Str("О'Брайен".into()), Token::Eof,
        ]);
    }

    #[test]
    fn emoji_string_literal() {
        assert_eq!(toks("'привет 🌍'"), vec![
            Token::Str("привет 🌍".into()), Token::Eof,
        ]);
    }
}