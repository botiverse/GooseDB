// Copyright 2026 Brisk Developers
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

use goose_ir::Field;
use goose_ir::ParquetEncoderProfile;
use goose_ir::Schema;
use goose_ir::SinkFormat;
use goose_ir::SinkOptions;
use goose_ir::SinkWriteMode;
use sqlparser::ast::CreateTable;
use sqlparser::ast::CreateTableOptions;
use sqlparser::ast::Expr as SqlExpr;
use sqlparser::ast::SqlOption;
use sqlparser::ast::Value;
use sqlparser::ast::{self};
use sqlparser::tokenizer::Token;
use sqlparser::tokenizer::TokenWithSpan;

use super::expr::object_name_str;
use super::scope::IdentRef;
use crate::error::SqlError;

pub(super) fn apply_create_table_clauses(
    ct: &CreateTable,
    etl_opts: &mut EtlOptionBuilder,
) -> exn::Result<(), SqlError> {
    if let Some(hf) = &ct.hive_formats {
        if let Some(ast::HiveIOFormat::FileFormat { format: ff }) = &hf.storage {
            etl_opts.apply_scalar("format", &ff.to_string(), "CREATE TABLE")?;
        }
    }

    if let Some(part_expr) = &ct.partition_by {
        extract_partition_expr_cols(part_expr, &mut etl_opts.partition_by)?;
    }

    let sql_opts: &[SqlOption] = match &ct.table_options {
        CreateTableOptions::None => &[],
        CreateTableOptions::With(v)
        | CreateTableOptions::Options(v)
        | CreateTableOptions::Plain(v)
        | CreateTableOptions::TableProperties(v) => v.as_slice(),
    };

    for opt in sql_opts {
        match opt {
            SqlOption::Ident(key) if object_name_str(key).eq_ignore_ascii_case("overwrite") => {
                etl_opts.apply_scalar("overwrite", "true", "CREATE TABLE")?;
            }
            SqlOption::KeyValue { key, value } => {
                let k = match key.0.as_slice() {
                    [part] => part
                        .as_ident()
                        .map(|id| id.value.clone())
                        .unwrap_or_else(|| key.to_string()),
                    [prefix, column] => match (prefix.as_ident(), column.as_ident()) {
                        (Some(prefix), Some(_)) => format!("{}.{}", prefix.value, column),
                        _ => key.to_string(),
                    },
                    _ => key.to_string(),
                };
                etl_opts.apply_sql_option(&k, value)?;
            }
            SqlOption::NamedParenthesizedList(npl) => {
                let k = npl.key.value.to_ascii_lowercase();
                if k == "partition_by" || k == "partition" {
                    if let Some(first) = &npl.name {
                        etl_opts.partition_by.push(first.clone());
                    }
                    for v in &npl.values {
                        etl_opts.partition_by.push(v.clone());
                    }
                } else {
                    exn::bail!(SqlError::invalid_sql(format!(
                        "Unsupported CREATE TABLE option '{k}'"
                    )));
                }
            }
            other => {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Unsupported CREATE TABLE option: {other}"
                )));
            }
        }
    }
    etl_opts.finish_format_options("CREATE TABLE")
}

pub(super) fn is_word_ci(tok: &Token, expected: &str) -> bool {
    matches!(tok, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(expected))
}

pub(super) fn token_as_ident(tok: &Token) -> Option<String> {
    match tok {
        Token::Word(w) => Some(w.value.clone()),
        _ => None,
    }
}

pub(super) fn token_as_string_or_ident(tok: &Token) -> Option<String> {
    match tok {
        Token::SingleQuotedString(s) | Token::DoubleQuotedString(s) => Some(s.clone()),
        Token::Word(w) => Some(w.value.clone()),
        _ => None,
    }
}

fn partition_identifier(token: &Token) -> Option<ast::Ident> {
    match token {
        Token::Word(word) => Some(match word.quote_style {
            Some(quote) => ast::Ident::with_quote(quote, &word.value),
            None => ast::Ident::new(&word.value),
        }),
        Token::SingleQuotedString(value) => Some(ast::Ident::new(value)),
        Token::DoubleQuotedString(value) => Some(ast::Ident::with_quote('"', value)),
        _ => None,
    }
}

