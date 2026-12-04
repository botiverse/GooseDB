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

use std::collections::HashSet;
use std::fmt::Write;

use goose_ir::DataType;
use goose_ir::Field;
use goose_ir::Schema;
use goose_ir::SinkFormat;
use sqlparser::ast;
use sqlparser::dialect::GenericDialect;
use sqlparser::tokenizer::Token;
use sqlparser::tokenizer::Tokenizer;

use super::SqlBinder;
use super::SqlStatement;
use crate::error::SqlError;

#[derive(Debug, Clone)]
pub struct SampleLoadSpec {
    pub dataset: String,
    pub scale_factor: Option<f64>,
    pub seed: Option<u64>,
    pub overwrite: bool,
    pub if_not_exists: bool,
    pub temporary: bool,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub tables: Option<Vec<String>>,
    pub format: Option<SinkFormat>,
    pub location: Option<String>,
    pub catalog: Option<String>,
    pub schema: Option<String>,
}

pub fn load_sample_result_schema() -> Schema {
    Schema::new(vec![
        Field::new("table_name", DataType::Utf8, false),
        Field::new("rows", DataType::Int64, false),
        Field::new("format", DataType::Utf8, false),
        Field::new("bytes", DataType::Int64, false),
        Field::new("status", DataType::Utf8, false),
    ])
}

#[derive(Clone, Copy, Default)]
struct ExplainOptions {
    analyze: bool,
    verbose: bool,
}

pub(super) enum SampleCall {
    Load(Box<SampleLoadSpec>),
    Query(SampleQueryCall),
}

pub(super) struct SampleQueryCall {
    dataset: String,
    query_nr: i32,
    explain: Option<ExplainOptions>,
}

impl SqlBinder<'_> {
    pub(super) fn bind_sample_call(
        &mut self,
        call: SampleCall,
    ) -> exn::Result<SqlStatement, SqlError> {
        match call {
            SampleCall::Load(spec) => {
                if let Some(format) = &spec.format {
                    self.validate_registered_format(format)?;
                }
                if let Some(tables) = self.provider.sample_dataset_tables(&spec.dataset)? {
                    if let Some(table) = spec
                        .tables
                        .iter()
                        .flatten()
                        .find(|table| !tables.contains(&table.as_str()))
                    {
                        exn::bail!(SqlError::invalid_sql(format!(
                            "Unknown sample table '{}.{}'",
                            spec.dataset, table
                        )));
                    }
                }
                Ok(SqlStatement::LoadSample(spec))
            }
            SampleCall::Query(call) => {
                let sql = self.provider.sample_query(&call.dataset, call.query_nr)?;
                if !["SELECT", "WITH", "VALUES"]
                    .iter()
                    .any(|word| super::first_word(sql).eq_ignore_ascii_case(word))
                {
                    exn::bail!(SqlError::invalid_sql("Sample query must be a SELECT query"));
                }
                let prior = self.explain_only;
                self.explain_only |= call.explain.is_some_and(|opts| !opts.analyze);
                let previous_dataset = self.sample_fallback_dataset.replace(call.dataset);
                let statement = self.sql_to_statement(sql);
                self.sample_fallback_dataset = previous_dataset;
                self.explain_only = prior;
                let SqlStatement::Query(plan) = statement? else {
                    exn::bail!(SqlError::invalid_sql("Sample query must be a SELECT query"));
                };
                Ok(match call.explain {
                    Some(ExplainOptions { analyze, verbose }) => SqlStatement::Explain {
                        plan,
                        analyze,
                        verbose,
                    },
                    None => SqlStatement::Query(plan),
                })
            }
        }
    }
}

fn is_word(token: Option<&Token>, expected: &str) -> bool {
    matches!(token, Some(Token::Word(word))
        if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(expected))
}

