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

use sqlparser::ast::helpers::attached_token::AttachedToken;
use sqlparser::ast::*;
use sqlparser::tokenizer::Location;
use sqlparser::tokenizer::Span;

use super::lex;
use super::Kind;
use super::SourceSpan;
use super::Token;
use crate::syntax::ast::Statement;
use crate::SqlError;

mod expression;
mod query;
mod statement;

type Result<T> = exn::Result<T, SqlError>;

// Bound recursive syntax (subqueries, parentheses and prefix operators). Flat
// lists and left-associative operators are consumed in loops.
const MAX_NESTING: usize = 128;

pub(crate) fn parse(sql: &str) -> Result<Statement> {
    grammar(sql)?.complete(Grammar::statement)
}

pub(crate) fn projection_list(sql: &str) -> Result<Vec<SelectItem>> {
    grammar(sql)?.complete(|p| p.list(Grammar::item))
}

pub(crate) fn column_definitions(sql: &str) -> Result<Vec<ColumnDef>> {
    grammar(sql)?.complete(|p| {
        p.list(|p| {
            let name = p.ident()?;
            let data_type = p.ty()?;
            let mut options = vec![];
            loop {
                let option = if p.eat("NOT") {
                    p.expect("NULL")?;
                    ColumnOption::NotNull
                } else if p.eat("NULL") {
                    ColumnOption::Null
                } else {
                    break;
                };
                options.push(ColumnOptionDef { name: None, option });
            }
            Ok(ColumnDef {
                name,
                data_type,
                options,
            })
        })
    })
}

fn grammar(sql: &str) -> Result<Grammar<'_>> {
    let mut tokens = Vec::new();
    let mut locations = Vec::new();
    let mut line = 1;
    let mut column = 1;
    for token in lex(sql)? {
        let start = Location::new(line, column);
        for c in token.text.chars() {
            if c == '\n' {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }
        if token.kind != Kind::Trivia {
            locations.push(Span::new(start, Location::new(line, column)));
            tokens.push(token);
        }
    }
    Ok(Grammar {
        sql,
        tokens,
        locations,
        pos: 0,
        depth: 0,
    })
}

struct Grammar<'a> {
    sql: &'a str,
    tokens: Vec<Token<'a>>,
    // The binder's existing AST uses character locations.
    locations: Vec<Span>,
    pos: usize,
    depth: usize,
}

impl<'a> Grammar<'a> {
    fn complete<T>(mut self, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let result = parse(&mut self)?;
        while self.eat(";") {}
        if self.peek().is_some() {
            return Err(self.error("Expected end of statement"));
        }
        Ok(result)
    }
    fn peek(&self) -> Option<Token<'a>> {
        self.tokens.get(self.pos).copied()
    }
    fn at(&self, text: &str) -> bool {
        self.peek().is_some_and(|t| {
            if t.kind == Kind::Word {
                t.word(text)
            } else {
                t.text == text
            }
        })
    }
    fn eat(&mut self, text: &str) -> bool {
        if self.at(text) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, text: &str) -> Result<()> {
        if self.eat(text) {
            Ok(())
        } else {
            Err(self.error(&format!("Expected {text}")))
        }
    }
    fn error(&self, msg: &str) -> exn::Exn<SqlError> {
        let span = self.peek().map_or(
            SourceSpan {
                start: self.sql.len(),
                end: self.sql.len(),
            },
            |t| t.span,
        );
        SqlError::invalid_sql(format!("SQL parse error: {msg}"))
            .at(self.sql, span)
            .into()
    }
    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_NESTING {
            return Err(self.error("SQL nesting limit exceeded"));
        }
        self.depth += 1;
        let result = parse(self);
        self.depth -= 1;
        result
    }
    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.eat(",") {
            items.push(item(self)?);
        }
        Ok(items)
    }
    fn ident(&mut self) -> Result<Ident> {
        let Some(token) = self
            .peek()
            .filter(|t| matches!(t.kind, Kind::Word | Kind::Identifier))
        else {
            return Err(self.error("Expected identifier"));
        };
        let span = self.locations[self.pos];
        self.pos += 1;
        Ok(Ident {
            value: token.value(),
            quote_style: (token.kind == Kind::Identifier)
                .then(|| token.text.chars().next().unwrap()),
            span,
        })
    }
    fn name(&mut self) -> Result<Vec<Ident>> {
        let mut names = vec![self.ident()?];
        while self.at(".")
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Identifier))
        {
            self.pos += 1;
            names.push(self.ident()?);
        }
        Ok(names)
    }
    fn query_start(&self) -> bool {
        self.at("SELECT") || self.at("WITH") || self.at("VALUES") || self.at("FROM")
    }
}

fn bare_query(body: SetExpr) -> Query {
    Query {
        with: None,
        body: Box::new(body),
        order_by: None,
        limit_clause: None,
        fetch: None,
        locks: vec![],
        for_clause: None,
        settings: None,
        format_clause: None,
        pipe_operators: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_queries_and_quoted_unicode_names() {
        let sql = r#"WITH t AS (SELECT 2 AS "列") SELECT sum("列") OVER () FROM t"#;
        let statement = parse(sql).unwrap();
        let Statement::Query(query) = statement else {
            panic!("expected query")
        };
        assert_eq!(query.to_string(), sql);
    }

    #[test]
    fn reports_byte_ranges_on_multiline_input() {
        let sql = "SELECT '城市',\n  )";
        let error = parse(sql).unwrap_err();
        let span = error.span.unwrap();
        assert_eq!(&sql[span.start..span.end], ")");
        assert_eq!(span.line_column(sql), Some((2, 3)));
    }
}
