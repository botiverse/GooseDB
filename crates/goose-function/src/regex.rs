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

//! Bounded regular expressions with selection-aware lazy compilation.

use goose_ir::DataType;
use goose_ir::ScalarFunc;
use goose_ir::ScalarValue;
use goose_vector::SelectivityVector;
use goose_vector::Vector;
use regex::Captures;
use regex::Regex;
use regex::RegexBuilder;

use crate::error::FunctionError;
use crate::string::push_bounded;
use crate::vectorize::eval_masked_scalar;

const MAX_PATTERN_BYTES: usize = 4096;
const MAX_PROGRAM_BYTES: usize = 2 * 1024 * 1024;

struct Program {
    regex: Regex,
    global: bool,
}

impl Program {
    fn compile(pattern: &str, flags: &str, replacement: bool) -> exn::Result<Self, FunctionError> {
        if pattern.len() > MAX_PATTERN_BYTES || flags.len() > 16 {
            exn::bail!(FunctionError::invalid_sql(
                "Regex pattern or flags exceed size limit"
            ));
        }
        let mut insensitive = false;
        let mut global = false;
        for flag in flags.chars() {
            match flag {
                'i' => insensitive = true,
                'c' => insensitive = false,
                'g' if replacement => global = true,
                _ => exn::bail!(FunctionError::invalid_sql("Unsupported regex flag")),
            }
        }
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(insensitive)
            .nest_limit(64)
            .size_limit(MAX_PROGRAM_BYTES)
            .dfa_size_limit(MAX_PROGRAM_BYTES)
            .build()
            .map_err(|e| FunctionError::invalid_sql(format!("Invalid regular expression: {e}")))?;
        Ok(Self { regex, global })
    }

    fn replace(&self, text: &str, replacement: &str) -> exn::Result<String, FunctionError> {
        let mut out = String::new();
        let mut copied = 0;
        for captures in self.regex.captures_iter(text) {
            let matched = captures.get(0).expect("regex must include whole match");
            push_bounded(&mut out, &text[copied..matched.start()])?;
            append_replacement(&mut out, &captures, replacement)?;
            copied = matched.end();
            if !self.global {
                break;
            }
        }
        push_bounded(&mut out, &text[copied..])?;
        Ok(out)
    }
}

fn append_replacement(
    out: &mut String,
    captures: &Captures<'_>,
    mut replacement: &str,
) -> exn::Result<(), FunctionError> {
    while let Some(i) = replacement.find(['$', '\\']) {
        push_bounded(out, &replacement[..i])?;
        replacement = &replacement[i..];
        let introducer = replacement.as_bytes()[0];
        match replacement.as_bytes().get(1) {
            Some(d @ b'0'..=b'9') => {
                if let Some(group) = captures.get(usize::from(*d - b'0')) {
                    push_bounded(out, group.as_str())?;
                }
                replacement = &replacement[2..];
            }
            Some(&escaped) if escaped == introducer => {
                push_bounded(out, &replacement[..1])?;
                replacement = &replacement[2..];
            }
            _ => {
                push_bounded(out, &replacement[..1])?;
                replacement = &replacement[1..];
            }
        }
    }
    push_bounded(out, replacement)
}

pub(crate) fn eval_regex(
    func: ScalarFunc,
    args: &[&Vector],
    active: Option<&SelectivityVector>,
    out_type: &DataType,
    len: usize,
) -> exn::Result<Vector, FunctionError> {
    let flags_idx = match func {
        ScalarFunc::RegexpMatches => Some(2),
        ScalarFunc::RegexpExtract | ScalarFunc::RegexpReplace => Some(3),
        _ => None,
    };
    let cacheable = matches!(args[1], Vector::Constant(_))
        && flags_idx
            .and_then(|i| args.get(i))
            .is_none_or(|v| matches!(v, Vector::Constant(_)));
    let fixed = match args[1] {
        Vector::Constant(c) if cacheable && func == ScalarFunc::RegexpMatches => match &c.value {
            ScalarValue::Utf8(s) => args[0]
                .downcast::<goose_vector::Utf8Type>()
                .map(|text| (s, text)),
            _ => None,
        },
        _ => None,
    };
    if let Some((pattern, text)) = fixed {
        let flags = match args.get(2) {
            None => Some(""),
            Some(Vector::Constant(c)) => match &c.value {
                ScalarValue::Utf8(s) => Some(s.as_str()),
                ScalarValue::Null(_) => return Ok(Vector::new_null(DataType::Boolean, len)),
                _ => None,
            },
            _ => None,
        };
        if let Some(flags) = flags {
            let mut compiled = None;
            return crate::string::match_text(&text, active, |s| {
                if compiled.is_none() {
                    compiled = Some(Program::compile(pattern, flags, false)?);
                }
                Ok(compiled
                    .as_ref()
                    .expect("compiled pattern")
                    .regex
                    .is_match(s))
            });
        }
    }
    let mut cached = None;
    eval_masked_scalar(args, active, out_type, len, |row| {
        if row.iter().any(ScalarValue::is_null) {
            return Ok(ScalarValue::Null(out_type.clone()));
        }
        let [ScalarValue::Utf8(text), ScalarValue::Utf8(pattern), rest @ ..] = row else {
            exn::bail!(FunctionError::type_mismatch(
                "Expected strings for regex matching"
            ));
        };
        let flags = match flags_idx.and_then(|i| row.get(i)) {
            Some(ScalarValue::Utf8(flags)) => flags,
            _ => "",
        };
        let compile = || Program::compile(pattern, flags, func == ScalarFunc::RegexpReplace);
        let dynamic;
        let program = if cacheable {
            if cached.is_none() {
                cached = Some(compile()?);
            }
            cached.as_ref().unwrap()
        } else {
            dynamic = compile()?;
            &dynamic
        };
        Ok(match (func, rest) {
            (ScalarFunc::RegexpMatches, _) => ScalarValue::Boolean(program.regex.is_match(text)),
            (ScalarFunc::RegexpReplace, [ScalarValue::Utf8(replacement), ..]) => {
                ScalarValue::Utf8(program.replace(text, replacement)?)
            }
            (ScalarFunc::RegexpExtract, _) => {
                let group = match rest {
                    [ScalarValue::Int64(group), ..] => {
                        usize::try_from(*group).unwrap_or(usize::MAX)
                    }
                    _ => 0,
                };
                let matched = program.regex.captures(text).and_then(|c| c.get(group));
                ScalarValue::Utf8(matched.map_or("", |m| m.as_str()).to_owned())
            }
            _ => exn::bail!(FunctionError::type_mismatch("Invalid regex arguments")),
        })
    })
}