pub(super) fn parse_partition_list_tokens(
    tokens: &[&TokenWithSpan],
    mut idx: usize,
    out: &mut Vec<ast::Ident>,
) -> exn::Result<usize, SqlError> {
    if tokens
        .get(idx)
        .is_some_and(|t| matches!(t.token, Token::LParen))
    {
        let close_idx = find_matching_rparen(tokens, idx)
            .ok_or_else(|| SqlError::invalid_sql("Unmatched '(' in PARTITION_BY list"))?;
        let inner = &tokens[idx + 1..close_idx];
        let mut i = 0usize;
        while i < inner.len() {
            let col_name = partition_identifier(&inner[i].token).ok_or_else(|| {
                SqlError::invalid_sql(format!(
                    "Expected column name in PARTITION_BY list, got '{}'",
                    inner[i].token
                ))
            })?;
            out.push(col_name);
            i += 1;
            if i < inner.len() {
                if matches!(inner[i].token, Token::Comma) {
                    i += 1;
                } else {
                    return Err(exn::Exn::new(SqlError::invalid_sql(format!(
                        "Expected ',' in PARTITION_BY list, got '{}'",
                        inner[i].token
                    ))));
                }
            }
        }
        return Ok(close_idx + 1);
    }

    match tokens.get(idx).map(|t| &t.token) {
        Some(Token::SingleQuotedString(s)) => {
            for part in s.split(',') {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    out.push(ast::Ident::new(trimmed));
                }
            }
            idx += 1;
            Ok(idx)
        }
        other => {
            let name = other.and_then(partition_identifier).ok_or_else(|| {
                SqlError::invalid_sql(format!(
                    "Expected column name or (col1, col2) for PARTITION_BY, got {other:?}"
                ))
            })?;
            out.push(name);
            Ok(idx + 1)
        }
    }
}

pub(super) fn validate_goose_sink(
    format: &SinkFormat,
    target: &str,
    partitions: &[ast::Ident],
    _options: &SinkOptions,
) -> exn::Result<(), SqlError> {
    if *format == SinkFormat::Memory {
        exn::bail!(SqlError::invalid_sql(
            "Use CREATE TEMP TABLE for in-memory tables"
        ));
    }
    if *format == SinkFormat::Goose {
        if !partitions.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "PARTITIONED BY is unsupported for Goose tables"
            ));
        }
    } else if infer_copy_format_from_target(target) == SinkFormat::Goose {
        exn::bail!(SqlError::invalid_sql(
            "A .goose target requires FORMAT GOOSE. Specify a different LOCATION for other formats"
        ));
    }
    Ok(())
}

pub(super) fn infer_copy_format_from_target(target_path: &str) -> SinkFormat {
    let clean = target_path
        .trim()
        .trim_end_matches('/')
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let ext = clean.rsplit('.').next().unwrap_or("");
    if ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("ndjson") {
        SinkFormat::Jsonl
    } else if ext.eq_ignore_ascii_case("goose") || ext.eq_ignore_ascii_case("brisk") {
        SinkFormat::Goose
    } else if ext.eq_ignore_ascii_case("csv") {
        SinkFormat::Csv
    } else {
        SinkFormat::Parquet
    }
}

#[derive(Clone, Copy)]
pub(super) enum ColumnSetting {
    Encoding,
    Compression,
}

impl ColumnSetting {
    pub(super) fn parse(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("encoding") {
            Some(Self::Encoding)
        } else if name.eq_ignore_ascii_case("compression") {
            Some(Self::Compression)
        } else {
            None
        }
    }
}

pub(super) struct ColumnOverride {
    pub(super) column: ast::Ident,
    pub(super) setting: ColumnSetting,
    pub(super) value: String,
}

pub(super) struct EtlOptionBuilder {
    pub(super) column_overrides: Vec<ColumnOverride>,
    pub(super) format: SinkFormat,
    pub(super) format_explicit: bool,
    pub(super) write_mode: SinkWriteMode,
    pub(super) location: Option<String>,
    pub(super) partition_by: Vec<ast::Ident>,
    pub(super) options: SinkOptions,
    pub(super) unknown_options: BTreeMap<String, String>,
}

fn parse_positive_u64_str(raw: &str, opt_name: &str) -> exn::Result<u64, SqlError> {
    let val = raw.trim().parse::<u64>().map_err(|e| {
        SqlError::invalid_sql(format!(
            "Invalid integer for option '{opt_name}': '{raw}' ({e})"
        ))
    })?;
    if val == 0 {
        exn::bail!(SqlError::invalid_sql(format!(
            "Option '{opt_name}' must be > 0"
        )));
    }
    Ok(val)
}

