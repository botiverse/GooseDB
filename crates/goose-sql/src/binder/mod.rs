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

mod context;
mod etl;
mod etl_options;
mod exploratory;
pub use exploratory::DynamicPivot;
mod expr;
mod grouping;
mod guardrails;
mod join;
mod query;
mod sample;
mod scan;
mod scope;

use std::collections::HashMap;

pub use context::parse_context_sql;
pub use context::ContextOptions;
pub use context::ContextStatement;
pub use context::ContextTarget;
pub use context::OptimizeKind;
use goose_ir::LogicalPlan;
use goose_ir::Schema;
use goose_ir::SinkFormat;
use guardrails::parse_one_statement;
pub use guardrails::validate_read_only_sql;
pub use sample::load_sample_result_schema;
pub use sample::SampleLoadSpec;
use scope::BindScope;
use sqlparser::ast::Statement;

use crate::error::SqlError;

type BoundSelect = (LogicalPlan, BindScope);
type CteScope = HashMap<String, (u64, Schema)>;

fn declared_name(name: &sqlparser::ast::Ident) -> String {
    if name.quote_style.is_some() {
        name.value.clone()
    } else {
        name.value.to_ascii_lowercase()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkTableTarget {
    pub path: String,
    pub format: SinkFormat,
    pub partition_by: Vec<String>,
    pub options: goose_ir::SinkOptions,
}

pub trait SchemaProvider {
    /// Checks permission to read a query source before resolving its schema.
    fn validate_source_read(&self) -> exn::Result<(), SqlError> {
        Ok(())
    }

    fn table_schema(&self, name: &str) -> Option<Schema>;

    /// Returns visible table names for diagnostics, without querying remote services.
    fn candidate_table_names(&self, _scope: &[String]) -> Vec<String> {
        Vec::new()
    }

    fn missing_table_message(&self, name: &str) -> String {
        let mut message = format!("Table '{name}' not found");
        if name.len() <= 128 && !name.contains(['/', '\\', ':']) {
            let parts: Vec<_> = name.split('.').map(str::to_owned).collect();
            let names = self.candidate_table_names(&parts);
            if let Some(candidate) = scope::suggest_name(name, names.iter().map(String::as_str)) {
                message.push_str(&format!(". Did you mean '{candidate}'?"));
            }
        }
        message
    }

    /// Validates mount-level write access before planning a named table mutation.
    fn validate_table_write(&self, _name: &str, _temporary: bool) -> exn::Result<(), SqlError> {
        Ok(())
    }

    /// Returns whether a custom storage driver is registered for SQL reads and writes.
    fn has_custom_format(&self, _name: &str) -> bool {
        false
    }

    /// Returns the SQL for a built-in dataset query.
    fn sample_query(&self, _dataset: &str, _query_nr: i32) -> exn::Result<&'static str, SqlError> {
        exn::bail!(SqlError::invalid_sql(
            "Built-in sample queries are not enabled on this schema provider"
        ));
    }

    /// Returns the built-in dataset's table roster when sample datasets are enabled.
    fn sample_dataset_tables(
        &self,
        _dataset: &str,
    ) -> exn::Result<Option<&'static [&'static str]>, SqlError> {
        Ok(None)
    }

    /// Fallible schema lookup used during SQL binding so ad-hoc remote object-storage URIs
    /// (`SELECT * FROM 's3://...'`) surface real auth/transport errors instead of misreporting
    /// "Table not found".
    fn table_schema_checked(&self, name: &str) -> exn::Result<Option<Schema>, SqlError> {
        Ok(self.table_schema(name))
    }

    /// Checks whether a table exists in the catalog, independently of ad-hoc path reads.
    fn catalog_table_exists(&self, name: &str) -> exn::Result<bool, SqlError> {
        self.table_schema_checked(name)
            .map(|schema| schema.is_some())
    }

    /// Returns the columns that may be addressed by an explicit scan projection.
    fn table_scan_schema_checked(&self, name: &str) -> exn::Result<Option<Schema>, SqlError> {
        self.table_schema_checked(name)
    }

    fn discover_pivot_values(
        &self,
        _plan: LogicalPlan,
    ) -> exn::Result<Vec<goose_ir::ScalarValue>, SqlError> {
        exn::bail!(SqlError::invalid_sql(
            "Dynamic PIVOT requires a query executor"
        ));
    }

    /// Resolves an existing registered table's physical storage target for `INSERT INTO` / `INSERT
    /// OVERWRITE`.
    fn sink_target(&self, _name: &str) -> Option<SinkTableTarget> {
        None
    }

    fn sink_target_checked(&self, name: &str) -> exn::Result<Option<SinkTableTarget>, SqlError> {
        Ok(self.sink_target(name))
    }

    /// Resolves a default storage path for `CREATE [OR REPLACE] TABLE <name> AS <query>` when
    /// `LOCATION` is omitted.
    fn default_table_format(&self) -> Option<SinkFormat> {
        None
    }

    /// Resolves the storage format for an implicit target, including a qualified mount name.
    fn default_table_format_for(&self, _name: &str) -> Option<SinkFormat> {
        self.default_table_format()
    }

    fn default_table_location(&self, _name: &str) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone)]
