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

//! Lexical grammar shared by SQL parsing and parameter substitution.

pub use goose_ir::SourceSpan;
pub(crate) mod ast;
pub(crate) mod command;
pub(crate) mod parser;

use nom::branch::alt;
use nom::bytes::complete::tag;
use nom::bytes::complete::take_while;
use nom::bytes::complete::take_while1;
use nom::character::complete::digit1;
use nom::character::complete::one_of;
use nom::combinator::opt;
use nom::combinator::recognize;
use nom::sequence::pair;
use nom::sequence::preceded;
use nom::IResult;
use nom::Parser;

use crate::SqlError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Word,
    Identifier,
    String,
    Number,
    Parameter,
    Symbol,
    Trivia,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Token<'a> {
    pub kind: Kind,
    pub text: &'a str,
    pub span: SourceSpan,
}

impl Token<'_> {
    pub(super) fn word(self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }

    pub(super) fn value(self) -> String {
        if self.kind == Kind::Identifier || self.kind == Kind::String {
            if self.text.starts_with('$') {
                let width = self.text[1..].find('$').expect("lexed dollar delimiter") + 2;
                return self.text[width..self.text.len() - width].to_owned();
            }
            let quote = &self.text[..1];
            return self.text[1..self.text.len() - 1].replace(&quote.repeat(2), quote);
        }
        self.text.to_owned()
    }
}

fn word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}
fn word_continue(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

fn number(input: &str) -> IResult<&str, &str> {
    recognize(pair(
        alt((
            recognize(pair(digit1, opt(pair(tag("."), opt(digit1))))),
            recognize(preceded(tag("."), digit1)),
        )),
        opt((one_of("eE"), opt(one_of("+-")), digit1)),
    ))
    .parse(input)
}

fn ordinary(input: &str) -> IResult<&str, Kind> {
    alt((
        take_while1(char::is_whitespace).map(|_: &str| Kind::Trivia),
        recognize(pair(take_while1(word_start), take_while(word_continue))).map(|_| Kind::Word),
        number.map(|_| Kind::Number),
        alt((
            tag("!~*"),
            tag("~*"),
            tag("->>"),
            tag("#>>"),
            tag("<=>"),
            tag("::"),
            tag(":="),
            tag("=>"),
            tag("<="),
            tag(">="),
            tag("<>"),
            tag("!="),
            tag("||"),
            tag("<<"),
            tag(">>"),
            tag("->"),
            tag("#>"),
            tag("!~"),
            tag("//"),
        ))
        .map(|_| Kind::Symbol),
        nom::character::complete::anychar.map(|_| Kind::Symbol),
    ))
    .parse(input)
}

fn quoted(input: &str, quote: char) -> Option<usize> {
    let mut i = quote.len_utf8();
    loop {
        i += input.get(i..)?.find(quote)? + quote.len_utf8();
        if !input[i..].starts_with(quote) {
            return Some(i);
        }
        i += quote.len_utf8();
    }
}

fn block_comment(input: &str) -> Option<usize> {
    let mut depth = 1;
    let mut pos = 2;
    let bytes = input.as_bytes();
    while pos + 1 < bytes.len() {
        match &bytes[pos..pos + 2] {
            b"/*" => {
                depth += 1;
                pos += 2;
            }
            b"*/" => {
                depth -= 1;
                pos += 2;
                if depth == 0 {
                    return Some(pos);
                }
            }
            _ => pos += 1,
        }
    }
    None
}

pub(super) fn lex(sql: &str) -> exn::Result<Vec<Token<'_>>, SqlError> {
    let mut result = Vec::new();
    let mut start = 0;
    while start < sql.len() {
        let input = &sql[start..];
        let fail = |msg| {
            SqlError::invalid_sql(msg).at(
                sql,
                SourceSpan {
                    start,
                    end: sql.len(),
                },
            )
        };
        let (length, kind) = if input.starts_with("--") {
            (
                input.find(['\r', '\n']).unwrap_or(input.len()),
                Kind::Trivia,
            )
        } else if input.starts_with("/*") {
            (
                block_comment(input).ok_or_else(|| fail("Unterminated block comment"))?,
                Kind::Trivia,
            )
        } else if let Some(quote) = input
            .chars()
            .next()
            .filter(|q| matches!(q, '\'' | '"' | '`'))
        {
            (
                quoted(input, quote).ok_or_else(|| fail("Unterminated quoted token"))?,
                if quote == '\'' {
                    Kind::String
                } else {
                    Kind::Identifier
                },
            )
        } else if let Some(rest) = input.strip_prefix('$') {
            let name = rest
                .char_indices()
                .find(|(_, c)| !c.is_alphanumeric() && *c != '_')
                .map_or(rest.len(), |(i, _)| i);
            if rest[name..].starts_with('$')
                && (name == 0 || rest.chars().next().is_some_and(word_start))
            {
                let delimiter = &input[..name + 2];
                let content = &input[delimiter.len()..];
                (
                    delimiter.len() * 2
                        + content
                            .find(delimiter)
                            .ok_or_else(|| fail("Unterminated dollar-quoted string"))?,
                    Kind::String,
                )
            } else {
                (
                    name + 1,
                    if name == 0 {
                        Kind::Symbol
                    } else {
                        Kind::Parameter
                    },
                )
            }
        } else {
            let (remaining, kind) = ordinary(input).map_err(|_| fail("Invalid SQL token"))?;
            (input.len() - remaining.len(), kind)
        };
        let end = start + length;
        result.push(Token {
            kind,
            text: &sql[start..end],
            span: SourceSpan { start, end },
        });
        start = end;
    }
    Ok(result)
}