impl EtlOptionBuilder {
    pub(super) fn set_format(&mut self, format: &str) -> exn::Result<(), SqlError> {
        self.format = SinkFormat::from_str_or_custom(format).map_err(SqlError::from)?;
        self.format_explicit = true;
        Ok(())
    }

    /// Unified ETL option dispatcher shared across `COPY`, `CREATE TABLE AS`, and token-fallback
    /// statements so all sink option names, aliases, and bounds stay strictly in sync.
    fn apply_scalar(&mut self, key: &str, raw: &str, ctx_name: &str) -> exn::Result<(), SqlError> {
        if let Some((prefix, column)) = key.split_once('.') {
            if let Some(setting) = ColumnSetting::parse(prefix) {
                let ident = if let Some(quoted) = column.strip_prefix('"') {
                    let inner = quoted.strip_suffix('"').ok_or_else(|| {
                        SqlError::invalid_sql("Unclosed quoted column option name")
                    })?;
                    let value = inner.replace("\"\"", "\"");
                    if value.replace('"', "\"\"") != inner {
                        exn::bail!(SqlError::invalid_sql("Invalid quoted column option name"));
                    }
                    ast::Ident::with_quote('"', value)
                } else {
                    ast::Ident::new(column)
                };
                if ident.value.is_empty() || raw.trim().is_empty() {
                    exn::bail!(SqlError::invalid_sql(
                        "Column option name and value must be nonempty"
                    ));
                }
                self.column_overrides.push(ColumnOverride {
                    column: ident,
                    setting,
                    value: raw.trim().to_ascii_lowercase(),
                });
                return Ok(());
            }
        }
        let folded = key.to_ascii_lowercase();
        match folded.as_str() {
            "" => exn::bail!(SqlError::invalid_sql(format!(
                "Empty {ctx_name} option name"
            ))),
            "format" => self.set_format(raw)?,
            "table" if ctx_name == "COPY" => {
                if raw.trim().is_empty() {
                    exn::bail!(SqlError::invalid_sql("COPY TABLE requires a nonempty name"));
                }
                self.options.goose_table = Some(raw.to_owned());
            }
            "profile" | "encoder_profile" => {
                self.options.profile =
                    ParquetEncoderProfile::from_str_name(raw).map_err(SqlError::from)?;
            }
            "mode" | "write_mode" => {
                self.write_mode = SinkWriteMode::from_str_name(raw).map_err(SqlError::from)?;
            }
            "overwrite" => {
                self.write_mode = match raw.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" => SinkWriteMode::Overwrite,
                    "false" | "0" => SinkWriteMode::ErrorIfExists,
                    _ => exn::bail!(SqlError::invalid_sql("OVERWRITE expects true or false")),
                };
            }
            "location" | "path" => {
                self.location = Some(raw.to_string());
            }
            "target_row_group_bytes" | "target_stripe_bytes" => {
                self.options.target_row_group_bytes = Some(parse_positive_u64_str(raw, key)?);
            }
            "target_column_chunk_bytes" => {
                self.options.target_column_chunk_bytes =
                    Some(parse_positive_u64_str(raw, "target_column_chunk_bytes")?);
            }
            "max_file_bytes" | "max_file_size_bytes" => {
                self.options.max_file_size_bytes = Some(parse_positive_u64_str(raw, key)?);
            }
            "row_group_rows" | "stripe_rows" => {
                self.options.row_group_rows = Some(
                    usize::try_from(parse_positive_u64_str(raw, key)?).map_err(|_| {
                        SqlError::invalid_sql(format!(
                            "Option '{key}' exceeds addressable row count"
                        ))
                    })?,
                );
            }
            "encoding" => {
                exn::bail!(SqlError::invalid_sql("Table-level 'encoding' is not supported; specify ENCODING per column in CREATE TABLE or via 'encoding.<column>'"));
            }
            "compression" => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    exn::bail!(SqlError::invalid_sql(
                        "Option 'compression' cannot be empty"
                    ));
                }
                self.options.compression = Some(trimmed.to_ascii_lowercase());
            }
            "format_version" | "iceberg_format_version" | "iceberg_version" => {
                let v = parse_positive_u64_str(raw, key)?;
                if v != 2 && v != 3 {
                    return Err(exn::Exn::new(SqlError::invalid_sql(format!(
                        "Unsupported Iceberg format_version '{v}'; expected 2 or 3"
                    ))));
                }
                self.options.format_version = Some(v as u8);
            }
            other => {
                if self
                    .unknown_options
                    .insert(other.to_owned(), raw.to_owned())
                    .is_some()
                {
                    exn::bail!(SqlError::invalid_sql(format!(
                        "Duplicate {ctx_name} option '{other}'"
                    )));
                }
            }
        }
        Ok(())
    }

    pub(super) fn resolve_columns(&mut self, schema: &Schema) -> exn::Result<(), SqlError> {
        if !self.column_overrides.is_empty()
            && matches!(
                self.format,
                SinkFormat::Csv | SinkFormat::Jsonl | SinkFormat::Memory
            )
        {
            exn::bail!(SqlError::invalid_sql(format!(
                "{} does not support column ENCODING/COMPRESSION",
                self.format
            )));
        }
        for entry in self.column_overrides.drain(..) {
            let name = IdentRef::from(&entry.column);
            let mut matches = schema
                .fields
                .iter()
                .filter(|field| name.matches(&field.name));
            let field = matches.next().ok_or_else(|| {
                SqlError::invalid_sql(format!("Unknown column '{}' in write options", name.value))
            })?;
            if matches.next().is_some() {
                exn::bail!(SqlError::ambiguous_column(format!(
                    "Ambiguous column '{}' in write options",
                    name.value
                )));
            }
            let opts = self
                .options
                .column_options
                .entry(field.name.clone())
                .or_default();
            let slot = match entry.setting {
                ColumnSetting::Encoding => &mut opts.encoding,
                ColumnSetting::Compression => &mut opts.compression,
            };
            if slot.replace(entry.value).is_some() {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Duplicate column write option for '{}'",
                    field.name
                )));
            }
        }
        Ok(())
    }

    pub(super) fn finish_format_options(&mut self, context: &str) -> exn::Result<(), SqlError> {
        if self.format.custom_driver().is_some() {
            self.options.format_options = std::mem::take(&mut self.unknown_options);
        } else if let Some((name, _)) = self.unknown_options.first_key_value() {
            exn::bail!(SqlError::invalid_sql(format!(
                "Unsupported {context} option '{name}'"
            )));
        }
        self.options
            .validate_format_options(&self.format)
            .map_err(SqlError::from)?;
        Ok(())
    }

    pub(super) fn apply_tokens(
        &mut self,
        tokens: &[&TokenWithSpan],
        ctx_name: &str,
    ) -> exn::Result<(), SqlError> {
        let mut idx = 0usize;
        while idx < tokens.len() {
            let mut key = token_as_string_or_ident(&tokens[idx].token).ok_or_else(|| {
                SqlError::invalid_sql(format!(
                    "Expected option name in {ctx_name} options, got '{}'",
                    tokens[idx].token
                ))
            })?;
            idx += 1;
            if tokens
                .get(idx)
                .is_some_and(|token| token.token == Token::Period)
            {
                let Some(Token::Word(word)) = tokens.get(idx + 1).map(|token| &token.token) else {
                    exn::bail!(SqlError::invalid_sql(
                        "Missing column after dotted option prefix"
                    ));
                };
                key = format!("{key}.{word}");
                idx += 2;
            }
            if !key.contains('.') {
                key.make_ascii_lowercase();
            }

            if key == "overwrite"
                && tokens
                    .get(idx)
                    .is_none_or(|token| matches!(token.token, Token::Comma))
            {
                self.apply_scalar(&key, "true", ctx_name)?;
                idx += usize::from(idx < tokens.len());
                continue;
            }
            if key == "partition" && tokens.get(idx).is_some_and(|t| is_word_ci(&t.token, "BY")) {
                key = "partition_by".to_string();
                idx += 1;
            }
            if tokens
                .get(idx)
                .is_some_and(|t| matches!(t.token, Token::Eq))
            {
                idx += 1;
            }
            if idx >= tokens.len() {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Missing value for {ctx_name} option '{key}'"
                )));
            }

            if key == "partition_by" || key == "partition" {
                idx = parse_partition_list_tokens(tokens, idx, &mut self.partition_by)?;
            } else {
                let raw = scalar_option_token(&tokens[idx].token, &key)?;
                self.apply_scalar(&key, &raw, ctx_name)?;
                idx += 1;
            }

            if idx < tokens.len() {
                if matches!(tokens[idx].token, Token::Comma) {
                    idx += 1;
                } else {
                    return Err(exn::Exn::new(SqlError::invalid_sql(format!(
                        "Expected ',' between {ctx_name} options, got '{}'",
                        tokens[idx].token
                    ))));
                }
            }
        }
        Ok(())
    }

    fn apply_sql_option(&mut self, key: &str, value: &SqlExpr) -> exn::Result<(), SqlError> {
        if key.eq_ignore_ascii_case("partition_by") || key.eq_ignore_ascii_case("partition") {
            extract_partition_expr_cols(value, &mut self.partition_by)
        } else {
            let raw = sql_expr_to_string_val(value)?;
            self.apply_scalar(key, &raw, "CREATE TABLE")
        }
    }
}