pub enum SqlStatement {
    Context(Box<ContextStatement>),
    Query(LogicalPlan),
    DynamicPivot(Box<DynamicPivot>),
    LoadSample(Box<SampleLoadSpec>),
    Explain {
        plan: LogicalPlan,
        verbose: bool,
        analyze: bool,
    },
    ShowTables,
    DescribeTable {
        table_name: String,
    },
    CreateTable {
        name: String,
        temporary: bool,
        schema: Schema,
        partition_by: Vec<String>,
        location: String,
        format: SinkFormat,
        format_version: u8,
        options: goose_ir::SinkOptions,
        or_replace: bool,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        temporary: bool,
        if_exists: bool,
        purge: bool,
    },
    NoOp {
        message: String,
    },
}

pub struct SqlBinder<'a> {
    provider: &'a dyn SchemaProvider,
    named_windows: std::collections::HashMap<String, sqlparser::ast::WindowSpec>,
    ctes: Vec<CteScope>,
    cte_defs: Vec<goose_ir::CteDef>,
    alias_counter: std::rc::Rc<std::cell::Cell<usize>>,
    outer_scopes: Vec<BindScope>,
    explain_only: bool,
    sample_fallback_dataset: Option<String>,
    statement_time: std::rc::Rc<std::cell::Cell<Option<i64>>>,
}

impl<'a> SqlBinder<'a> {
    pub fn new(provider: &'a dyn SchemaProvider) -> Self {
        Self {
            provider,
            named_windows: Default::default(),
            ctes: Vec::new(),
            cte_defs: Vec::new(),
            alias_counter: std::rc::Rc::new(std::cell::Cell::new(0)),
            outer_scopes: Vec::new(),
            explain_only: false,
            sample_fallback_dataset: None,
            statement_time: Default::default(),
        }
    }

    fn next_unique_col(&mut self, base: &str) -> String {
        let id = self.alias_counter.get();
        self.alias_counter.set(id + 1);
        format!("__col_{id}_{base}")
    }

    pub fn sql_to_statement(&mut self, sql: &str) -> exn::Result<SqlStatement, SqlError> {
        self.statement_time.set(None);
        match parse_goose_sql(sql)? {
            ParsedSql::Sample(call) => self.bind_sample_call(call),
            ParsedSql::Direct(stmt) => Ok(*stmt),
            ParsedSql::Exploratory((stmt, explain, tail)) => {
                self.bind_exploratory(stmt, explain, tail)
            }
            ParsedSql::Etl(etl) => self.bind_custom_etl(etl),
            ParsedSql::Create(create) => self.bind_ctas_fallback(*create),
        }
    }

    fn resolve_table_reference(
        &self,
        name: &sqlparser::ast::ObjectName,
    ) -> exn::Result<String, SqlError> {
        self.resolve_table_reference_parts(
            expr::object_name_str(name),
            scope::fold_unquoted_parts(name),
        )
    }

    fn resolve_table_reference_parts(
        &self,
        exact: String,
        folded: String,
    ) -> exn::Result<String, SqlError> {
        if exact != folded && !self.provider.catalog_table_exists(&exact)? {
            Ok(folded)
        } else {
            Ok(exact)
        }
    }