pub(super) fn parse_call_sql(sql: &str) -> exn::Result<Option<SampleCall>, SqlError> {
    let starter = super::first_word(sql);
    if !starter.eq_ignore_ascii_case("CALL") && !starter.eq_ignore_ascii_case("EXPLAIN") {
        return Ok(None);
    }
    let tokens = Tokenizer::new(&GenericDialect {}, sql)
        .tokenize()
        .map_err(|e| SqlError::invalid_sql(format!("SQL parse error: {e}")))?;
    let significant = tokens
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect::<Vec<_>>();
    let mut tokens = significant.as_slice();
    let mut explain = None;
    if is_word(tokens.first(), "EXPLAIN") {
        tokens = &tokens[1..];
        let mut opts = ExplainOptions::default();
        let mut duplicate = false;
        loop {
            let flag = if is_word(tokens.first(), "ANALYZE") {
                &mut opts.analyze
            } else if is_word(tokens.first(), "VERBOSE") {
                &mut opts.verbose
            } else {
                break;
            };
            duplicate |= *flag;
            *flag = true;
            tokens = &tokens[1..];
        }
        if is_word(tokens.first(), "CALL") && duplicate {
            exn::bail!(SqlError::invalid_sql(
                "Duplicate EXPLAIN option before CALL"
            ));
        }
        explain = Some(opts);
    }
    if !is_word(tokens.first(), "CALL") {
        return Ok(None);
    }
    let tokens = tokens.strip_suffix(&[Token::SemiColon]).unwrap_or(tokens);
    let [_, Token::Word(procedure), Token::LParen, args @ .., Token::RParen] = tokens else {
        exn::bail!(SqlError::invalid_sql("Expected CALL procedure(...)"));
    };
    if procedure.quote_style.is_some() {
        exn::bail!(SqlError::invalid_sql(
            "Expected an unquoted sample procedure name"
        ));
    }
    let args = split_arguments(args)?;
    let call = match procedure.value.to_ascii_lowercase().as_str() {
        "dbgen" | "load_sample" => {
            if explain.is_some() {
                exn::bail!(SqlError::invalid_sql(
                    "EXPLAIN cannot be used with sample loads"
                ));
            }
            let (dataset, options) = if procedure.value.eq_ignore_ascii_case("dbgen") {
                ("tpch".to_owned(), args.as_slice())
            } else {
                let Some((dataset, options)) = args.split_first() else {
                    exn::bail!(SqlError::invalid_sql("LOAD_SAMPLE requires a dataset name"));
                };
                (literal_sample_name(dataset, "dataset")?, options)
            };
            SampleCall::Load(Box::new(parse_load_spec(dataset, options)?))
        }
        "tpch" | "sample_query" => {
            let (dataset, query) = match (
                procedure.value.eq_ignore_ascii_case("tpch"),
                args.as_slice(),
            ) {
                (true, [query]) => ("tpch".to_owned(), *query),
                (false, [dataset, query]) => (literal_sample_name(dataset, "dataset")?, *query),
                _ => exn::bail!(SqlError::invalid_sql(
                    "Expected CALL tpch(query_nr) or CALL sample_query('dataset', query_nr)"
                )),
            };
            let query_nr = number_token(query, "query_nr")?
                .parse::<i32>()
                .ok()
                .filter(|nr| *nr > 0)
                .ok_or_else(|| {
                    SqlError::invalid_sql("query_nr must be a positive 32-bit integer")
                })?;
            SampleCall::Query(SampleQueryCall {
                dataset,
                query_nr,
                explain,
            })
        }
        _ => exn::bail!(SqlError::invalid_sql("Unknown CALL procedure")),
    };
    Ok(Some(call))
}

fn split_arguments(tokens: &[Token]) -> exn::Result<Vec<&[Token]>, SqlError> {
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = Vec::new();
    let mut expected = Vec::new();
    let mut start = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => expected.push(Token::RParen),
            Token::LBracket => expected.push(Token::RBracket),
            Token::RParen | Token::RBracket => {
                if expected.pop().as_ref() != Some(token) {
                    exn::bail!(SqlError::invalid_sql("Unmatched sample argument delimiter"));
                }
            }
            Token::Comma if expected.is_empty() => {
                if index == start {
                    exn::bail!(SqlError::invalid_sql("Empty sample argument"));
                }
                args.push(&tokens[start..index]);
                start = index + 1;
            }
            Token::SemiColon => {
                exn::bail!(SqlError::invalid_sql("Expected a single CALL statement"))
            }
            _ => {}
        }
    }
    if !expected.is_empty() || start == tokens.len() {
        exn::bail!(SqlError::invalid_sql("Incomplete sample argument"));
    }
    args.push(&tokens[start..]);
    Ok(args)
}

