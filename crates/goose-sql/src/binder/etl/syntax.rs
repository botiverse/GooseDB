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

use goose_ir::Schema;
use goose_ir::SinkFormat;
use goose_ir::SinkOptions;
use goose_ir::SinkWriteMode;
use sqlparser::ast::Ident;
use sqlparser::ast::Query;
use sqlparser::ast::Statement;
use sqlparser::dialect::GenericDialect;
use sqlparser::tokenizer::Token;
use sqlparser::tokenizer::TokenWithSpan;
use sqlparser::tokenizer::Tokenizer;

use super::bind_column_defs;
use crate::binder::etl_options::find_matching_rparen;
use crate::binder::etl_options::infer_copy_format_from_target;
use crate::binder::etl_options::is_word_ci;
use crate::binder::etl_options::parse_partition_list_tokens;
use crate::binder::etl_options::scalar_option_token;
use crate::binder::etl_options::token_as_ident;
use crate::binder::etl_options::token_as_string_or_ident;
use crate::binder::etl_options::validate_goose_sink;
use crate::binder::etl_options::ColumnOverride;
use crate::binder::etl_options::ColumnSetting;
use crate::binder::etl_options::EtlOptionBuilder;
use crate::binder::guardrails::parse_one_statement;
use crate::binder::SqlBinder;
use crate::error::SqlError;

pub(in crate::binder) enum CustomEtl {
    Statement(Box<Statement>),
    Copy(Box<ParsedCopy>),
    CopyFrom(Box<ParsedCopyFrom>),
}

pub(super) enum CopySource {
    Query(Box<Query>),
    Table { name: String, folded: String },
}

pub(in crate::binder) struct ParsedCopy {
    pub(super) source: CopySource,
    pub(super) target_path: String,
    pub(super) options: EtlOptionBuilder,
    pub(super) explain: Option<(bool, bool)>,
}

pub(in crate::binder) struct ParsedCopyFrom {
    pub(super) name: String,
    pub(super) folded: String,
    pub(super) location: String,
    pub(super) format: SinkFormat,
    pub(super) options: BTreeMap<String, String>,
    pub(super) explain: Option<(bool, bool)>,
}

pub(super) enum CreateSource {
    Columns(Schema),
    Query(Box<Query>, Option<Schema>),
}

pub(in crate::binder) struct ParsedCreate {
    pub(in crate::binder) temporary: bool,
    pub(super) table_name: String,
    pub(super) source: CreateSource,
    pub(super) options: EtlOptionBuilder,
    pub(super) or_replace: bool,
    pub(super) if_not_exists: bool,
    pub(in crate::binder) explain: Option<(bool, bool)>,
}

