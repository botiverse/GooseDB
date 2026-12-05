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
use std::path::Path;
use std::path::PathBuf;

use goose_ir::GlobalContext;
use toml::Table;
use toml::Value;

use super::non_empty_env;
use super::resolve_config_path;
use super::ServerConfigFile;
use crate::cli::ConfigFiles;
use crate::error::CliError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Layer {
    System,
    User,
    Project,
    Explicit,
}

impl Layer {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Project => "project",
            Self::Explicit => "explicit",
        }
    }
}

pub(crate) struct Settings {
    pub file: ServerConfigFile,
    sources: BTreeMap<(String, String), Layer>,
}

impl Settings {
    pub fn source(&self, section: &str, key: &str) -> Option<Layer> {
        self.sources
            .get(&(section.to_owned(), key.to_owned()))
            .copied()
    }

    pub fn load(flags: &ConfigFiles, server: bool) -> exn::Result<Self, CliError> {
        let mut paths = Vec::new();
        let disabled = flags.no_config
            || match non_empty_env("GOOSE_NO_CONFIG").as_deref() {
                None | Some("0" | "false") => false,
                Some("1" | "true") => true,
                _ => exn::bail!(CliError::invalid_arg(
                    "GOOSE_NO_CONFIG must be 0, 1, false or true"
                )),
            };
        if !disabled {
            paths.push((Layer::System, PathBuf::from("/etc/goose/config.toml")));
            let user = non_empty_env("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    GlobalContext::current()
                        .home_dir()
                        .map(|p| p.join(".config"))
                });
            if let Some(user) = user {
                paths.push((Layer::User, user.join("goose/config.toml")));
            }
            paths.push((Layer::Project, PathBuf::from("goose.toml")));
        }
        let explicit = flags
            .config
            .clone()
            .or_else(|| non_empty_env("GOOSE_CONFIG").map(PathBuf::from))
            .or_else(|| {
                server
                    .then(|| non_empty_env("GOOSE_SERVER_CONFIG"))
                    .flatten()
                    .map(PathBuf::from)
            });
        if let Some(path) = explicit {
            paths.push((Layer::Explicit, path));
        }
        Self::from_paths(paths)
    }

    pub(super) fn from_paths(paths: Vec<(Layer, PathBuf)>) -> exn::Result<Self, CliError> {
        let mut merged = Table::new();
        let mut sources = BTreeMap::new();
        for (layer, path) in paths {
            let text = match GlobalContext::current().read_host_to_string(&path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && layer != Layer::Explicit => {
                    continue
                }
                Err(e) => exn::bail!(CliError::invalid_arg(format!(
                    "Cannot read configuration {}: {e}",
                    path.display()
                ))),
            };
            let invalid = |e: toml::de::Error| {
                let reason = if e.message().starts_with("unknown field") {
                    "unknown field"
                } else {
                    "invalid field or value"
                };
                CliError::invalid_arg(format!(
                    "Invalid configuration in {}: {reason}",
                    path.display()
                ))
            };
            let mut table: Table = toml::from_str(&text).map_err(invalid)?;
            let parsed: ServerConfigFile = table.clone().try_into().map_err(invalid)?;
            if layer == Layer::Project {
                if table.contains_key("auth")
                    || table.contains_key("pool")
                    || table.contains_key("server")
                    || parsed.connection.values().any(|c| c.token_file.is_some())
                    || parsed.cache.cache_dir.is_some()
                    || parsed.repl.history_file.is_some()
                {
                    exn::bail!(CliError::invalid_arg("Implicit project config permits client settings, anonymous connections, execution settings and cache limits. Use --config to trust other settings."));
                }
                for name in parsed.connection.keys() {
                    if merged
                        .get("connection")
                        .and_then(|v| v.get(name))
                        .and_then(|v| v.get("token_file"))
                        .is_some()
                    {
                        exn::bail!(CliError::invalid_arg(format!(
                            "Project config cannot redefine authenticated connection '{name}'"
                        )));
                    }
                }
            }
            let base = path.parent().unwrap_or(Path::new("."));
            for (section, fields) in &mut table {
                let fields = fields
                    .as_table_mut()
                    .expect("typed configuration consists of TOML sections");
                let target = merged
                    .entry(section.clone())
                    .or_insert_with(|| Value::Table(Table::new()))
                    .as_table_mut()
                    .expect("section is a table");
                for (name, value) in fields {
                    if (section == "auth"
                        && matches!(
                            name.as_str(),
                            "token_file" | "cluster_token_file" | "hmac_secret_file"
                        ))
                        || (section == "repl" && name == "history_file")
                    {
                        qualify(value, base)?;
                    } else if section == "connection" {
                        if let Some(file) = value.get_mut("token_file") {
                            qualify(file, base)?;
                        }
                    } else if section == "server" && name == "workspace" {
                        if let Some(workspace) = value.as_str().filter(|s| {
                            !goose_io::is_remote_uri(s)
                                && !s.to_ascii_lowercase().starts_with("file://")
                        }) {
                            *value =
                                Value::String(base.join(workspace).to_string_lossy().into_owned());
                        }
                    }
                    // A named connection is a single value, including its credential path.
                    target.insert(name.clone(), value.clone());
                    sources.insert((section.clone(), name.clone()), layer);
                }
            }
        }
        let file: ServerConfigFile = merged
            .try_into()
            .map_err(|_| CliError::invalid_arg("Invalid merged configuration"))?;
        if file.auth.token.is_some() && file.auth.token_file.is_some() {
            exn::bail!(CliError::invalid_arg(
                "Server configuration [auth] cannot set both 'token' and 'token_file'"
            ));
        }
        if file.auth.token.is_some()
            && sources.get(&("auth".into(), "token".into())) != Some(&Layer::Explicit)
        {
            exn::bail!(CliError::invalid_arg("Use token_file in implicit TOML files; plaintext [auth].token is only supported in explicit server configuration"));
        }
        Ok(Self { file, sources })
    }
}

