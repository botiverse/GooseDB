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

use crate::syntax::lex;
use crate::syntax::Kind;
use crate::syntax::Token;
use crate::SqlError;

fn positional_index(token: Token<'_>, sql: &str) -> exn::Result<Option<usize>, SqlError> {
    let Some(digits) = token
        .text
        .strip_prefix('$')
        .filter(|s| token.kind == Kind::Parameter && s.bytes().all(|b| b.is_ascii_digit()))
    else {
        return Ok(None);
    };
    let index = digits.parse().map_err(|_| {
        SqlError::invalid_sql("Positional parameter index is out of range").at(sql, token.span)
    })?;
    if index == 0 {
        exn::bail!(SqlError::invalid_sql("Positional parameters start at $1").at(sql, token.span));
    }
    Ok(Some(index))
}

pub fn max_positional_parameter(sql: &str) -> exn::Result<usize, SqlError> {
    let mut max = 0;
    for token in lex(sql)? {
        max = max.max(positional_index(token, sql)?.unwrap_or(0));
    }
    Ok(max)
}

pub fn bind_positional_literals(
    sql: &str,
    mut literal: impl FnMut(usize) -> exn::Result<String, SqlError>,
) -> exn::Result<String, SqlError> {
    rewrite(sql, |token, _| {
        Ok(match positional_index(token, sql)? {
            Some(index) => Some((token.span.end, literal(index)?)),
            None => None,
        })
    })
}

pub fn bind_named_literals(
    sql: &str,
    mut literal: impl FnMut(&str) -> exn::Result<String, SqlError>,
) -> exn::Result<String, SqlError> {
    let mut brackets = Vec::new();
    let mut may_subscript = false;
    rewrite(sql, |t, rest| {
        if t.kind == Kind::Trivia {
            return Ok(None);
        }
        match t.text {
            "[" => brackets.push(may_subscript),
            "(" => brackets.push(false),
            "]" | ")" => {
                brackets.pop();
            }
            _ => {}
        }
        may_subscript = match t.kind {
            Kind::Identifier
            | Kind::String
            | Kind::EscapedString
            | Kind::Number
            | Kind::Parameter => true,
            Kind::Word => ![
                "SELECT",
                "ARRAY",
                "WHERE",
                "WHEN",
                "THEN",
                "ELSE",
                "BY",
                "AS",
                "AND",
                "OR",
                "IN",
                "RETURNING",
                "DISTINCT",
                "ALL",
            ]
            .iter()
            .any(|k| t.text.eq_ignore_ascii_case(k)),
            _ => matches!(t.text, "]" | ")"),
        };
        let (name, end) = if t.kind == Kind::Parameter {
            (&t.text[1..], t.span.end)
        } else if t.text == ":" && brackets.last() != Some(&true) {
            let Some(next) = rest.peek().filter(|n| n.kind == Kind::Word) else {
                return Ok(None);
            };
            let name = next.text;
            let end = next.span.end;
            if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Ok(None);
            }
            rest.next();
            may_subscript = true;
            (name, end)
        } else {
            return Ok(None);
        };
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Ok(None);
        }
        Ok(Some((end, literal(name)?)))
    })
}

fn rewrite<'a>(
    sql: &'a str,
    mut replacement: impl FnMut(
        Token<'a>,
        &mut std::iter::Peekable<std::vec::IntoIter<Token<'a>>>,
    ) -> exn::Result<Option<(usize, String)>, SqlError>,
) -> exn::Result<String, SqlError> {
    let mut output = String::with_capacity(sql.len());
    let mut copied = 0;
    let mut tokens = lex(sql)?.into_iter().peekable();
    while let Some(token) = tokens.next() {
        if let Some((end, literal)) = replacement(token, &mut tokens)? {
            output.push_str(&sql[copied..token.span.start]);
            output.push(' ');
            output.push_str(&literal);
            output.push(' ');
            copied = end;
        }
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
