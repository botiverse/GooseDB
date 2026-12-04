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

use sqlparser::dialect::GenericDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::Token;
use sqlparser::tokenizer::TokenWithSpan;
use sqlparser::tokenizer::Tokenizer;

use crate::error::SqlError;

fn tokens(sql: &str) -> exn::Result<Vec<TokenWithSpan>, SqlError> {
    Tokenizer::new(&GenericDialect {}, sql)
        .tokenize_with_location()
        .map_err(|e| SqlError::invalid_sql(e.to_string()).into())
}

fn positional_index(token: &Token) -> exn::Result<Option<usize>, SqlError> {
    if let Token::Placeholder(s) = token {
        if let Some(digits) = s.strip_prefix('$') {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                let index = digits.parse::<usize>().map_err(|_| {
                    SqlError::invalid_sql("Positional parameter index is out of range")
                })?;
                if index == 0 {
                    exn::bail!(SqlError::invalid_sql("Positional parameters start at $1"));
                }
                return Ok(Some(index));
            }
        }
    }
    Ok(None)
}

/// Returns the highest positional parameter index outside quoted text and comments.
pub fn max_positional_parameter(sql: &str) -> exn::Result<usize, SqlError> {
    let mut max = 0;
    for t in tokens(sql)? {
        if let Some(index) = positional_index(&t.token)? {
            max = max.max(index);
        }
    }
    Ok(max)
}

/// Replaces positional parameters with trusted SQL literals, preserving the rest of the SQL.
pub fn bind_positional_literals(
    sql: &str,
    mut literal: impl FnMut(usize) -> exn::Result<String, SqlError>,
) -> exn::Result<String, SqlError> {
    rewrite_literals(sql, |t, _| match positional_index(&t.token)? {
        Some(index) => {
            let Token::Placeholder(s) = &t.token else {
                unreachable!()
            };
            Ok(Some((&s[1..], literal(index)?)))
        }
        None => Ok(None),
    })
}

/// Replaces named tokens using the same lexer as the binder. Preserve the original
/// bytes outside replacements, including quoted identifiers and comments.
pub fn bind_named_literals(
    sql: &str,
    mut literal: impl FnMut(&str) -> exn::Result<String, SqlError>,
) -> exn::Result<String, SqlError> {
    let mut subscripts = Vec::new();
    let mut can_subscript = false;
    rewrite_literals(sql, |t, tokens| {
        match &t.token {
            Token::Whitespace(_) => return Ok(None),
            Token::LBracket => subscripts.push(can_subscript),
            Token::LParen => subscripts.push(false),
            Token::RBracket | Token::RParen => {
                subscripts.pop();
            }
            _ => {}
        }
        can_subscript = match &t.token {
            Token::Word(w) => {
                w.quote_style.is_some()
                    || !matches!(
                        w.keyword,
                        Keyword::SELECT
                            | Keyword::ARRAY
                            | Keyword::WHERE
                            | Keyword::WHEN
                            | Keyword::THEN
                            | Keyword::ELSE
                            | Keyword::BY
                            | Keyword::AS
                            | Keyword::AND
                            | Keyword::OR
                            | Keyword::IN
                            | Keyword::RETURNING
                            | Keyword::DISTINCT
                            | Keyword::ALL
                    )
            }
            Token::Placeholder(_)
            | Token::Number(..)
            | Token::RBracket
            | Token::RParen
            | Token::SingleQuotedString(_) => true,
            _ => false,
        };
        let name = match &t.token {
            Token::Placeholder(s) if s.starts_with('$') => &s[1..],
            Token::Colon if subscripts.last() != Some(&true) => {
                match tokens.peek().map(|t| &t.token) {
                    Some(Token::Word(w)) if w.quote_style.is_none() => {
                        tokens.next();
                        can_subscript = true;
                        &w.value
                    }
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            return Ok(None);
        }
        Ok(Some((name, literal(name)?)))
    })
}

fn rewrite_literals(
    sql: &str,
    mut resolve: impl for<'a> FnMut(
        &'a TokenWithSpan,
        &mut std::iter::Peekable<std::slice::Iter<'a, TokenWithSpan>>,
    ) -> exn::Result<Option<(&'a str, String)>, SqlError>,
) -> exn::Result<String, SqlError> {
    let tokens = tokens(sql)?;
    let mut chars = sql.char_indices().peekable();
    let (mut line, mut column) = (1, 1);
    let mut copied = 0;
    let mut output = String::with_capacity(sql.len());
    let mut tokens = tokens.iter().peekable();
    while let Some(t) = tokens.next() {
        let Some((name, replacement)) = resolve(t, &mut tokens)? else {
            continue;
        };
        while (line, column) < (t.span.start.line, t.span.start.column) {
            match chars.next() {
                Some((_, '\n')) => {
                    line += 1;
                    column = 1;
                }
                Some(_) => column += 1,
                None => exn::bail!(SqlError::invalid_sql("Invalid parameter location")),
            }
        }
        let offset = chars
            .peek()
            .ok_or_else(|| SqlError::invalid_sql("Invalid parameter offset"))?
            .0;
        if sql.get(offset + 1..offset + 1 + name.len()) != Some(name) {
            exn::bail!(SqlError::invalid_sql("Invalid parameter span"));
        }
        output.push_str(&sql[copied..offset]);
        // Surround each literal with whitespace to keep adjacent tokens disjoint.
        output.push(' ');
        output.push_str(&replacement);
        output.push(' ');
        copied = offset + name.len() + 1;
    }
    output.push_str(&sql[copied..]);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_slice_colons_and_array_literal_parameters_remain_distinct() {
        let sql = "SELECT [:a, :b][1:stop], v[:stop], arr[(f(:c)):stop], $d";
        let bound = bind_named_literals(sql, |s| Ok(format!("bound_{s}"))).unwrap();
        assert_eq!(
            bound,
            "SELECT [ bound_a ,  bound_b ][1:stop], v[:stop], arr[(f( bound_c )):stop],  bound_d "
        );
    }

    #[test]
    fn positional_literals_preserve_quoted_tokens_comments_and_adjacent_operators() {
        let sql = "SELECT '$0', \"$7\", $$x $8$$, $tag$$9$tag$, $1-$2 -- $99\n/* $9 /* $8 */ */ WHERE $2 = $2";
        assert_eq!(max_positional_parameter(sql).unwrap(), 2);
        let bound = bind_positional_literals(sql, |i| Ok(format!("-{i}"))).unwrap();
        assert_eq!(bound, "SELECT '$0', \"$7\", $$x $8$$, $tag$$9$tag$,  -1 - -2  -- $99\n/* $9 /* $8 */ */ WHERE  -2  =  -2 ");
        assert!(max_positional_parameter("SELECT $0").is_err());
        assert!(bind_positional_literals("SELECT $0", |_| Ok("42".into())).is_err());
    }
}