fn literal_sample_name(tokens: &[Token], arg: &str) -> exn::Result<String, SqlError> {
    match tokens {
        [Token::SingleQuotedString(name)] => scan_component(name, arg),
        _ => exn::bail!(SqlError::invalid_sql(format!(
            "Expected a string literal for {arg}"
        ))),
    }
}

fn scan_component(value: &str, key: &str) -> exn::Result<String, SqlError> {
    if value.is_empty() || !identifier_component(value) {
        exn::bail!(SqlError::invalid_sql(format!("Invalid sample {key} name")));
    }
    Ok(value.to_ascii_lowercase())
}

fn identifier_component(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn number_token<'a>(tokens: &'a [Token], key: &str) -> exn::Result<&'a str, SqlError> {
    match tokens {
        [Token::Number(n, false)] | [Token::Plus, Token::Number(n, false)] => Ok(n),
        _ => exn::bail!(SqlError::invalid_sql(format!(
            "Expected a nonnegative numeric literal for {key}"
        ))),
    }
}

fn parse_scale_factor(raw: &str) -> exn::Result<f64, SqlError> {
    raw.parse::<f64>()
        .ok()
        .filter(|value| (0.0..=1000.0).contains(value))
        .map(|value| if value == 0.0 { 0.0 } else { value })
        .ok_or_else(|| {
            SqlError::invalid_sql("Sample scale factor must be finite and between 0 and 1000")
                .into()
        })
}

fn scale_factor_token(tokens: &[Token]) -> exn::Result<f64, SqlError> {
    // Accept signed zero, which has the same scale as zero.
    if let [Token::Minus, Token::Number(n, false)] = tokens {
        return parse_scale_factor(&format!("-{n}"));
    }
    parse_scale_factor(number_token(tokens, "sf")?)
}

fn parse_seed(raw: &str) -> exn::Result<u64, SqlError> {
    raw.parse::<u64>()
        .map_err(|_| SqlError::invalid_sql("Sample seed must be an unsigned 64-bit integer").into())
}

fn bool_token(tokens: &[Token], key: &str) -> exn::Result<bool, SqlError> {
    if tokens.len() == 1 {
        if is_word(tokens.first(), "TRUE") {
            return Ok(true);
        }
        if is_word(tokens.first(), "FALSE") {
            return Ok(false);
        }
    }
    exn::bail!(SqlError::invalid_sql(format!(
        "Expected TRUE or FALSE for {key}"
    )));
}

fn text_token<'a>(tokens: &'a [Token], key: &str) -> exn::Result<&'a str, SqlError> {
    match tokens {
        [Token::SingleQuotedString(text) | Token::DoubleQuotedString(text)] => Ok(text),
        [Token::Word(word)] => Ok(&word.value),
        _ => exn::bail!(SqlError::invalid_sql(format!(
            "Expected a name or string for {key}"
        ))),
    }
}

fn name_option(tokens: &[Token], key: &str, allow_empty: bool) -> exn::Result<String, SqlError> {
    let name = text_token(tokens, key)?;
    if (!allow_empty && name.is_empty()) || !identifier_component(name) {
        exn::bail!(SqlError::invalid_sql(format!("Invalid sample {key} name")));
    }
    Ok(name.to_owned())
}

fn qualifier_option(tokens: &[Token], key: &str) -> exn::Result<String, SqlError> {
    let mut name = name_option(tokens, key, false)?;
    if matches!(tokens, [Token::Word(word)] if word.quote_style.is_none()) {
        name.make_ascii_lowercase();
    }
    Ok(name)
}

