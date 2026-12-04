// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::BTreeMap;
use std::fmt;

use goose_ir::DataType;
use goose_ir::Field;
use goose_ir::Schema;
use sqlparser::dialect::GenericDialect;
use sqlparser::tokenizer::Token;
use sqlparser::tokenizer::Tokenizer;

use crate::SqlError;

pub type ContextOptions = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptimizeKind {
    Auto,
    Table,
    Database,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextTarget {
    Name(Vec<String>),
    Location(String),
}

#[derive(Clone)]
pub enum ContextStatement {
    ShowDatabases,
    ShowSchemas {
        database: Option<String>,
    },
    ShowTablesFrom {
        database: String,
        namespace: Option<String>,
    },
    Optimize {
        kind: OptimizeKind,
        target: Option<ContextTarget>,
        options: ContextOptions,
    },
}

impl fmt::Debug for ContextStatement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContextStatement([redacted])")
    }
}

impl ContextStatement {
    pub fn allowed_read_only(&self) -> bool {
        !matches!(self, Self::Optimize { .. })
    }

    pub fn result_schema(&self) -> Schema {
        let text = |name| Field::new(name, DataType::Utf8, false);
        let flag = |name| Field::new(name, DataType::Boolean, false);
        let size = |name| Field::new(name, DataType::Int64, false);
        Schema::new(match self {
            Self::ShowDatabases => vec![
                text("name"),
                text("kind"),
                text("source"),
                flag("read_only"),
                flag("is_default"),
            ],
            Self::ShowSchemas { .. } => vec![text("schema_name"), text("catalog_name")],
            Self::ShowTablesFrom { .. } => vec![text("table_name"), text("namespace")],
            Self::Optimize { .. } => vec![
                text("target"),
                text("kind"),
                size("files_before"),
                size("files_after"),
                size("bytes_before"),
                size("bytes_after"),
                flag("dry_run"),
            ],
        })
    }
}

pub fn parse_context_sql(sql: &str) -> exn::Result<Option<ContextStatement>, SqlError> {
    if ![
        "CREATE", "DROP", "SHOW", "ATTACH", "DETACH", "USE", "OPTIMIZE", "SET",
    ]
    .iter()
    .any(|word| super::first_word(sql).eq_ignore_ascii_case(word))
    {
        return Ok(None);
    }
    let sig: Vec<Token> = Tokenizer::new(&GenericDialect {}, sql)
        .tokenize()
        .map_err(|_| SqlError::invalid_sql("Invalid SQL token"))?
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    let mut cursor = Cursor {
        tokens: &sig,
        pos: 0,
    };
    if cursor.eat_word("CREATE") || cursor.eat_word("DROP") {
        if cursor.eat_word("OR") {
            cursor.eat_word("REPLACE");
        }
        cursor.eat_temp();
        if cursor.eat_word("SECRET") {
            exn::bail!(SqlError::invalid_sql("Declare secrets in a workspace"));
        }
        return Ok(None);
    }
    if cursor.eat_word("ATTACH")
        || cursor.eat_word("DETACH")
        || cursor.eat_word("SET")
        || cursor.eat_word("USE")
    {
        exn::bail!(SqlError::invalid_sql(
            "Configure mounts, settings and the current catalog in a workspace"
        ));
    }
    let result = if cursor.eat_word("OPTIMIZE") {
        let kind = if cursor.eat_word("TABLE") {
            OptimizeKind::Table
        } else if cursor.eat_word("DATABASE") {
            OptimizeKind::Database
        } else {
            OptimizeKind::Auto
        };
        let target = match cursor.peek() {
            Some(Token::SingleQuotedString(path)) => {
                cursor.pos += 1;
                Some(ContextTarget::Location(path.clone()))
            }
            Some(Token::Word(_)) => Some(ContextTarget::Name(cursor.qualified(3)?)),
            _ => None,
        };
        ContextStatement::Optimize {
            kind,
            target,
            options: cursor.options()?,
        }
    } else if cursor.eat_word("SHOW") {
        if cursor.eat_word("SECRETS") {
            exn::bail!(SqlError::invalid_sql(
                "Inspect redacted secrets in the workspace"
            ))
        } else if cursor.eat_word("DATABASES") || cursor.eat_word("CATALOGS") {
            ContextStatement::ShowDatabases
        } else if cursor.eat_word("SCHEMAS") || cursor.eat_word("NAMESPACES") {
            let database = if cursor.eat_word("FROM") || cursor.eat_word("IN") {
                Some(cursor.identifier()?)
            } else {
                None
            };
            ContextStatement::ShowSchemas { database }
        } else if cursor.eat_word("TABLES") && (cursor.eat_word("FROM") || cursor.eat_word("IN")) {
            let (database, namespace) = cursor.database()?;
            ContextStatement::ShowTablesFrom {
                database,
                namespace,
            }
        } else {
            return Ok(None);
        }
    } else {
        return Ok(None);
    };
    while cursor.eat(&Token::SemiColon) {}
    if cursor.peek().is_some() {
        exn::bail!(SqlError::invalid_sql(
            "Unexpected tokens after the session statement"
        ));
    }
    Ok(Some(result))
}

