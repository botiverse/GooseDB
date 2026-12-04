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

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use goose_io::credentials::StorageCredentials;
use goose_io::secrets::SecretSpec;
use goose_io::workspace::WorkspaceParseMode;
use goose_io::workspace::WorkspacePosture;
use goose_io::workspace::WorkspaceSpec;
use goose_io::IoError;
use goose_io::ObjectStore;
use goose_io::OpenDalObjectStore;

use crate::error::CliError;

const MAX_SCRIPT_BYTES: usize = 8 << 20;

pub fn init(path: &Path) -> exn::Result<(), CliError> {
    const STARTER: &str = r#"// Goose workspace. Uncomment a mount to make it available to this session.
// A writable, single-file database:
// mount work goose "./app.goose"
// use work

// A read-only directory of data files:
// mount raw directory "./data" { read_only = true }

// Supply Iceberg REST credentials from the host:
// secret catalog oauth2 {
//   token_url = "https://idp.example.com/oauth/token"
//   client_id = env("GOOSE_CATALOG_CLIENT_ID")
//   client_secret = file("/run/secrets/catalog_client_secret")
// }
// mount lake iceberg_rest "https://catalog.example.com" {
//   warehouse = "production"
//   auth = secret.catalog
// }
"#;
    goose_ir::GlobalContext::current()
        .create_host_file(path, STARTER.as_bytes())
        .map_err(|error| {
            CliError::invalid_arg(format!(
                "Cannot create workspace {}: {error}",
                path.display()
            ))
            .into()
        })
}

pub fn location(
    flag: Option<String>,
    configured: Option<String>,
    discover: bool,
) -> Option<String> {
    flag.or_else(|| crate::config::non_empty_env("GOOSE_WORKSPACE"))
        .or(configured)
        .or_else(|| {
            let host = goose_ir::GlobalContext::current();
            if !discover {
                return None;
            }
            [
                Some(PathBuf::from("Goosefile")),
                Some(PathBuf::from("Briskfile")),
                host.home_dir()
                    .map(|p| p.join(".config/goose/workspace.goose")),
                host.home_dir()
                    .map(|p| p.join(".config/brisk/workspace.brisk")),
            ]
            .into_iter()
            .flatten()
            .find(|p| host.host_file_is_regular(p))
            .map(|p| p.to_string_lossy().into_owned())
        })
}

pub async fn load(
    location: Option<&str>,
    posture: WorkspacePosture,
) -> exn::Result<WorkspaceSpec, CliError> {
    let Some(location) = location else {
        return Ok(WorkspaceSpec::default());
    };
    if goose_io::is_remote_uri(location) {
        let source = read_remote_script(location)
            .await
            .map_err(CliError::from_io)?;
        WorkspaceSpec::parse(&source, WorkspaceParseMode::File, posture).map_err(CliError::from_io)
    } else {
        let path = goose_io::local_path_from_location(location).map_err(CliError::from_io)?;
        parse_local_file(&path, posture)
    }
}

fn parse_local_file(
    path: &Path,
    posture: WorkspacePosture,
) -> exn::Result<WorkspaceSpec, CliError> {
    let source = read_local_script(path)?;
    if posture == WorkspacePosture::RemoteUntrusted {
        return WorkspaceSpec::parse(&source, WorkspaceParseMode::File, posture)
            .map_err(CliError::from_io);
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // A host context may supply a workspace whose directory only exists virtually.
    let base_dir = parent
        .canonicalize()
        .or_else(|_| std::path::absolute(parent))
        .unwrap_or_else(|_| parent.to_owned());
    WorkspaceSpec::parse_with_base_dir(&source, WorkspaceParseMode::File, posture, Some(&base_dir))
        .map_err(CliError::from_io)
}

pub fn is_declaration(text: &str) -> bool {
    text.lines()
        .map(str::trim_start)
        .find(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("//"))
        .and_then(|line| line.split_whitespace().next())
        .is_some_and(|w| {
            ["use", "set", "secret", "mount", "unmount", "unset"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k))
        })
}