pub(super) fn scalar_option_token(token: &Token, key: &str) -> exn::Result<String, SqlError> {
    match token {
        Token::Number(s, _) => Ok(s.clone()),
        other => token_as_string_or_ident(other).ok_or_else(|| {
            SqlError::invalid_sql(format!(
                "Option '{key}' expects a literal or identifier, got '{other}'"
            ))
            .into()
        }),
    }
}

fn sql_expr_to_string_val(expr: &SqlExpr) -> exn::Result<String, SqlError> {
    match expr {
        SqlExpr::Value(v) => match &v.value {
            Value::SingleQuotedString(s)
            | Value::DoubleQuotedString(s)
            | Value::EscapedStringLiteral(s) => Ok(s.clone()),
            Value::Number(n, _) => Ok(n.clone()),
            Value::Boolean(value) => Ok(value.to_string()),
            other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
                "Expected string literal in option, got {other}"
            )))),
        },
        SqlExpr::Identifier(id) => Ok(id.value.clone()),
        other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
            "Expected literal or identifier in option, got {other}"
        )))),
    }
}

fn extract_partition_expr_cols(
    expr: &SqlExpr,
    out: &mut Vec<ast::Ident>,
) -> exn::Result<(), SqlError> {
    match expr {
        SqlExpr::Identifier(id) => out.push(id.clone()),
        SqlExpr::Nested(inner) => extract_partition_expr_cols(inner, out)?,
        SqlExpr::Tuple(elems) => {
            for e in elems {
                extract_partition_expr_cols(e, out)?;
            }
        }
        SqlExpr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => {
                for p in s.split(',') {
                    let trimmed = p.trim();
                    if !trimmed.is_empty() {
                        out.push(ast::Ident::new(trimmed));
                    }
                }
            }
            other => {
                return Err(exn::Exn::new(SqlError::invalid_sql(format!(
                    "Unsupported PARTITION BY value '{other}'; expected column name(s)"
                ))))
            }
        },
        other => {
            return Err(exn::Exn::new(SqlError::invalid_sql(format!(
                "Unsupported PARTITION BY expression '{other}'; expected column name(s)"
            ))))
        }
    }
    Ok(())
}