impl SqlBinder<'_> {
    pub(in crate::binder) fn parse_custom_etl_sql(
        sql: &str,
    ) -> exn::Result<Option<CustomEtl>, SqlError> {
        let raw_tokens = tokenize_with_spans(sql)?;
        let sig = significant_tokens(&raw_tokens);
        if sig.is_empty() {
            return Ok(None);
        }

        if let [drop, temp, table, ..] = sig.as_slice() {
            if is_word_ci(&drop.token, "DROP")
                && is_word_ci(&temp.token, "TEMP")
                && is_word_ci(&table.token, "TABLE")
            {
                let start =
                    line_col_to_byte_offset(sql, temp.span.start.line, temp.span.start.column);
                let end = line_col_to_byte_offset(sql, temp.span.end.line, temp.span.end.column);
                let normalized = format!("{}TEMPORARY{}", &sql[..start], &sql[end..]);
                let parsed = parse_one_statement(&normalized)?;
                return Ok(Some(CustomEtl::Statement(Box::new(parsed))));
            }
        }

        let (is_explain, analyze, verbose, start_idx) = parse_explain_prefix(&sig);
        if !sig
            .get(start_idx)
            .is_some_and(|t| is_word_ci(&t.token, "COPY"))
        {
            return Ok(None);
        }

        let explain = is_explain.then_some((analyze, verbose));
        Ok(Some(parse_copy(sql, &sig[start_idx..], explain)?))
    }

    pub(in crate::binder) fn parse_ctas_fallback(
        sql: &str,
    ) -> exn::Result<Option<ParsedCreate>, SqlError> {
        let raw_tokens = tokenize_with_spans(sql)?;
        let sig = significant_tokens(&raw_tokens);
        if sig.is_empty() {
            return Ok(None);
        }

        let (is_explain, analyze, verbose, start_idx) = parse_explain_prefix(&sig);
        let tokens = &sig[start_idx..];
        if !tokens
            .first()
            .is_some_and(|t| is_word_ci(&t.token, "CREATE"))
        {
            return Ok(None);
        }

        let mut idx = 1usize;
        let mut or_replace = false;
        if tokens.get(idx).is_some_and(|t| is_word_ci(&t.token, "OR"))
            && tokens
                .get(idx + 1)
                .is_some_and(|t| is_word_ci(&t.token, "REPLACE"))
        {
            or_replace = true;
            idx += 2;
        }

        let temporary = tokens.get(idx).is_some_and(|token| {
            is_word_ci(&token.token, "TEMP") || is_word_ci(&token.token, "TEMPORARY")
        });
        idx += usize::from(temporary);
        let mut format_explicit = false;
        let mut format = SinkFormat::Parquet;
        if tokens
            .get(idx)
            .is_some_and(|t| is_word_ci(&t.token, "EXTERNAL"))
            && tokens
                .get(idx + 1)
                .is_some_and(|t| is_word_ci(&t.token, "TABLE"))
        {
            exn::bail!(SqlError::invalid_sql(
                "CREATE EXTERNAL TABLE is not supported; use ATTACH, CREATE VIEW, or read_<format>(...)"
            ));
        }
        if tokens
            .get(idx)
            .is_some_and(|t| is_word_ci(&t.token, "ICEBERG"))
        {
            format = SinkFormat::Iceberg;
            format_explicit = true;
            idx += 1;
        }
        if !tokens
            .get(idx)
            .is_some_and(|t| is_word_ci(&t.token, "TABLE"))
        {
            return Ok(None);
        }
        idx += 1;

        let mut if_not_exists = false;
        if tokens.get(idx).is_some_and(|t| is_word_ci(&t.token, "IF"))
            && tokens
                .get(idx + 1)
                .is_some_and(|t| is_word_ci(&t.token, "NOT"))
            && tokens
                .get(idx + 2)
                .is_some_and(|t| is_word_ci(&t.token, "EXISTS"))
        {
            if_not_exists = true;
            idx += 3;
        }

        let Ok((_, table_name)) = parse_compound_ident(tokens, &mut idx) else {
            return Ok(None);
        };
        if table_name.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "CREATE TABLE requires a non-empty table name"
            ));
        }

        // Optional column list `(<col> <type> [NOT NULL], ...)` for empty CREATE TABLE fallback.
        let mut empty_schema: Option<Schema> = None;
        let mut column_overrides = Vec::new();
        if tokens
            .get(idx)
            .is_some_and(|t| matches!(t.token, Token::LParen))
        {
            let close = find_matching_rparen(tokens, idx)
                .ok_or_else(|| SqlError::invalid_sql("Unmatched CREATE TABLE column list"))?;
            let columns = &tokens[idx + 1..close];
            let defs = strip_column_modifiers(columns, &mut column_overrides)?;
            let Statement::CreateTable(ct) =
                parse_one_statement(&format!("CREATE TABLE __goose_cols ({defs})"))?
            else {
                exn::bail!(SqlError::invalid_sql(
                    "Invalid CREATE TABLE column definitions"
                ));
            };
            if !ct.constraints.is_empty() {
                exn::bail!(SqlError::invalid_sql(
                    "CREATE TABLE with table constraints is not supported"
                ));
            }
            empty_schema = Some(Schema::new(bind_column_defs(&ct.columns)?));
            idx = close + 1;
        }

        let mut etl_opts = EtlOptionBuilder {
            column_overrides,
            format,
            format_explicit,
            write_mode: if or_replace {
                SinkWriteMode::Overwrite
            } else {
                SinkWriteMode::ErrorIfExists
            },
            location: None,
            partition_by: Vec::new(),
            options: SinkOptions::default(),
            unknown_options: BTreeMap::new(),
        };

        let clause_start = idx;
        let as_idx = parse_ctas_clauses(tokens, &mut idx, &mut etl_opts)?;
        if temporary {
            if !etl_opts.column_overrides.is_empty() {
                exn::bail!(SqlError::invalid_sql(
                    "TEMP tables do not support ENCODING/COMPRESSION"
                ));
            }
            if idx != clause_start || etl_opts.format_explicit {
                exn::bail!(SqlError::invalid_sql(
                    "TEMP tables do not support storage or partition options"
                ));
            }
            etl_opts.format = SinkFormat::Memory;
        } else if as_idx.is_none() && !etl_opts.format_explicit {
            etl_opts.format = SinkFormat::Iceberg;
        }
        let explain = is_explain.then_some((analyze, verbose));
        let Some(as_pos) = as_idx else {
            let Some(schema) = empty_schema else {
                return Ok(None);
            };
            if tokens[idx..]
                .iter()
                .any(|token| !matches!(token.token, Token::SemiColon))
            {
                exn::bail!(SqlError::invalid_sql("Expected exactly 1 SQL statement"));
            }
            if is_explain {
                exn::bail!(SqlError::invalid_sql(
                    "EXPLAIN is not supported for empty CREATE TABLE statements"
                ));
            }
            return Ok(Some(ParsedCreate {
                table_name,
                temporary,
                source: CreateSource::Columns(schema),
                options: etl_opts,
                or_replace,
                if_not_exists,
                explain,
            }));
        };
        let as_tok = tokens[as_pos];
        let query_start =
            line_col_to_byte_offset(sql, as_tok.span.end.line, as_tok.span.end.column);
        let query_sql = sql[query_start..].trim();
        if query_sql.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "CREATE TABLE ... AS requires a query"
            ));
        }
        let parsed_query = parse_one_statement(query_sql)?;
        let Statement::Query(q) = parsed_query else {
            exn::bail!(SqlError::invalid_sql(
                "CREATE TABLE ... AS expects a SELECT/VALUES query"
            ));
        };
        Ok(Some(ParsedCreate {
            table_name,
            temporary,
            source: CreateSource::Query(q, empty_schema),
            options: etl_opts,
            or_replace,
            if_not_exists,
            explain,
        }))
    }
}