pub fn edit(
    text: &str,
    current: &WorkspaceSpec,
    baseline: &WorkspaceSpec,
    posture: WorkspacePosture,
    out: &mut dyn Write,
    apply: impl FnOnce(WorkspaceSpec) -> exn::Result<(), CliError>,
) -> exn::Result<bool, CliError> {
    let text = text.trim().trim_end_matches(';').trim_end();
    if is_declaration(text) {
        apply(
            current
                .overlay_dsl(text, WorkspaceParseMode::Interactive, posture)
                .map_err(CliError::from_io)?,
        )?;
    } else if let Some(args) = text
        .get(..10)
        .filter(|prefix| prefix.eq_ignore_ascii_case(".workspace"))
        .map(|_| &text[10..])
        .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
    {
        match args.trim() {
            "" | "show" => {
                writeln!(out, "{}", current.to_redacted_dsl()).map_err(crate::repl::output_error)?
            }
            rest if rest == "init"
                || rest
                    .strip_prefix("init")
                    .is_some_and(|s| s.starts_with(char::is_whitespace)) =>
            {
                let path = rest[4..].trim();
                let path =
                    crate::repl::expand_path(if path.is_empty() { "Goosefile" } else { path });
                init(&path)?;
                writeln!(out, "Created {}", path.display()).map_err(crate::repl::output_error)?;
            }
            "reset" => apply(baseline.clone())?,
            rest if rest.starts_with("load ") => {
                let path = crate::repl::expand_path(rest[5..].trim());
                apply(parse_local_file(&path, posture)?)?;
            }
            _ => exn::bail!(CliError::invalid_arg(
                "Expected .workspace [show|init [path]|load <file>|reset]"
            )),
        }
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn read_local_script(path: &Path) -> exn::Result<String, CliError> {
    let host = goose_ir::GlobalContext::current();
    if goose_io::is_stdin_location(&path.to_string_lossy()) || !host.host_file_is_regular(path) {
        exn::bail!(CliError::invalid_arg(format!(
            "Workspace is not a regular file: {}",
            path.display()
        )));
    }
    let script = host
        .read_host_file_limited(path, MAX_SCRIPT_BYTES + 1)
        .map_err(|error| {
            CliError::invalid_arg(format!("Cannot read workspace {}: {error}", path.display()))
        })?;
    if script.len() > MAX_SCRIPT_BYTES {
        exn::bail!(CliError::invalid_arg(format!(
            "Workspace {} exceeds 8 MiB",
            path.display()
        )));
    }
    String::from_utf8(script).map_err(|error| {
        CliError::invalid_arg(format!("Cannot read workspace {}: {error}", path.display())).into()
    })
}

async fn read_remote_script(location: &str) -> exn::Result<String, IoError> {
    async fn read(location: &str, credentials: StorageCredentials) -> exn::Result<String, IoError> {
        let store = OpenDalObjectStore::from_uri(location, credentials)?;
        let len = store.file_len(location).await?;
        if len > MAX_SCRIPT_BYTES as u64 {
            exn::bail!(IoError::invalid_sql("Workspace exceeds 8 MiB"));
        }
        if len == 0 {
            return Ok(String::new());
        }
        let bytes = store.get_range(location, 0, len as usize).await?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| IoError::invalid_sql("Workspace must be valid UTF-8").into())
    }

    let error = match read(location, StorageCredentials::default()).await {
        Ok(script) => return Ok(script),
        Err(error) if error.code == goose_ir::ErrorCode::AuthRequired => error,
        Err(error) => return Err(error),
    };
    // Only operator-specified workspace files may use the host's credential provider.
    let scheme = location
        .split("://")
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (kind, provider) = match scheme.as_str() {
        "s3" | "s3a" | "s3n" => ("s3", "credential_chain"),
        "gs" | "gcs" => ("gcs", "env"),
        "az" | "azblob" | "abfs" | "abfss" => ("azure", "env"),
        _ => return Err(error),
    };
    let secret = SecretSpec::new(
        "startup",
        [
            ("type".into(), kind.into()),
            ("provider".into(), provider.into()),
        ],
    )?;
    read(location, secret.storage_credentials(location)?).await
}
