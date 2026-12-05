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

//! Offline inspection of Goosefile source. Token spans refer to the original UTF-8 bytes.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;

use serde_json::json;
use serde_json::Value;

use super::parser;
use super::AuthMode;
use super::WorkspaceParseMode;
use super::WorkspacePosture;
use super::WorkspaceSpec;
use crate::IoError;

#[derive(Default)]
pub struct Document {
    pub(super) tokens: Vec<Range<usize>>,
    pub(super) lines: BTreeSet<usize>,
    pub(super) secret_sites: BTreeMap<String, usize>,
    pub(super) sources: BTreeMap<(bool, String), BTreeMap<String, String>>,
}

// Witness values exercise property shape and compatibility checks without evaluation.
// The plan reports these expressions as deferred and never exposes the witnesses.
pub(super) fn deferred_value(field: &str) -> &'static str {
    match field {
        "endpoint" => "https://s3.oss-cn-hangzhou.aliyuncs.com",
        "token_url" | "oauth2_server_uri" | "token_exchange_uri" => "https://example.invalid/",
        "scope" => "s3://deferred/",
        "url_style" => "virtual",
        "refresh_before" | "duration" => "1h",
        "read_only" => "true",
        "max_inflight_reads" | "scale_factor" => "1",
        _ => "deferred",
    }
}

pub struct Inspection {
    pub plan: Value,
    pub formatted: String,
}

impl Document {
    pub fn inspect(input: &str, posture: WorkspacePosture) -> exn::Result<Inspection, IoError> {
        let mut doc = Self::default();
        let spec = parser::parse(
            WorkspaceSpec::default(),
            input,
            WorkspaceParseMode::File,
            posture,
            None,
            Some(&mut doc),
            None,
        )?;
        let mut scopes = BTreeMap::new();
        let mut secrets = Vec::new();
        for (name, secret) in &spec.secrets {
            let expressions = doc.sources.get(&(false, name.clone()));
            let deferred = |key: &str| expressions.is_some_and(|fields| fields.contains_key(key));
            let scope = secret.options.get("scope").and_then(Value::as_str);
            let family = match secret.kind.as_str() {
                "s3" | "aws" | "r2" => "s3",
                other => other,
            };
            if !deferred("scope") {
                let canonical =
                    scope.and_then(crate::credentials::canonicalize_location_for_prefix);
                if let Some(previous) = scopes.insert((family, canonical), name) {
                    let line = |n: &String| {
                        1 + input[..doc.secret_sites[n]]
                            .bytes()
                            .filter(|b| *b == b'\n')
                            .count()
                    };
                    exn::bail!(IoError::invalid_sql(format!("Workspace line {}, column 1: scope of secret '{name}' conflicts with '{previous}' on line {}",line(name),line(previous))));
                }
            }
            secrets.push(json!({"name":name,"kind":secret.kind,"scope":if deferred("scope") {Some("runtime determined")}else{scope},
                "sources":secret.options.get("sources"), "host_expressions":expressions,
                "deferred_fields":expressions.into_iter().flat_map(|m|m.keys()).collect::<Vec<_>>() }));
        }
        let mounts: Vec<_> = spec.mounts.iter().map(|(name,mount)| {
            let auth=match &mount.auth {
                Some(AuthMode::SecretRef{name})=>format!("secret.{name}"),
                Some(AuthMode::Passthrough)=>"auth.passthrough".into(),
                Some(AuthMode::OidcSts)=>"auth.oidc_sts".into(),
                None=>"scoped lookup".into(),
            };
            json!({"name":name,"kind":mount.kind,"uri":crate::redact_uri(&mount.uri),"auth":auth,"tables":"runtime discovery","deferred_fields":doc.sources.get(&(true,name.clone())).into_iter().flat_map(|v|v.keys()).collect::<Vec<_>>()})
        }).collect();
        Ok(Inspection {
            plan: json!({"database":spec.database,"mounts":mounts,"secrets":secrets}),
            formatted: doc.format(input),
        })
    }

    fn format(&self, input: &str) -> String {
        let mut out = String::new();
        let mut end = 0;
        let mut prev = "";
        let mut indent = 0;
        for span in &self.tokens {
            let token = &input[span.clone()];
            trivia(&input[end..span.start], &mut out, indent);
            if token == "}" {
                indent = 0;
            }
            if (self.lines.contains(&span.start) || token == "}")
                && !out.ends_with('\n')
                && !out.is_empty()
            {
                out.push('\n');
            }
            if out.ends_with('\n') {
                out.push_str(&" ".repeat(indent));
            } else if !out.is_empty()
                && !matches!(token, ")" | "]" | "," | ";" | "(")
                && !matches!(prev, "(" | "[")
            {
                out.push(' ');
            }
            out.push_str(token);
            if token == "{" {
                indent = 2;
            }
            prev = token;
            end = span.end;
        }
        trivia(&input[end..], &mut out, indent);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }
}

fn trivia(gap: &str, out: &mut String, indent: usize) {
    for (i, line) in gap.split('\n').enumerate() {
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if i == 0 && !out.is_empty() && !out.ends_with('\n') {
            out.push(' ');
        } else {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
        }
        out.push_str(text);
        out.push('\n');
    }
}