fn parse_tables(mut tokens: &[Token]) -> exn::Result<Vec<String>, SqlError> {
    let mut tables = match tokens {
        [Token::SingleQuotedString(names)] => names
            .split(',')
            .map(|name| scan_component(name.trim(), "table"))
            .collect::<exn::Result<Vec<_>, _>>()?,
        _ => {
            if is_word(tokens.first(), "ARRAY") {
                tokens = &tokens[1..];
                if tokens.first() != Some(&Token::LBracket) {
                    exn::bail!(SqlError::invalid_sql("Expected an array of sample tables"));
                }
            }
            let args = match tokens {
                [Token::LParen, inner @ .., Token::RParen]
                | [Token::LBracket, inner @ .., Token::RBracket] => split_arguments(inner)?,
                _ => vec![tokens],
            };
            args.into_iter()
                .map(|arg| scan_component(text_token(arg, "table")?, "table"))
                .collect::<exn::Result<Vec<_>, _>>()?
        }
    };
    if tables.is_empty() {
        exn::bail!(SqlError::invalid_sql("Sample table list cannot be empty"));
    }
    let mut seen = HashSet::new();
    tables.retain(|table| seen.insert(table.clone()));
    Ok(tables)
}

fn canonical_option(key: &str) -> &str {
    match key {
        "scale_factor" => "sf",
        "temporary" => "temp",
        "table" => "tables",
        "database" => "catalog",
        _ => key,
    }
}

fn parse_load_spec(dataset: String, options: &[&[Token]]) -> exn::Result<SampleLoadSpec, SqlError> {
    let mut spec = SampleLoadSpec {
        dataset,
        scale_factor: None,
        seed: None,
        overwrite: false,
        if_not_exists: false,
        temporary: false,
        prefix: None,
        suffix: None,
        tables: None,
        format: None,
        location: None,
        catalog: None,
        schema: None,
    };
    let mut seen = HashSet::new();
    for (index, option) in options.iter().enumerate() {
        let (option_name, value) = match option {
            [Token::Word(name), Token::Eq | Token::RArrow, value @ ..]
                if name.quote_style.is_none() =>
            {
                (name.value.to_ascii_lowercase(), value)
            }
            _ if index == 0 => ("sf".to_owned(), *option),
            _ => exn::bail!(SqlError::invalid_sql(
                "Expected a sample load option in the form name = value"
            )),
        };
        let key = canonical_option(&option_name);
        if !seen.insert(key.to_owned()) {
            exn::bail!(SqlError::invalid_sql(format!(
                "Duplicate sample load option '{key}'"
            )));
        }
        match key {
            "sf" => spec.scale_factor = Some(scale_factor_token(value)?),
            "seed" => spec.seed = Some(parse_seed(number_token(value, key)?)?),
            "overwrite" => spec.overwrite = bool_token(value, key)?,
            "if_not_exists" => spec.if_not_exists = bool_token(value, key)?,
            "temp" => spec.temporary = bool_token(value, key)?,
            "prefix" => spec.prefix = Some(name_option(value, key, true)?),
            "suffix" => spec.suffix = Some(name_option(value, key, true)?),
            "tables" => spec.tables = Some(parse_tables(value)?),
            "format" => {
                let format = text_token(value, key)?;
                let format = if format.trim().eq_ignore_ascii_case("temp") {
                    SinkFormat::Memory
                } else {
                    SinkFormat::from_str_or_custom(format).map_err(SqlError::from)?
                };
                if matches!(format, SinkFormat::Csv | SinkFormat::Jsonl) {
                    exn::bail!(SqlError::invalid_sql("Unsupported sample load format"));
                }
                spec.format = Some(format);
            }
            "location" => match value {
                [Token::SingleQuotedString(location)] if !location.trim().is_empty() => {
                    spec.location = Some(location.clone());
                }
                _ => exn::bail!(SqlError::invalid_sql(
                    "LOCATION requires a nonempty string literal"
                )),
            },
            "catalog" => spec.catalog = Some(qualifier_option(value, key)?),
            "schema" => spec.schema = Some(qualifier_option(value, key)?),
            _ => exn::bail!(SqlError::invalid_sql(format!(
                "Unknown sample load option '{key}'"
            ))),
        }
    }
    if spec.overwrite && spec.if_not_exists {
        exn::bail!(SqlError::invalid_sql(
            "Sample load cannot combine overwrite and if_not_exists"
        ));
    }
    let uses_memory = spec.format == Some(SinkFormat::Memory);
    if uses_memory && seen.contains("temp") && !spec.temporary {
        exn::bail!(SqlError::invalid_sql(
            "TEMP = FALSE cannot be combined with a memory format"
        ));
    }
    if (spec.temporary || uses_memory) && spec.location.is_some() {
        exn::bail!(SqlError::invalid_sql(
            "A temporary sample load cannot specify a location"
        ));
    }
    if spec.temporary
        && spec
            .format
            .as_ref()
            .is_some_and(|format| *format != SinkFormat::Memory)
    {
        exn::bail!(SqlError::invalid_sql(
            "A temporary sample load cannot use a durable format"
        ));
    }
    Ok(spec)
}