fn qualify(value: &mut Value, base: &Path) -> exn::Result<(), CliError> {
    let path = value.as_str().expect("validated credential path");
    *value = Value::String(
        resolve_config_path(Path::new(path), base)?
            .to_string_lossy()
            .into_owned(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_cli_from;
    use crate::cli::Command;
    use crate::config::client::ClientSettings;

    #[test]
    fn configuration_reports_each_winning_layer() {
        let files = [
            ("/etc/goose/config.toml", 1),
            ("/home/test/.config/goose/config.toml", 2),
            ("goose.toml", 3),
            ("/chosen/settings.toml", 4),
        ];
        for (last, args, env, expected) in [
            (0, vec![], None, "1\"  (system)"),
            (1, vec![], None, "2\"  (user)"),
            (2, vec![], None, "3\"  (project)"),
            (
                3,
                vec!["--config", "/chosen/settings.toml"],
                None,
                "4\"  (explicit)",
            ),
            (
                3,
                vec!["--config", "/chosen/settings.toml"],
                Some("5"),
                "5\"  (environment)",
            ),
            (
                3,
                vec!["--config", "/chosen/settings.toml", "--threads", "6"],
                Some("5"),
                "6\"  (command line)",
            ),
            (
                3,
                vec!["--no-config", "--config", "/chosen/settings.toml"],
                None,
                "4\"  (explicit)",
            ),
        ] {
            let mut host = GlobalContext::isolated().home_dir("/home/test".into());
            for (index, (path, threads)) in files.iter().enumerate() {
                let content = if index <= last {
                    format!("[execution]\nthreads={threads}")
                } else {
                    String::new()
                };
                host = host.host_file(path, content.into_bytes());
            }
            if let Some(value) = env {
                host = host.env("GOOSE_THREADS", value);
            }
            let host = host.build();
            let _scope = host.enter();
            let cli = parse_cli_from(["goose", "sql"].into_iter().chain(args)).unwrap();
            let Command::Sql(sql) = cli.command else {
                panic!("expected SQL")
            };
            let mut output = Vec::new();
            ClientSettings::resolve(&sql.options, false, true)
                .unwrap()
                .show(&mut output)
                .unwrap();
            assert!(String::from_utf8(output)
                .unwrap()
                .contains(&format!("threads = \"{expected}")));
        }
    }
}