/// Strip storage modifiers at column-definition depth, leaving type and constraint parsing to
/// sqlparser.
fn strip_column_modifiers(
    tokens: &[&TokenWithSpan],
    options: &mut Vec<ColumnOverride>,
) -> exn::Result<String, SqlError> {
    let mut sql = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut idx = 0usize;
    while idx < tokens.len() {
        let token = &tokens[idx].token;
        if depth == 0 && idx >= start + 2 {
            if let Token::Word(word) = token {
                if let Some(setting) = word
                    .quote_style
                    .is_none()
                    .then(|| ColumnSetting::parse(&word.value))
                    .flatten()
                {
                    let Some(Token::SingleQuotedString(value)) =
                        tokens.get(idx + 1).map(|t| &t.token)
                    else {
                        exn::bail!(SqlError::invalid_sql(
                            "Column ENCODING/COMPRESSION expects a quoted string"
                        ));
                    };
                    let Token::Word(name) = &tokens[start].token else {
                        exn::bail!(SqlError::invalid_sql("Expected column identifier"));
                    };
                    let column = Ident::with_quote(
                        '"',
                        if name.quote_style.is_none() {
                            name.value.to_ascii_lowercase()
                        } else {
                            name.value.clone()
                        },
                    );
                    if value.trim().is_empty() {
                        exn::bail!(SqlError::invalid_sql("Empty column write option"));
                    }
                    options.push(ColumnOverride {
                        column,
                        setting,
                        value: value.trim().to_ascii_lowercase(),
                    });
                    idx += 2;
                    continue;
                }
            }
        }
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => start = idx + 1,
            _ => (),
        }
        sql.push(token.to_string());
        idx += 1;
    }
    Ok(sql.join(" "))
}