    fn bind_statement_inner(&mut self, stmt: &Statement) -> exn::Result<SqlStatement, SqlError> {
        match stmt {
            Statement::Query(q) => Ok(SqlStatement::Query(self.bind_query(q)?)),
            Statement::CreateTable(ct) => self.bind_create_table_stmt(ct),
            Statement::Insert(ins) => Ok(SqlStatement::Query(self.bind_insert(ins)?)),
            Statement::ShowTables { .. } => Ok(SqlStatement::ShowTables),
            Statement::ExplainTable { table_name, .. } => {
                let name = self.resolve_table_reference(table_name)?;
                if name.is_empty() {
                    exn::bail!(SqlError::invalid_sql("DESCRIBE requires a table name"));
                }
                Ok(SqlStatement::DescribeTable { table_name: name })
            }
            Statement::ShowColumns { show_options, .. } => self.bind_show_columns(show_options),
            Statement::Drop {
                object_type,
                if_exists,
                names,
                purge,
                temporary,
                ..
            } => self.bind_drop_table(object_type, *if_exists, names, *purge, *temporary),
            Statement::Explain {
                analyze,
                verbose,
                statement,
                ..
            } => {
                let prior = self.explain_only;
                self.explain_only |= !analyze;
                let inner = self.bind_statement_inner(statement);
                self.explain_only = prior;
                match inner? {
                    SqlStatement::Query(plan) => Ok(SqlStatement::Explain {
                        plan,
                        verbose: *verbose,
                        analyze: *analyze,
                    }),
                    SqlStatement::Explain { .. } => Err(exn::Exn::new(SqlError::invalid_sql(
                        "Nested EXPLAIN is not supported",
                    ))),
                    _ => Err(exn::Exn::new(SqlError::invalid_sql(
                        "EXPLAIN is only supported for SELECT/VALUES/CTAS/INSERT/COPY statements",
                    ))),
                }
            }
            Statement::Delete(_) | Statement::Update(_) | Statement::Merge(_) => exn::bail!(SqlError::invalid_sql(
                "Row-level DELETE, UPDATE and MERGE are not supported; rewrite partitions or tables with INSERT OVERWRITE or CREATE OR REPLACE TABLE"
            )),
            Statement::AlterTable(_) | Statement::AlterIndex { .. } | Statement::AlterView(_) | Statement::AlterSchema(_) => exn::bail!(SqlError::invalid_sql(
                "ALTER DDL is not supported; recreate the table with CREATE OR REPLACE TABLE"
            )),
            Statement::Truncate(_) => exn::bail!(SqlError::invalid_sql(
                "TRUNCATE is not supported; replace the table with INSERT OVERWRITE or CREATE OR REPLACE TABLE"
            )),
            Statement::StartTransaction { .. } | Statement::Commit { .. } | Statement::Rollback { .. } | Statement::Savepoint { .. } | Statement::ReleaseSavepoint { .. } => exn::bail!(SqlError::invalid_sql(
                "Multi-statement transactions are not supported; each statement commits atomically"
            )),
            other => {
                let rendered = other.to_string();
                let keyword = rendered.split_whitespace().next().filter(|word| sqlparser::keywords::ALL_KEYWORDS.contains(word));
                let message = keyword.map_or_else(|| "Unsupported SQL statement".to_owned(), |word| format!("Unsupported SQL statement: {word}"));
                exn::bail!(SqlError::invalid_sql(message));
            }
        }
    }
}

enum ParsedSql {
    Sample(sample::SampleCall),
    Direct(Box<SqlStatement>),
    Exploratory(exploratory::ParsedExploratory),
    Etl(etl::CustomEtl),
    Create(Box<etl::ParsedCreate>),
}

fn first_word(sql: &str) -> &str {
    crate::strip_leading_sql_comments(sql)
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or_default()
}