struct Cursor<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let token = self.peek()?;
        self.pos += 1;
        Some(token)
    }

    fn eat(&mut self, token: &Token) -> bool {
        if self.peek() == Some(token) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if matches!(self.peek(), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
        {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_temp(&mut self) {
        if !self.eat_word("TEMP") {
            self.eat_word("TEMPORARY");
        }
    }

    fn identifier(&mut self) -> exn::Result<String, SqlError> {
        let Some(Token::Word(word)) = self.next() else {
            exn::bail!(SqlError::invalid_sql("Expected a session identifier"));
        };
        if word.value.is_empty() {
            exn::bail!(SqlError::invalid_sql("Session identifiers cannot be empty"));
        }
        if word.quote_style.is_some() {
            Ok(word.value.clone())
        } else {
            Ok(word.value.to_ascii_lowercase())
        }
    }

    fn qualified(&mut self, maximum: usize) -> exn::Result<Vec<String>, SqlError> {
        let mut parts = vec![self.identifier()?];
        while self.eat(&Token::Period) {
            if parts.len() == maximum {
                exn::bail!(SqlError::invalid_sql(
                    "Too many parts in the session identifier"
                ));
            }
            parts.push(self.identifier()?);
        }
        Ok(parts)
    }

    fn database(&mut self) -> exn::Result<(String, Option<String>), SqlError> {
        let mut parts = self.qualified(2)?.into_iter();
        Ok((parts.next().unwrap(), parts.next()))
    }

    fn scalar(&mut self) -> exn::Result<String, SqlError> {
        Ok(match self.next() {
            Some(
                Token::SingleQuotedString(value)
                | Token::DoubleQuotedString(value)
                | Token::Number(value, _),
            ) => value.clone(),
            Some(Token::Word(word)) => word.value.clone(),
            _ => exn::bail!(SqlError::invalid_sql(
                "Expected a scalar session option value"
            )),
        })
    }

    fn option_value(&mut self) -> exn::Result<String, SqlError> {
        if self.eat(&Token::LParen) {
            let mut values = vec![self.scalar()?];
            while self.eat(&Token::Comma) {
                values.push(self.scalar()?);
            }
            if !self.eat(&Token::RParen) {
                exn::bail!(SqlError::invalid_sql(
                    "Expected a closing option list delimiter"
                ));
            }
            return Ok(values.join(","));
        }
        self.scalar()
    }

    fn options(&mut self) -> exn::Result<ContextOptions, SqlError> {
        let mut options = ContextOptions::new();
        if !self.eat(&Token::LParen) || self.eat(&Token::RParen) {
            return Ok(options);
        }
        loop {
            let key = self.identifier()?.to_ascii_lowercase();
            let has_equals = self.eat(&Token::Eq);
            let value = if !has_equals && matches!(self.peek(), Some(Token::Comma | Token::RParen))
            {
                "true".into()
            } else {
                self.option_value()?
            };
            if options.insert(key, value).is_some() {
                exn::bail!(SqlError::invalid_sql("Duplicate session option"));
            }
            if self.eat(&Token::RParen) {
                break;
            }
            if !self.eat(&Token::Comma) {
                exn::bail!(SqlError::invalid_sql(
                    "Expected a comma or a closing option delimiter"
                ));
            }
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_catalogs_and_schemas() {
        assert!(matches!(
            parse_context_sql("SHOW CATALOGS").unwrap(),
            Some(ContextStatement::ShowDatabases)
        ));
        for (sql, expected) in [
            ("SHOW SCHEMAS", None),
            ("SHOW SCHEMAS IN Sample", Some("sample")),
            ("SHOW NAMESPACES FROM demo", Some("demo")),
        ] {
            let Some(ContextStatement::ShowSchemas { database }) = parse_context_sql(sql).unwrap()
            else {
                panic!("{sql}")
            };
            assert_eq!(database.as_deref(), expected);
            crate::validate_read_only_sql(sql).unwrap();
        }
        assert!(parse_context_sql("SHOW SCHEMAS FROM").is_err());
        assert!(parse_context_sql("SHOW SCHEMAS IN a.b").is_err());
    }

    #[test]
    fn workspace_changes_are_rejected_as_sql() {
        for sql in [
            "CREATE SECRET token (TYPE bearer)",
            "CREATE OR REPLACE TEMP SECRET t",
            "DROP SECRET x",
            "SHOW SECRETS",
            "ATTACH 'db.goose' AS work",
            "DETACH x",
            "USE sample",
            "SET timezone='UTC'",
        ] {
            assert!(parse_context_sql(sql).is_err(), "{sql}");
            assert!(crate::validate_sql_syntax(sql).is_err(), "{sql}");
        }
        assert!(parse_context_sql("SHOW TABLES FROM warehouse.analytics")
            .unwrap()
            .is_some());
        assert!(parse_context_sql(
            "OPTIMIZE TABLE archive.analytics.events (sort_by (id, day), DRY_RUN true)"
        )
        .unwrap()
        .is_some());
        assert!(parse_context_sql("CREATE TABLE t (id INT)")
            .unwrap()
            .is_none());
        assert!(parse_context_sql("DROP SECRET s; SELECT 1").is_err());
        assert!(crate::validate_read_only_sql("SHOW SECRETS").is_err());
        assert!(crate::validate_read_only_sql("ATTACH '/tmp/example'").is_err());
    }
}