fn parse_copy(
    sql: &str,
    tokens: &[&TokenWithSpan],
    explain: Option<(bool, bool)>,
) -> exn::Result<CustomEtl, SqlError> {
    // tokens[0] is COPY
    let mut idx = 1usize;
    if idx >= tokens.len() {
        exn::bail!(SqlError::invalid_sql("COPY statement is incomplete"));
    }

    let source = if matches!(tokens[idx].token, Token::LParen) {
        let (inner_sql, next_idx) = slice_paren_sql(
            sql,
            tokens,
            idx,
            "Unmatched '(' in COPY (<query>)",
            "Invalid subquery span in COPY statement",
        )?;
        let inner_sql = inner_sql.trim();
        if inner_sql.is_empty() {
            exn::bail!(SqlError::invalid_sql("COPY () requires a non-empty query"));
        }
        let stmt = parse_one_statement(inner_sql)?;
        let Statement::Query(q) = stmt else {
            exn::bail!(SqlError::invalid_sql(
                "COPY (<query>) expects a SELECT/VALUES query inside parentheses"
            ));
        };
        idx = next_idx;
        CopySource::Query(q)
    } else {
        // COPY <table_name> TO '<path>' ...
        let (name, folded) =
            parse_compound_ident(tokens, &mut idx).map_err(|(after_dot, tok)| {
                let tok = TokenErr(tok);
                if after_dot {
                    SqlError::invalid_sql(format!("Expected identifier after '.', got {tok}"))
                } else {
                    SqlError::invalid_sql(format!(
                        "Expected '(' or table name after COPY, got {tok}"
                    ))
                }
            })?;
        CopySource::Table { name, folded }
    };

    let from = tokens
        .get(idx)
        .is_some_and(|t| is_word_ci(&t.token, "FROM"));
    if !from && !tokens.get(idx).is_some_and(|t| is_word_ci(&t.token, "TO")) {
        exn::bail!(SqlError::invalid_sql(
            "Expected TO '<path>' or FROM '<path>' in COPY statement"
        ));
    }
    let (direction, role) = if from {
        ("FROM", "source")
    } else {
        ("TO", "target")
    };
    idx += 1;

    let location = match tokens.get(idx).map(|t| &t.token) {
        Some(Token::SingleQuotedString(s)) if !s.trim().is_empty() => s.clone(),
        Some(Token::SingleQuotedString(_)) => {
            exn::bail!(SqlError::invalid_sql(format!(
                "COPY {role} path cannot be empty"
            )));
        }
        Some(other) => {
            exn::bail!(SqlError::invalid_sql(format!(
                "Expected single-quoted {role} path after {direction}, got {other}"
            )));
        }
        None => {
            exn::bail!(SqlError::invalid_sql(format!(
                "Expected {role} path after COPY ... {direction}"
            )));
        }
    };
    idx += 1;

    if tokens
        .get(idx)
        .is_some_and(|t| is_word_ci(&t.token, "WITH"))
    {
        idx += 1;
    }

    let option_tokens = if tokens
        .get(idx)
        .is_some_and(|t| matches!(t.token, Token::LParen))
    {
        let close_idx = find_matching_rparen(tokens, idx)
            .ok_or_else(|| SqlError::invalid_sql("Unmatched '(' in COPY options list"))?;
        let options = &tokens[idx + 1..close_idx];
        idx = close_idx + 1;
        options
    } else {
        &[]
    };

    if tokens
        .get(idx)
        .is_some_and(|t| matches!(t.token, Token::SemiColon))
    {
        idx += 1;
    }
    if idx < tokens.len() {
        exn::bail!(SqlError::invalid_sql(format!(
            "Unexpected trailing token '{}' in COPY statement",
            tokens[idx].token
        )));
    }

    if from {
        let CopySource::Table { name, folded } = source else {
            exn::bail!(SqlError::invalid_sql(
                "COPY FROM requires a destination table"
            ));
        };
        let (format, options) = parse_copy_from_options(option_tokens)?;
        return Ok(CustomEtl::CopyFrom(Box::new(ParsedCopyFrom {
            name,
            folded,
            location,
            format,
            options,
            explain,
        })));
    }

    let mut etl_opts = EtlOptionBuilder {
        column_overrides: Vec::new(),
        format: infer_copy_format_from_target(&location),
        format_explicit: false,
        write_mode: SinkWriteMode::Overwrite,
        location: None,
        partition_by: Vec::new(),
        options: SinkOptions::default(),
        unknown_options: BTreeMap::new(),
    };
    etl_opts.apply_tokens(option_tokens, "COPY")?;
    etl_opts.finish_format_options("COPY")?;

    if etl_opts.format == SinkFormat::Memory {
        exn::bail!(SqlError::invalid_sql(
            "COPY requires a persistent output format. Use CREATE TEMP TABLE AS for memory"
        ));
    }
    if etl_opts.options.goose_table.is_some() && etl_opts.format != SinkFormat::Goose {
        exn::bail!(SqlError::invalid_sql(
            "COPY TABLE option requires FORMAT GOOSE"
        ));
    }
    validate_goose_sink(
        &etl_opts.format,
        &location,
        &etl_opts.partition_by,
        &etl_opts.options,
    )?;
    Ok(CustomEtl::Copy(Box::new(ParsedCopy {
        source,
        target_path: location,
        options: etl_opts,
        explain,
    })))
}

