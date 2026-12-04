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

use super::lex;
use super::Kind;
use super::SourceSpan;
use super::Token;
use crate::syntax::ast::Statement;
use crate::syntax::ast::*;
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

pub(crate) fn parse_range(sql: &str, range: std::ops::Range<usize>) -> Result<Statement> {
    grammar_range(sql, range)?.complete(Grammar::statement)
}

pub(crate) fn projection_list<'a>(sql: &'a str, tokens: &[Token<'a>]) -> Result<Vec<SelectItem>> {
    let end = tokens.last().map_or(sql.len(), |t| t.span.end);
    from_tokens(sql, tokens.to_vec(), end).complete(|p| p.list(Grammar::item))
}

/// Prefix PIVOT/UNPIVOT/SUMMARIZE use the ordinary query grammar for their input.
/// Inserted SELECT/FROM tokens occupy zero bytes; user expressions keep their original ranges.
pub(crate) fn query_fragment<'a>(
    sql: &'a str,
    prefix: &[Token<'a>],
    before: &'static str,
    body: &[Token<'a>],
    after: &'static str,
) -> Result<Box<Query>> {
    let mut tokens = prefix.to_vec();
    let start = body.first().map_or(sql.len(), |t| t.span.start);
    let end = body.last().map_or(start, |t| t.span.end);
    let insert = |tokens: &mut Vec<Token<'a>>, text, at| -> Result<()> {
        for mut token in lex(text)?.into_iter().filter(|t| t.kind != Kind::Trivia) {
            token.span = SourceSpan { start: at, end: at };
            tokens.push(token);
        }
        Ok(())
    };
    insert(&mut tokens, before, start)?;
    tokens.extend_from_slice(body);
    insert(&mut tokens, after, end)?;
    from_tokens(sql, tokens, end)
        .complete(Grammar::query)
        .map(Box::new)
}

pub(crate) fn column_definitions(
    sql: &str,
    range: std::ops::Range<usize>,
    omitted: &[SourceSpan],
) -> Result<Vec<ColumnDef>> {
    let mut grammar = grammar_range(sql, range)?;
    let mut omitted = omitted.iter().peekable();
    grammar.tokens.retain(|token| {
        while omitted
            .peek()
            .is_some_and(|span| span.end <= token.span.start)
        {
            omitted.next();
        }
        omitted
            .peek()
            .is_none_or(|span| token.span.start < span.start)
    });
    grammar.complete(|p| {
        p.list(|p| {
            let name = p.ident()?;
            let data_type = p.ty()?;
            let mut nullable = true;
            loop {
                if p.eat("NOT") {
                    p.expect("NULL")?;
                    nullable = false;
                } else if p.eat("NULL") {
                    nullable = true;
                } else {
                    break;
                }
            }
            Ok(ColumnDef {
                name,
                data_type,
                nullable,
            })
        })
    })
}

fn grammar(sql: &str) -> Result<Grammar<'_>> {
    grammar_range(sql, 0..sql.len())
}

fn grammar_range(sql: &str, range: std::ops::Range<usize>) -> Result<Grammar<'_>> {
    let mut tokens = lex(&sql[range.clone()]).map_err(|e| {
        let err = (*e).clone().remap(sql, |s| s.offset(range.start));
        e.raise(err)
    })?;
    tokens.retain(|t| t.kind != Kind::Trivia);
    for token in &mut tokens {
        token.span = token.span.offset(range.start);
    }
    Ok(from_tokens(sql, tokens, range.end))
}

fn from_tokens<'a>(sql: &'a str, tokens: Vec<Token<'a>>, end: usize) -> Grammar<'a> {
    Grammar {
        end,
        sql,
        source: sql.into(),
        tokens,
        pos: 0,
        depth: 0,
    }
}

struct Grammar<'a> {
    sql: &'a str,
    tokens: Vec<Token<'a>>,
    source: std::sync::Arc<str>,
    pos: usize,
    depth: usize,
    end: usize,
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
    fn fragment(&self, start: usize) -> Fragment {
        Fragment {
            source: self.source.clone(),
            span: SourceSpan {
                start: self.tokens[start].span.start,
                end: self.tokens[self.pos - 1].span.end,
            },
        }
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
                start: self.end,
                end: self.end,
            },
            |t| t.span,
        );
        SqlError::invalid_sql(format!("SQL parse error: {msg}"))
            .at(self.sql, span)
            .into()
    }
    #[stacksafe::stacksafe]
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
            if self.at(")") || self.at("]") {
                break;
            }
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
        let span = Some(token.span);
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
        fetch: false,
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
        assert!(query.with.is_some());
    }

    #[test]
    fn escape_literals_preserve_parameters_and_statement_boundaries() {
        let script = r"SELECT E'it\'s ?; 中', E'line\nnext'; SELECT ?";
        let statements = crate::split_sql_statements(script);
        assert_eq!(statements.len(), 2);
        let Statement::Query(query) = parse(&statements[0]).unwrap() else {
            panic!()
        };
        let SetExpr::Select(select) = query.body.as_ref() else {
            panic!()
        };
        let values = select
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::UnnamedExpr(Expr {
                    kind: ExprKind::Value(v),
                    ..
                }) => v.clone().into_string().unwrap(),
                _ => panic!(),
            })
            .collect::<Vec<_>>();
        assert_eq!(values, ["it's ?; 中", "line\nnext"]);
        assert_eq!(crate::max_positional_parameter(&statements[0]).unwrap(), 0);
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