pub(super) fn resolve_partition_col<'s>(
    name: IdentRef<'_>,
    fields: &'s [Field],
) -> exn::Result<Option<&'s Field>, SqlError> {
    let mut matches = fields.iter().filter(|field| name.matches(&field.name));
    let matched = matches.next();
    if matches.next().is_some() {
        exn::bail!(SqlError::ambiguous_column(format!(
            "Ambiguous PARTITION_BY column '{}'",
            name.value
        )));
    }
    Ok(matched)
}

pub(super) fn normalize_partition_cols<'a>(
    raw: impl IntoIterator<Item = IdentRef<'a>>,
    schema: &Schema,
) -> exn::Result<Vec<String>, SqlError> {
    let mut out = Vec::new();
    for name in raw {
        let matched = resolve_partition_col(name, &schema.fields)?.ok_or_else(|| {
            let avail: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
            SqlError::invalid_sql(format!(
                "PARTITION_BY column '{}' not found in query output schema [{}]",
                name.value,
                avail.join(", ")
            ))
        })?;
        if !out.contains(&matched.name) {
            out.push(matched.name.clone());
        }
    }
    Ok(out)
}

pub(super) fn find_matching_rparen(tokens: &[&TokenWithSpan], open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, tok) in tokens.iter().enumerate().skip(open_idx) {
        match tok.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}