fn parse_copy_from_options(
    tokens: &[&TokenWithSpan],
) -> exn::Result<(SinkFormat, BTreeMap<String, String>), SqlError> {
    let mut options = BTreeMap::new();
    if !tokens.is_empty() {
        let len =
            tokens.len() - usize::from(matches!(tokens[tokens.len() - 1].token, Token::Comma));
        for pair in tokens[..len].split(|token| matches!(token.token, Token::Comma)) {
            let (key, value) = match pair {
                [key, equals, value] if matches!(equals.token, Token::Eq) => (key, value),
                [key, value] => (key, value),
                _ => exn::bail!(SqlError::invalid_sql(
                    "COPY FROM options require a name and a scalar value"
                )),
            };
            let name = token_as_ident(&key.token)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| SqlError::invalid_sql("Expected a COPY FROM option name"))?
                .to_ascii_lowercase();
            let value = scalar_option_token(&value.token, &name)?;
            if options.insert(name.clone(), value).is_some() {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Duplicate COPY FROM option '{name}'"
                )));
            }
        }
    }
    let format = options
        .remove("format")
        .ok_or_else(|| SqlError::invalid_sql("COPY FROM requires an explicit custom FORMAT"))?;
    let format = SinkFormat::from_str_or_custom(&format).map_err(SqlError::from)?;
    if format.custom_driver().is_none() {
        exn::bail!(SqlError::invalid_sql("COPY FROM requires a custom FORMAT"));
    }
    Ok((format, options))
}

fn parse_ctas_clauses(
    tokens: &[&TokenWithSpan],
    idx: &mut usize,
    etl_opts: &mut EtlOptionBuilder,
) -> exn::Result<Option<usize>, SqlError> {
    while *idx < tokens.len() {
        if matches!(tokens[*idx].token, Token::SemiColon) {
            return Ok(None);
        }
        if is_word_ci(&tokens[*idx].token, "AS") {
            let as_pos = *idx;
            return Ok(Some(as_pos));
        }
        if is_word_ci(&tokens[*idx].token, "LOCATION") {
            *idx += 1;
            match tokens.get(*idx).map(|t| &t.token) {
                Some(Token::SingleQuotedString(s)) => {
                    etl_opts.location = Some(s.clone());
                    *idx += 1;
                }
                other => {
                    exn::bail!(SqlError::invalid_sql(format!(
                        "Expected single-quoted path after LOCATION, got {other:?}"
                    )));
                }
            }
        } else if is_word_ci(&tokens[*idx].token, "USING") {
            *idx += 1;
            let val = tokens
                .get(*idx)
                .and_then(|t| token_as_string_or_ident(&t.token))
                .ok_or_else(|| SqlError::invalid_sql("Expected format after USING"))?;
            etl_opts.set_format(&val)?;
            *idx += 1;
        } else if is_word_ci(&tokens[*idx].token, "STORED")
            && tokens
                .get(*idx + 1)
                .is_some_and(|t| is_word_ci(&t.token, "AS"))
        {
            *idx += 2;
            let val = tokens
                .get(*idx)
                .and_then(|t| token_as_string_or_ident(&t.token))
                .ok_or_else(|| SqlError::invalid_sql("Expected format after STORED AS"))?;
            etl_opts.set_format(&val)?;
            *idx += 1;
        } else if (is_word_ci(&tokens[*idx].token, "PARTITION")
            || is_word_ci(&tokens[*idx].token, "PARTITIONED"))
            && tokens
                .get(*idx + 1)
                .is_some_and(|t| is_word_ci(&t.token, "BY"))
        {
            *idx += 2;
            *idx = parse_partition_list_tokens(tokens, *idx, &mut etl_opts.partition_by)?;
        } else if is_word_ci(&tokens[*idx].token, "OPTIONS")
            || is_word_ci(&tokens[*idx].token, "WITH")
            || is_word_ci(&tokens[*idx].token, "TBLPROPERTIES")
        {
            *idx += 1;
            if !tokens
                .get(*idx)
                .is_some_and(|t| matches!(t.token, Token::LParen))
            {
                exn::bail!(SqlError::invalid_sql(
                    "Expected '(' after OPTIONS/WITH in CREATE TABLE"
                ));
            }
            let close_idx = find_matching_rparen(tokens, *idx)
                .ok_or_else(|| SqlError::invalid_sql("Unmatched '(' in CREATE TABLE options"))?;
            etl_opts.apply_tokens(&tokens[*idx + 1..close_idx], "CREATE TABLE")?;
            *idx = close_idx + 1;
        } else {
            exn::bail!(SqlError::invalid_sql(format!(
                "Unexpected token '{}' in CREATE TABLE header",
                tokens[*idx].token
            )));
        }
    }
    Ok(None)
}

