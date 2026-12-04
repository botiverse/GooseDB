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

use sqlparser::ast::Query;
use sqlparser::ast::SetExpr;
use sqlparser::ast::Statement;
use sqlparser::dialect::GenericDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Token;
use sqlparser::tokenizer::TokenWithSpan;
use sqlparser::tokenizer::Tokenizer;
use stacksafe::stacksafe;

use crate::error::SqlError;

#[stacksafe]
pub(super) fn parse_one_statement(sql: &str) -> exn::Result<Statement, SqlError> {
    if let Ok(statement) = crate::syntax::parser::parse(sql) {
        return Ok(statement);
    }
    let normalized = super::exploratory::normalize_asof(sql)?;
    let sql = normalized.as_deref().unwrap_or(sql);
    let dialect = GenericDialect {};
    let tokenize = || {
        let mut tokens = Tokenizer::new(&dialect, sql)
            .tokenize_with_location()
            .map_err(|e| SqlError::invalid_sql(format!("SQL parse error: {e}")))?;
        for token in &mut tokens {
            if token.token == Token::Sharp {
                token.token = Token::Caret;
            }
        }
        Ok::<_, SqlError>(tokens)
    };
    let parse = |tokens| {
        Parser::new(&dialect)
            .with_recursion_limit(8192)
            .with_options(sqlparser::parser::ParserOptions::new().with_trailing_commas(true))
            .with_tokens_with_locations(tokens)
            .parse_statements()
    };
    let tokens = tokenize()?;
    let extensions = tokens.iter().any(|t| matches!(&t.token, Token::Word(w) if matches!(w.keyword, Keyword::TABLESAMPLE | Keyword::MATERIALIZED | Keyword::FROM)));
    let mut statements = match parse(tokens) {
        Err(error) if extensions => {
            let mut tokens = tokenize()?;
            normalize_relation_extensions(&mut tokens);
            parse(tokens).map_err(|_| error)
        }
        result => result,
    }
    .map_err(|e| SqlError::invalid_sql(format!("SQL parse error: {e}")))?;
    if statements.len() != 1 {
        return Err(exn::Exn::new(SqlError::invalid_sql(format!(
            "Expected exactly 1 SQL statement, found {}",
            statements.len()
        ))));
    }
    Ok(statements.pop().unwrap())
}

