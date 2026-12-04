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

use crate::error::SqlError;
use crate::syntax::ast::Statement;
pub(super) use crate::syntax::parser::parse as parse_one_statement;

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
        Statement::ShowTables | Statement::Describe(_) => Ok(()),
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
    use crate::validate_sql_syntax;
    #[test]
    fn from_first_after_query_prefixes() {
        for sql in [
            "EXPLAIN ANALYZE FROM tbl WHERE x = 1",
            "EXPLAIN VERBOSE FROM tbl WHERE x = 1",
            "CREATE TABLE out_table AS FROM tbl WHERE x = 1",
            "WITH c(x) AS (SELECT coalesce((1), 2)) FROM c WHERE x > 0",
        ] {
            validate_sql_syntax(sql).unwrap_or_else(|err| panic!("{sql}: {err:?}"));
        }
        assert!(validate_sql_syntax("SELECT (2) FROM a WHERE x IS DISTINCT FROM 3").is_ok());
    }
}