fn parse_goose_sql(sql: &str) -> exn::Result<ParsedSql, SqlError> {
    let word = first_word(sql);
    if word.eq_ignore_ascii_case("SELECT") || word.eq_ignore_ascii_case("VALUES") {
        return parse_one_statement(sql)
            .map(|stmt| ParsedSql::Etl(etl::CustomEtl::Statement(Box::new(stmt))));
    }
    if let Some(call) = sample::parse_call_sql(sql)? {
        return Ok(ParsedSql::Sample(call));
    }
    if let Some(ctx) = parse_context_sql(sql)? {
        return Ok(ParsedSql::Direct(Box::new(SqlStatement::Context(
            Box::new(ctx),
        ))));
    }
    if let Some(table_name) = parse_describe_location_sql(sql)? {
        return Ok(ParsedSql::Direct(Box::new(SqlStatement::DescribeTable {
            table_name,
        })));
    }
    if let Some(stmt) = exploratory::parse_exploratory(sql)? {
        return Ok(ParsedSql::Exploratory(stmt));
    }
    if let Some(etl) = SqlBinder::parse_custom_etl_sql(sql)? {
        return Ok(ParsedSql::Etl(etl));
    }
    match parse_one_statement(sql) {
        Ok(stmt) => Ok(ParsedSql::Etl(etl::CustomEtl::Statement(Box::new(stmt)))),
        Err(error) => SqlBinder::parse_ctas_fallback(sql)?
            .map(|c| ParsedSql::Create(Box::new(c)))
            .ok_or(error),
    }
}

/// Checks one statement's grammar without looking up tables or binding parameters.
pub fn validate_sql_syntax(sql: &str) -> exn::Result<(), SqlError> {
    if crate::strip_leading_sql_comments(sql).trim().is_empty() {
        return Ok(());
    }
    parse_goose_sql(sql).map(drop)
}

/// Returns whether execution would mutate session-local temporary tables.
pub fn mutates_temp_tables(sql: &str) -> bool {
    match parse_goose_sql(sql) {
        Ok(ParsedSql::Sample(sample::SampleCall::Load(spec))) => {
            spec.temporary || spec.format == Some(SinkFormat::Memory)
        }
        Ok(ParsedSql::Create(create)) => create.temporary && create.explain.is_none(),
        Ok(ParsedSql::Etl(etl::CustomEtl::Statement(stmt))) => match stmt.as_ref() {
            Statement::CreateTable(create) => create.temporary,
            Statement::Drop {
                object_type: sqlparser::ast::ObjectType::Table,
                temporary,
                ..
            } => *temporary,
            _ => false,
        },
        _ => false,
    }
}

/// Keeps a quoted, single-component filename distinct from a catalog identifier.
fn quoted_location(name: &str) -> exn::Result<String, SqlError> {
    let name = name.trim();
    if name.is_empty() {
        exn::bail!(SqlError::invalid_sql(
            "Expected a non-empty quoted path or URI"
        ));
    }
    if name == "-" || name.contains('/') || std::path::Path::new(name).is_absolute() {
        Ok(name.to_owned())
    } else {
        Ok(format!("./{name}"))
    }
}

/// Parses zero-catalog `DESCRIBE '<path_or_uri>'` (and `DESC [TABLE] '<path_or_uri>'`) where the
/// target is a single-quoted string literal rather than a catalog identifier.
pub(super) fn parse_describe_location_sql(sql: &str) -> exn::Result<Option<String>, SqlError> {
    use sqlparser::dialect::GenericDialect;
    use sqlparser::tokenizer::Token;
    use sqlparser::tokenizer::Tokenizer;

    let Ok(tokens) = Tokenizer::new(&GenericDialect {}, sql).tokenize() else {
        return Ok(None);
    };
    let mut sig: Vec<&Token> = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .collect();
    while matches!(sig.last(), Some(Token::SemiColon)) {
        sig.pop();
    }
    let Some(Token::Word(first)) = sig.first() else {
        return Ok(None);
    };
    if first.quote_style.is_some()
        || (!first.value.eq_ignore_ascii_case("DESCRIBE")
            && !first.value.eq_ignore_ascii_case("DESC"))
    {
        return Ok(None);
    }
    let rest = match sig.get(1) {
        Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("TABLE") =>
        {
            &sig[2..]
        }
        _ => &sig[1..],
    };
    if rest.len() != 1 {
        return Ok(None);
    }
    let Token::SingleQuotedString(loc) = rest[0] else {
        return Ok(None);
    };
    quoted_location(loc).map(Some)
}