pub(super) fn is_sample_table_function(name: &str) -> bool {
    matches!(
        name,
        "tpch" | "sample" | "tpch_queries" | "sample_datasets" | "sample_queries"
    )
}

fn sample_string_arg(arg: &ast::FunctionArg, key: &str) -> exn::Result<String, SqlError> {
    if let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(ast::Expr::Value(value))) = arg {
        if let ast::Value::SingleQuotedString(name) = &value.value {
            return scan_component(name, key);
        }
    }
    exn::bail!(SqlError::invalid_sql(format!(
        "Sample {key} requires a string literal"
    )));
}

fn scan_argument(arg: &ast::FunctionArg) -> exn::Result<(Option<&str>, &ast::Expr), SqlError> {
    match arg {
        ast::FunctionArg::Named {
            name,
            arg: ast::FunctionArgExpr::Expr(expr),
            operator: ast::FunctionArgOperator::Equals | ast::FunctionArgOperator::RightArrow,
        } if name.quote_style.is_none() => Ok((Some(&name.value), expr)),
        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(ast::Expr::BinaryOp {
            left,
            op: ast::BinaryOperator::Eq,
            right,
        })) => {
            if let ast::Expr::Identifier(name) = left.as_ref() {
                if name.quote_style.is_none() {
                    return Ok((Some(&name.value), right));
                }
            }
            exn::bail!(SqlError::invalid_sql(
                "Expected a sample scan option name before '='"
            ));
        }
        ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)) => Ok((None, expr)),
        _ => exn::bail!(SqlError::invalid_sql("Invalid sample scan argument")),
    }
}

fn scan_number_arg(expr: &ast::Expr, key: &str) -> exn::Result<String, SqlError> {
    let (expr, negative) = match expr {
        ast::Expr::UnaryOp {
            op: ast::UnaryOperator::Plus,
            expr,
        } => (expr.as_ref(), false),
        ast::Expr::UnaryOp {
            op: ast::UnaryOperator::Minus,
            expr,
        } => (expr.as_ref(), true),
        _ => (expr, false),
    };
    if let ast::Expr::Value(value) = expr {
        if let ast::Value::Number(n, false) = &value.value {
            return Ok(if negative { format!("-{n}") } else { n.clone() });
        }
    }
    exn::bail!(SqlError::invalid_sql(format!(
        "Expected a numeric literal for sample {key}"
    )));
}