fn tokenize_with_spans(sql: &str) -> exn::Result<Vec<TokenWithSpan>, SqlError> {
    Tokenizer::new(&GenericDialect {}, sql)
        .tokenize_with_location()
        .map_err(|e| exn::Exn::new(SqlError::invalid_sql(format!("SQL tokenize error: {e}"))))
}

fn significant_tokens(raw_tokens: &[TokenWithSpan]) -> Vec<&TokenWithSpan> {
    raw_tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .collect()
}

fn parse_compound_ident<'a>(
    tokens: &[&'a TokenWithSpan],
    idx: &mut usize,
) -> std::result::Result<(String, String), (bool, Option<&'a Token>)> {
    let token = tokens.get(*idx).map(|t| &t.token);
    let Some(Token::Word(first)) = token else {
        return Err((false, token));
    };
    let mut word = first;
    let mut name = String::new();
    let mut folded = String::new();
    loop {
        name.push_str(&word.value);
        let start = folded.len();
        folded.push_str(&word.value);
        if word.quote_style.is_none() {
            folded[start..].make_ascii_lowercase();
        }
        *idx += 1;
        if *idx + 1 >= tokens.len() || !matches!(tokens[*idx].token, Token::Period) {
            break;
        }
        *idx += 1;
        let Token::Word(part) = &tokens[*idx].token else {
            return Err((true, Some(&tokens[*idx].token)));
        };
        word = part;
        name.push('.');
        folded.push('.');
    }
    Ok((name, folded))
}

// `parse_compound_ident` returns `(bool, Option<&Token>)` above; wrap Display cleanly in
// `parse_copy`.
impl std::fmt::Display for TokenErr<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(t) => write!(f, "{t}"),
            None => write!(f, "<eof>"),
        }
    }
}

struct TokenErr<'a>(Option<&'a Token>);

fn slice_paren_sql<'a>(
    sql: &'a str,
    tokens: &[&TokenWithSpan],
    open_idx: usize,
    unmatched_msg: &str,
    span_msg: &str,
) -> exn::Result<(&'a str, usize), SqlError> {
    let close_idx = find_matching_rparen(tokens, open_idx)
        .ok_or_else(|| SqlError::invalid_sql(unmatched_msg))?;
    let open_tok = tokens[open_idx];
    let close_tok = tokens[close_idx];
    let start_byte = line_col_to_byte_offset(sql, open_tok.span.end.line, open_tok.span.end.column);
    let end_byte =
        line_col_to_byte_offset(sql, close_tok.span.start.line, close_tok.span.start.column);
    if start_byte > end_byte || end_byte > sql.len() {
        exn::bail!(SqlError::invalid_sql(span_msg));
    }
    Ok((sql[start_byte..end_byte].trim(), close_idx + 1))
}

fn parse_explain_prefix(sig: &[&TokenWithSpan]) -> (bool, bool, bool, usize) {
    if !sig.first().is_some_and(|t| is_word_ci(&t.token, "EXPLAIN")) {
        return (false, false, false, 0);
    }
    let mut idx = 1usize;
    let mut analyze = false;
    let mut verbose = false;
    while let Some(tok) = sig.get(idx) {
        if is_word_ci(&tok.token, "ANALYZE") {
            analyze = true;
            idx += 1;
        } else if is_word_ci(&tok.token, "VERBOSE") {
            verbose = true;
            idx += 1;
        } else {
            break;
        }
    }
    (true, analyze, verbose, idx)
}

/// Converts sqlparser's 1-based `(line, column)` (char-based) into a UTF-8 byte offset into `sql`.
fn line_col_to_byte_offset(sql: &str, target_line: u64, target_col: u64) -> usize {
    let mut line: u64 = 1;
    let mut col: u64 = 1;
    for (byte_idx, ch) in sql.char_indices() {
        if line == target_line && col == target_col {
            return byte_idx;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    sql.len()
}