/// Keep the same dialect for every expression. The binder manages its own CTE
/// materialization, and accepts the table alias on either side of a sample.
fn normalize_relation_extensions(tokens: &mut Vec<TokenWithSpan>) {
    tokens.retain(|t| !matches!(t.token, Token::Whitespace(_)));
    let keyword = |t: Option<&TokenWithSpan>| match t.map(|t| &t.token) {
        Some(Token::Word(w)) => Some(w.keyword),
        _ => None,
    };
    let mut i = 0;
    while i < tokens.len() {
        // FROM without a SELECT list can take the usual filtering and grouping clauses.
        if keyword(tokens.get(i)) == Some(Keyword::FROM) && starts_query(&tokens[..i]) {
            let dialect = GenericDialect {};
            let mut parser = Parser::new(&dialect)
                .with_recursion_limit(8192)
                .with_options(sqlparser::parser::ParserOptions::new().with_trailing_commas(true))
                .with_tokens_with_locations(tokens[i..].to_vec());
            if parser
                .parse_select()
                .is_ok_and(|s| matches!(s.flavor, sqlparser::ast::SelectFlavor::FromFirstNoSelect))
            {
                tokens.splice(
                    i..i,
                    [
                        TokenWithSpan::wrap(Token::make_word("SELECT", None)),
                        TokenWithSpan::wrap(Token::Mul),
                    ],
                );
                i += 2;
            }
        }
        if keyword(tokens.get(i)) == Some(Keyword::VERSION)
            && keyword(tokens.get(i + 1)) == Some(Keyword::AS)
            && keyword(tokens.get(i + 2)) == Some(Keyword::OF)
            && tokens
                .get(i + 3)
                .is_some_and(|t| matches!(t.token, Token::Number(..)))
        {
            normalize_snapshot(tokens, i);
        }
        if keyword(tokens.get(i)) == Some(Keyword::AS) {
            let hint = i + 1 + usize::from(keyword(tokens.get(i + 1)) == Some(Keyword::NOT));
            if keyword(tokens.get(hint)) == Some(Keyword::MATERIALIZED)
                && tokens
                    .get(hint + 1)
                    .is_some_and(|t| t.token == Token::LParen)
                && matches!(
                    tokens.get(hint + 2).and_then(|t| keyword(Some(t))),
                    Some(
                        Keyword::SELECT
                            | Keyword::WITH
                            | Keyword::VALUES
                            | Keyword::TABLE
                            | Keyword::FROM
                    ) | None
                )
            {
                tokens.drain(i + 1..=hint);
            }
        }
        if keyword(tokens.get(i)) == Some(Keyword::TABLESAMPLE) {
            // Let the normal parser find both ends. It understands REPEATABLE,
            // bare/quoted aliases, column alias lists and following join clauses.
            let mut source = vec![TokenWithSpan::wrap(Token::make_word("source", None))];
            source.extend_from_slice(&tokens[i..]);
            let dialect = GenericDialect {};
            let mut parser = Parser::new(&dialect)
                .with_recursion_limit(8192)
                .with_options(sqlparser::parser::ParserOptions::new().with_trailing_commas(true))
                .with_tokens_with_locations(source);
            if parser.parse_table_factor().is_ok() {
                let alias_start = parser.index().saturating_sub(1);
                if parser.maybe_parse_table_alias().is_ok_and(|a| a.is_some()) {
                    let end = i + parser.index() - 1;
                    tokens[i..end].rotate_left(alias_start);
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn starts_query(before: &[TokenWithSpan]) -> bool {
    let keyword = |t: &TokenWithSpan| match &t.token {
        Token::Word(w) => Some(w.keyword),
        _ => None,
    };
    let Some(last) = before.last() else {
        return true;
    };
    let set_operator = |k| {
        matches!(
            k,
            Some(Keyword::UNION | Keyword::INTERSECT | Keyword::EXCEPT)
        )
    };
    if last.token == Token::LParen
        || set_operator(keyword(last))
        || keyword(last) == Some(Keyword::EXPLAIN)
    {
        return true;
    }
    if matches!(keyword(last), Some(Keyword::ALL | Keyword::DISTINCT)) {
        return before
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|t| set_operator(keyword(t)));
    }
    if matches!(keyword(last), Some(Keyword::ANALYZE | Keyword::VERBOSE)) {
        return before
            .iter()
            .rev()
            .find(|t| !matches!(keyword(t), Some(Keyword::ANALYZE | Keyword::VERBOSE)))
            .is_some_and(|t| keyword(t) == Some(Keyword::EXPLAIN));
    }
    if keyword(last) == Some(Keyword::AS) {
        return before.iter().any(|t| keyword(t) == Some(Keyword::CREATE));
    }
    if last.token != Token::RParen {
        return false;
    }
    let mut depth = 0;
    for (i, t) in before.iter().enumerate().rev() {
        match t.token {
            Token::RParen => depth += 1,
            Token::LParen if depth == 0 => break,
            Token::LParen => depth -= 1,
            _ if depth == 0 && keyword(t) == Some(Keyword::WITH) => {
                let first = i
                    + 1
                    + usize::from(
                        before
                            .get(i + 1)
                            .is_some_and(|t| keyword(t) == Some(Keyword::RECURSIVE)),
                    );
                let dialect = GenericDialect {};
                let mut parser = Parser::new(&dialect)
                    .with_recursion_limit(8192)
                    .with_options(
                        sqlparser::parser::ParserOptions::new().with_trailing_commas(true),
                    )
                    .with_tokens_with_locations(before[first..].to_vec());
                return parser.parse_comma_separated(|p| p.parse_cte()).is_ok()
                    && parser.peek_token().token == Token::EOF;
            }
            _ => {}
        }
    }
    false
}

/// Lower a relation's version suffix while retaining the original identifier and path tokens.
fn normalize_snapshot(tokens: &mut Vec<TokenWithSpan>, index: usize) {
    let wrap = TokenWithSpan::wrap;
    let mut start = index;
    let Some(previous) = index.checked_sub(1) else {
        return;
    };
    if tokens[previous].token == Token::RParen {
        let mut depth = 1;
        for pos in (0..previous).rev() {
            match tokens[pos].token {
                Token::RParen => depth += 1,
                Token::LParen => {
                    depth -= 1;
                    if depth == 0 {
                        start = pos;
                        break;
                    }
                }
                _ => {}
            }
        }
        if start == index
            || start == 0
            || !matches!(&tokens[start - 1].token, Token::Word(w) if w.quote_style.is_none() && (w.value.eq_ignore_ascii_case("read_iceberg") || w.value.eq_ignore_ascii_case("iceberg_scan")))
        {
            return;
        }
        let id = tokens[index + 3].clone();
        tokens.splice(
            previous..index + 4,
            [
                wrap(Token::Comma),
                wrap(Token::make_word("snapshot_id", None)),
                wrap(Token::Eq),
                id,
                wrap(Token::RParen),
            ],
        );
        return;
    }
    let path = matches!(tokens[previous].token, Token::SingleQuotedString(_));
    if !path && !matches!(tokens[previous].token, Token::Word(_)) {
        return;
    }
    start = previous;
    while !path
        && start >= 2
        && tokens[start - 1].token == Token::Period
        && matches!(tokens[start - 2].token, Token::Word(_))
    {
        start -= 2;
    }
    if start == 0
        || !matches!(&tokens[start-1].token, Token::Word(w) if matches!(w.keyword,Keyword::FROM | Keyword::JOIN))
            && tokens[start - 1].token != Token::Comma
    {
        return;
    }
    let id = tokens[index + 3].clone();
    tokens.splice(
        index..index + 4,
        [wrap(Token::Comma), id, wrap(Token::RParen)],
    );
    tokens.splice(
        start..start,
        [
            wrap(Token::make_word(
                if path {
                    "read_iceberg"
                } else {
                    "iceberg_snapshot"
                },
                None,
            )),
            wrap(Token::LParen),
        ],
    );
}

pub fn validate_read_only_sql(sql: &str) -> exn::Result<(), SqlError> {
    if let Some(call) = super::sample::parse_call_sql(sql)
        .map_err(|error| SqlError::invalid_sql(format!("Read-only guardrail: {error}")))?
    {
        return match call {
            super::sample::SampleCall::Query(_) => Ok(()),
            super::sample::SampleCall::Load(_) => {
                Err(SqlError::invalid_sql("Read-only guardrail: sample loads write tables").into())
            }
        };
    }
    if let Some(statement) = super::parse_context_sql(sql)? {
        if statement.allowed_read_only() {
            return Ok(());
        }
        exn::bail!(SqlError::invalid_sql(
            "Read-only guardrail: session operation cannot be applied"
        ));
    }
    if super::parse_describe_location_sql(sql)?.is_some() {
        return Ok(());
    }
    if let Some((statement, _, tail)) = super::exploratory::parse_exploratory(sql)? {
        if is_read_only_query(statement.input()) && tail.as_deref().is_none_or(is_read_only_query) {
            return Ok(());
        }
        exn::bail!(SqlError::invalid_sql(
            "Read-only guardrail: expected a query without writes or locks"
        ));
    }
    let statement = parse_one_statement(sql)
        .map_err(|e| SqlError::invalid_sql(format!("Read-only guardrail: {e}")))?;
    match &statement {
        Statement::ShowTables { .. }
        | Statement::ShowColumns { .. }
        | Statement::ExplainTable { .. } => Ok(()),
        Statement::Query(query) if is_read_only_query(query) => Ok(()),
        Statement::Explain { statement, .. } => match statement.as_ref() {
            Statement::Query(query) if is_read_only_query(query) => Ok(()),
            _ => Err(exn::Exn::new(SqlError::invalid_sql(
                "Read-only guardrail: expected a query without writes or locks",
            ))),
        },
        _ => Err(exn::Exn::new(SqlError::invalid_sql(
            "Read-only guardrail: expected a query without writes or locks",
        ))),
    }
}

#[stacksafe::stacksafe]
fn is_read_only_query(query: &Query) -> bool {
    query.locks.is_empty()
        && query.with.as_ref().is_none_or(|with| {
            with.cte_tables
                .iter()
                .all(|cte| is_read_only_query(&cte.query))
        })
        && is_read_only_set_expr(&query.body)
}

#[stacksafe::stacksafe]
fn is_read_only_set_expr(expr: &SetExpr) -> bool {
    match expr {
        SetExpr::Select(select) => select.into.is_none(),
        SetExpr::Values(_) => true,
        SetExpr::Query(query) => is_read_only_query(query),
        SetExpr::SetOperation { left, right, .. } => {
            is_read_only_set_expr(left) && is_read_only_set_expr(right)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_one_statement;
    #[test]
    fn from_first_after_query_prefixes() {
        for sql in [
            "EXPLAIN ANALYZE FROM tbl WHERE x = 1",
            "EXPLAIN VERBOSE FROM tbl WHERE x = 1",
            "CREATE TABLE out_table AS FROM tbl WHERE x = 1",
            "WITH c(x) AS (SELECT coalesce((1), 2)) FROM c WHERE x > 0",
        ] {
            parse_one_statement(sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        }
        assert!(parse_one_statement("SELECT (2) FROM a WHERE x IS DISTINCT FROM 3").is_ok());
    }
}