pub(super) fn sample_scan_uri(
    func: &str,
    args: &[ast::FunctionArg],
) -> exn::Result<String, SqlError> {
    let (dataset, table, options) = match (func, args) {
        ("tpch_queries" | "sample_datasets" | "sample_queries", []) => {
            return Ok(format!("goose_scan://{func}?"));
        }
        ("sample_queries", [dataset]) => {
            let dataset = sample_string_arg(dataset, "dataset")?;
            return Ok(format!("goose_scan://sample_queries?dataset={dataset}"));
        }
        ("tpch", [table, options @ ..]) => ("tpch".to_owned(), table, options),
        ("sample", [dataset, table, options @ ..]) => {
            (sample_string_arg(dataset, "dataset")?, table, options)
        }
        _ => exn::bail!(SqlError::invalid_sql(format!(
            "Invalid arguments to {func}()"
        ))),
    };

    let table = sample_string_arg(table, "table")?;
    let mut uri = format!("goose_scan://sample?dataset={dataset}&table={table}");
    let mut positional = 0;
    let mut saw_named = false;
    let mut scale_factor = None;
    let mut seed = None;
    for arg in options {
        let (name, expr) = scan_argument(arg)?;
        let key = match name {
            Some(name) => {
                saw_named = true;
                name.to_ascii_lowercase()
            }
            None if saw_named => exn::bail!(SqlError::invalid_sql(
                "Positional sample scan arguments must precede named arguments"
            )),
            None => {
                let positional_key = match positional {
                    0 => "sf",
                    1 => "seed",
                    _ => exn::bail!(SqlError::invalid_sql(
                        "Too many positional sample arguments"
                    )),
                };
                positional += 1;
                positional_key.to_owned()
            }
        };
        let key = canonical_option(&key);
        match key {
            "sf" if scale_factor.is_none() => {
                scale_factor = Some(parse_scale_factor(&scan_number_arg(expr, key)?)?);
            }
            "seed" if seed.is_none() => seed = Some(parse_seed(&scan_number_arg(expr, key)?)?),
            "sf" | "seed" => exn::bail!(SqlError::invalid_sql(format!(
                "Duplicate sample scan option '{key}'"
            ))),
            _ => exn::bail!(SqlError::invalid_sql(format!(
                "Unknown sample scan option '{key}'"
            ))),
        }
    }
    if let Some(scale_factor) = scale_factor {
        write!(uri, "&sf={scale_factor}").expect("writing to a string cannot fail");
    }
    if let Some(seed) = seed {
        write!(uri, "&seed={seed}").expect("writing to a string cannot fail");
    }
    Ok(uri)
}

#[cfg(test)]
mod tests {
    use goose_ir::LogicalPlan;

    use super::*;
    use crate::mutates_temp_tables;
    use crate::sql_to_plan;
    use crate::validate_read_only_sql;
    use crate::validate_sql_syntax;
    use crate::SchemaProvider;

    struct SampleCatalog;

    impl SchemaProvider for SampleCatalog {
        fn table_schema(&self, name: &str) -> Option<Schema> {
            name.starts_with("goose_scan://")
                .then(|| Schema::new(vec![Field::new("sample_column", DataType::Int32, false)]))
        }

        fn sample_query(&self, dataset: &str, nr: i32) -> exn::Result<&'static str, SqlError> {
            match (dataset, nr) {
                ("tpch", 6) | ("telemetry", 1) => Ok("SELECT 7 AS sample_value"),
                _ => exn::bail!(SqlError::invalid_sql("Unknown sample query")),
            }
        }

        fn sample_dataset_tables(
            &self,
            dataset: &str,
        ) -> exn::Result<Option<&'static [&'static str]>, SqlError> {
            match dataset {
                "tpch" => Ok(Some(&["lineitem", "orders"])),
                "telemetry" => Ok(Some(&["events", "sessions", "users"])),
                _ => exn::bail!(SqlError::invalid_sql("Unknown sample dataset")),
            }
        }

        fn has_custom_format(&self, name: &str) -> bool {
            name == "sample_test"
        }
    }

    #[test]
    fn sample_load_parses_keyword_options_and_aliases() {
        let sql = "/* setup */ CaLl load_sample('Telemetry', .02, seed => 18446744073709551615,
            database = Demo, schema => Reporting, tables = ['events', 'users'],
            format = 'sample_test', location = '/data/samples',
            prefix = 'test_', suffix = '_v2', overwrite = TRUE);";
        validate_sql_syntax(sql).unwrap();
        let SqlStatement::LoadSample(spec) = sql_to_plan(sql, &SampleCatalog).unwrap() else {
            panic!("Expected a sample load");
        };
        assert_eq!(spec.dataset, "telemetry");
        assert_eq!(spec.scale_factor, Some(0.02));
        assert_eq!(spec.seed, Some(u64::MAX));
        assert_eq!(spec.catalog.as_deref(), Some("demo"));
        assert_eq!(spec.schema.as_deref(), Some("reporting"));
        assert_eq!(
            spec.tables.as_deref(),
            Some(&["events".to_owned(), "users".to_owned()][..])
        );
        assert_eq!(spec.format.unwrap().as_str(), "sample_test");
        assert_eq!(spec.location.as_deref(), Some("/data/samples"));
        assert_eq!(spec.prefix.as_deref(), Some("test_"));
        assert_eq!(spec.suffix.as_deref(), Some("_v2"));
        assert!(spec.overwrite);
        assert!(!spec.if_not_exists);
        assert!(!spec.temporary);
        assert!(!mutates_temp_tables(sql));

        let SqlStatement::LoadSample(spec) = sql_to_plan(
            r#"CALL dbgen(scale_factor = -0.0, table = 'orders', temporary => true,
                if_not_exists = true, catalog = "Demo", schema = 'Reporting')"#,
            &SampleCatalog,
        )
        .unwrap() else {
            panic!("Expected a sample load");
        };
        assert_eq!(spec.dataset, "tpch");
        assert_eq!(spec.scale_factor.map(f64::to_bits), Some(0.0_f64.to_bits()));
        assert_eq!(spec.catalog.as_deref(), Some("Demo"));
        assert_eq!(spec.schema.as_deref(), Some("Reporting"));
        assert_eq!(spec.tables.unwrap(), ["orders"]);
        assert!(spec.if_not_exists);
        assert!(spec.temporary);
        assert!(mutates_temp_tables("CALL dbgen(temp = true)"));
        assert!(mutates_temp_tables("CALL dbgen(format = 'temp')"));
        assert!(mutates_temp_tables("CALL dbgen(format => 'memory')"));
        assert!(mutates_temp_tables(
            "CALL dbgen(temp = true, format = 'memory')"
        ));
        assert!(!mutates_temp_tables(
            "CALL dbgen(temporary = false, format = 'temp')"
        ));
        assert!(!mutates_temp_tables("CALL dbgen()"));
    }

    #[test]
    fn sample_calls_enforce_syntax_and_read_only_routes() {
        for sql in [
            "CALL dbgen()",
            "CALL DBGEN(sf = 1000)",
            "CALL dbgen(temp = false, format = 'goose')",
            "CALL load_sample('unknown', sf = 0.25)",
        ] {
            assert!(validate_sql_syntax(sql).is_ok(), "{sql}");
            assert!(validate_read_only_sql(sql).is_err(), "{sql}");
        }
        for sql in [
            "CALL something_else(1)",
            "CALL dbgen(sf = -1)",
            "CALL dbgen(sf = 1001)",
            "CALL dbgen(sf = 1e1000)",
            "CALL dbgen(sf = NaN)",
            "CALL dbgen(seed = -1)",
            "CALL dbgen(seed = 18446744073709551616)",
            "CALL dbgen(overwrite = true, if_not_exists = true)",
            "CALL dbgen(temp = true, format = 'goose')",
            "CALL dbgen(temp = false, format = 'memory')",
            "CALL dbgen(format = 'temp', temporary = false)",
            "CALL dbgen(temp = true, location = 'test.goose')",
            "CALL dbgen(format = 'memory', location = 'test.goose')",
            "CALL dbgen(format = 'csv')",
            "CALL dbgen(0.01, scale_factor = 0.02)",
            "CALL dbgen(table = 'orders', tables = 'lineitem')",
            "CALL dbgen(catalog = t, database = t)",
            "CALL dbgen(sf = 0.01, trailing = true)",
            "CALL dbgen(sf = 0.01,)",
            "CALL dbgen(tables = ['lineitem', 'orders'))",
            "CALL dbgen(tables = [])",
            "CALL dbgen(); SELECT 1",
            "CALL dbgen() nonsense",
            "CALL tpch(0)",
            "CALL tpch(1.2)",
            "CALL load_sample('dataset?seed=3')",
            "EXPLAIN CALL dbgen()",
            "EXPLAIN ANALYZE CALL load_sample('market')",
            "EXPLAIN VERBOSE VERBOSE CALL tpch(6)",
        ] {
            assert!(validate_sql_syntax(sql).is_err(), "{sql}");
            assert!(validate_read_only_sql(sql).is_err(), "{sql}");
        }
        for sql in [
            "CALL load_sample('unknown')",
            "CALL dbgen(table = 'not_tpch')",
            "CALL dbgen(format = 'not_registered')",
            "CALL tpch(99)",
        ] {
            validate_sql_syntax(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert!(sql_to_plan(sql, &SampleCatalog).is_err(), "{sql}");
        }
        for sql in [
            "CALL tpch(6)",
            "CALL sample_query('Telemetry', 1)",
            "EXPLAIN VERBOSE ANALYZE CALL tpch(6)",
            "EXPLAIN ANALYZE VERBOSE CALL sample_query('telemetry', 1);",
        ] {
            validate_sql_syntax(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            validate_read_only_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            let plan =
                match sql_to_plan(sql, &SampleCatalog).unwrap_or_else(|e| panic!("{sql}: {e}")) {
                    SqlStatement::Query(plan) => {
                        assert!(sql.starts_with("CALL"));
                        plan
                    }
                    SqlStatement::Explain {
                        plan,
                        analyze: true,
                        verbose: true,
                    } => {
                        assert!(sql.starts_with("EXPLAIN"));
                        plan
                    }
                    _ => panic!("Expected a query or explain plan for {sql}"),
                };
            assert_eq!(plan.schema().field(0).name, "sample_value", "{sql}");
        }
    }

    #[test]
    fn sample_table_functions_create_canonical_scan_uris() {
        for (function, uri) in [
            ("tpch_queries()", "tpch_queries?"),
            ("sample_datasets()", "sample_datasets?"),
            ("sample_queries()", "sample_queries?"),
            ("sample_queries('Market')", "sample_queries?dataset=market"),
            ("tpch('Orders')", "sample?dataset=tpch&table=orders"),
            (
                "tpch('orders', 0.02, 42)",
                "sample?dataset=tpch&table=orders&sf=0.02&seed=42",
            ),
            (
                "tpch('orders', 0.02, seed => 42)",
                "sample?dataset=tpch&table=orders&sf=0.02&seed=42",
            ),
            (
                "tpch('lineitem', sf = 0.1, seed => 18446744073709551615)",
                "sample?dataset=tpch&table=lineitem&sf=0.1&seed=18446744073709551615",
            ),
            (
                "sample('telemetry', 'events', seed = 7, scale_factor => -0.0)",
                "sample?dataset=telemetry&table=events&sf=0&seed=7",
            ),
        ] {
            let sql = format!("SELECT * FROM {function}");
            let SqlStatement::Query(plan) =
                sql_to_plan(&sql, &SampleCatalog).unwrap_or_else(|e| panic!("{sql}: {e}"))
            else {
                panic!("Expected a query plan for {sql}");
            };
            assert!(
                plan.display_tree().contains(&format!("goose_scan://{uri}")),
                "{sql}: {plan:?}"
            );
        }
        for func in [
            "sample_datasets('telemetry')",
            "sample()",
            "sample('telemetry?/seed', 'users')",
            "tpch('orders', sf => -1)",
            "tpch('orders', sf = 1e1000)",
            "tpch('orders', 0.2, sf = 0.1)",
            "tpch('orders', sf => 0.2, scale_factor = 0.1)",
            "tpch('orders', seed => -1)",
            "tpch('orders', seed => 42, 0.02)",
            "sample('telemetry', 'events', seed = 7, 0.05)",
            "tpch('orders', seed := 1)",
            "tpch('orders', unknown => 1)",
        ] {
            let sql = format!("SELECT * FROM {func}");
            assert!(sql_to_plan(&sql, &SampleCatalog).is_err(), "{sql}");
        }
        let SqlStatement::Query(plan) = sql_to_plan(
            "SELECT sample_column FROM tpch('orders') AS s",
            &SampleCatalog,
        )
        .unwrap() else {
            panic!("Expected a projected query plan");
        };
        assert_eq!(plan.schema().field(0).name, "sample_column");
        assert!(matches!(plan, LogicalPlan::Project { .. }));
    }
}
