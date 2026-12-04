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

use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;

use serde::de;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

use crate::cli::ProvisionerKind;
use crate::cli::ShuffleModeArg;
use crate::error::CliError;

/// Human-readable byte capacity supporting both raw byte integers and SI/IEC suffixes
/// (`B`, `K`/`KB`, `Ki`/`KiB`, `M`/`MB`, `Mi`/`MiB`, `G`/`GB`, `Gi`/`GiB`, `T`/`TB`, `Ti`/`TiB`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(pub u64);

impl ByteSize {
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    pub fn as_usize(self) -> exn::Result<usize, CliError> {
        usize::try_from(self.0).map_err(|_| {
            CliError::invalid_arg(format!(
                "Byte size '{}' exceeds addressable usize capacity",
                self.0
            ))
            .into()
        })
    }
}

impl FromStr for ByteSize {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CliError::invalid_arg("Byte size cannot be empty"));
        }
        if trimmed.starts_with('-') {
            return Err(CliError::invalid_arg(format!(
                "Invalid byte size '{raw}': negative values are not allowed"
            )));
        }

        let digit_end = trimmed
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(trimmed.len());
        if digit_end == 0 {
            return Err(CliError::invalid_arg(format!(
                "Invalid byte size '{raw}': expected leading digits"
            )));
        }
        let num_str = &trimmed[..digit_end];
        let unit_str = trimmed[digit_end..].trim();

        let value = num_str.parse::<u64>().map_err(|_| {
            CliError::invalid_arg(format!("Invalid byte size '{raw}': integer overflow"))
        })?;

        let multiplier: u64 = match unit_str.to_ascii_lowercase().as_str() {
            "" | "b" => 1,
            "k" | "kb" => 1_000,
            "ki" | "kib" => 1u64 << 10,
            "m" | "mb" => 1_000_000,
            "mi" | "mib" => 1u64 << 20,
            "g" | "gb" => 1_000_000_000,
            "gi" | "gib" => 1u64 << 30,
            "t" | "tb" => 1_000_000_000_000,
            "ti" | "tib" => 1u64 << 40,
            _ => {
                return Err(CliError::invalid_arg(format!(
                    "Invalid byte size unit '{unit_str}' in '{raw}'; expected B, K/KB/KiB, M/MB/MiB, G/GB/GiB, or T/TB/TiB"
                )));
            }
        };

        let bytes = value.checked_mul(multiplier).ok_or_else(|| {
            CliError::invalid_arg(format!("Byte size '{raw}' overflows u64 capacity"))
        })?;
        Ok(Self(bytes))
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const TIB: u64 = 1u64 << 40;
        const GIB: u64 = 1u64 << 30;
        const MIB: u64 = 1u64 << 20;
        const KIB: u64 = 1u64 << 10;

        if self.0 == 0 {
            write!(f, "0B")
        } else if self.0.is_multiple_of(TIB) {
            write!(f, "{}TiB", self.0 / TIB)
        } else if self.0.is_multiple_of(GIB) {
            write!(f, "{}GiB", self.0 / GIB)
        } else if self.0.is_multiple_of(MIB) {
            write!(f, "{}MiB", self.0 / MIB)
        } else if self.0.is_multiple_of(KIB) {
            write!(f, "{}KiB", self.0 / KIB)
        } else {
            write!(f, "{}B", self.0)
        }
    }
}

impl Serialize for ByteSize {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_u64(self.0)
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ByteSizeVisitor;

        impl<'de> de::Visitor<'de> for ByteSizeVisitor {
            type Value = ByteSize;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-negative byte integer or human-readable size string (e.g. \"256MiB\", \"4GiB\")")
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(ByteSize(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if value < 0 {
                    return Err(E::custom(format!(
                        "negative byte size '{value}' is not allowed"
                    )));
                }
                Ok(ByteSize(value as u64))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                ByteSize::from_str(value).map_err(|e| E::custom(e.message))
            }
        }

        deserializer.deserialize_any(ByteSizeVisitor)
    }
}

/// Client-only configuration stored in `~/.config/goose/config.toml` (or `$GOOSE_CONFIG` /
/// `$XDG_CONFIG_HOME/goose/config.toml`). Strictly decoupled from server configuration.
pub struct CoordinatorTarget {
    pub endpoint: String,
    pub token: Option<String>,
}

/// Options for resolving a remote coordinator endpoint and endpoint-isolated bearer credential.
#[derive(Default)]
pub struct RemoteResolveOptions<'a> {
    pub explicit_endpoint: Option<&'a str>,
    pub explicit_token: Option<&'a str>,
    pub explicit_token_file: Option<&'a Path>,
    pub use_env_endpoint: bool,
    pub missing_url_msg: &'a str,
}

/// Strongly typed server/worker configuration loaded ONLY via explicit `--config <FILE>` or
/// `GOOSE_SERVER_CONFIG`. Unknown keys fail startup immediately.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfigFile {
    pub server: ServerSection,
    pub auth: AuthSection,
    pub execution: ExecutionSection,
    pub cache: CacheSection,
    pub pool: PoolSection,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ServerSection {
    pub allow_local_paths: Option<bool>,
    pub cors_allow_origins: Vec<String>,
    pub warehouse: Option<String>,
    pub workspace: Option<String>,
    pub http: Option<String>,
    pub scratch_dir: Option<PathBuf>,
    pub auto_compact: Option<bool>,
    pub shuffle_mode: Option<ShuffleModeArg>,
    pub shuffle_uri: Option<String>,
    pub default_timeout_secs: Option<u64>,
    pub default_max_scan: Option<ByteSize>,
    pub drain_timeout_secs: Option<u64>,
    pub idle_exit_secs: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct AuthSection {
    pub cluster_token_file: Option<PathBuf>,
    #[serde(skip_serializing)]
    pub tokens: Vec<StaticEntry>,
    #[serde(skip_serializing)]
    pub hmac_secret: Option<String>,
    pub hmac_secret_file: Option<PathBuf>,
    pub hmac_issuer: Option<String>,
    pub hmac_audience: Option<String>,
    pub oidc_issuer: Option<String>,
    pub oidc_audience: Option<String>,
    pub oidc_jwks_uri: Option<String>,
    pub tenant_claim: Option<String>,
    #[serde(skip_serializing)]
    pub token: Option<String>,
    pub token_file: Option<PathBuf>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticEntry {
    pub token: Option<String>,
    pub sha256: Option<String>,
    pub subject: String,
    pub tenant: String,
    pub scopes: Option<std::collections::BTreeSet<String>>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub quota: goose_io::auth::PrincipalQuota,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionSection {
    pub threads: Option<usize>,
    pub memory_limit: Option<ByteSize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct CacheSection {
    pub cache_dir: Option<PathBuf>,
    pub cache_disk: Option<ByteSize>,
    pub cache_memory: Option<ByteSize>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PoolSection {
    pub provisioner: Option<ProvisionerKind>,
    pub min_workers: Option<usize>,
    pub max_workers: Option<usize>,
    pub idle_ttl_secs: Option<u64>,
    pub scale_out_threshold: Option<ByteSize>,
    pub provisioner_webhook: Option<String>,
    #[serde(skip_serializing)]
    pub provisioner_webhook_token: Option<String>,
}

impl std::fmt::Debug for PoolSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolSection")
            .field("provisioner", &(self.provisioner))
            .field("min_workers", &(self.min_workers))
            .field("max_workers", &(self.max_workers))
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AuthSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthSection")
            .field(
                "configured",
                &(self.token.is_some()
                    || self.token_file.is_some()
                    || self.cluster_token_file.is_some()
                    || !self.tokens.is_empty()
                    || self.hmac_secret.is_some()
                    || self.hmac_secret_file.is_some()
                    || self.oidc_issuer.is_some()
                    || self.oidc_jwks_uri.is_some()),
            )
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ServerSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerSection")
            .field(
                "warehouse",
                &(self.warehouse.as_deref().map(goose_io::redact_uri)),
            )
            .field("http", &(self.http))
            .field("allow_local_paths", &(self.allow_local_paths))
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for RemoteResolveOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteResolveOptions")
            .field(
                "explicit_endpoint",
                &(self.explicit_endpoint.map(goose_io::redact_uri)),
            )
            .field("use_env_endpoint", &(self.use_env_endpoint))
            .finish_non_exhaustive()
    }
}

impl ServerConfigFile {
    /// Loads server configuration strictly when `--config <FILE>` or `GOOSE_SERVER_CONFIG` is
    /// provided; returns empty defaults when neither is set (never silently reads CWD files).
    pub fn load(cli_path: Option<&Path>) -> exn::Result<Self, CliError> {
        let resolved_path = match cli_path {
            Some(p) => Some(p.to_path_buf()),
            None => non_empty_env("GOOSE_SERVER_CONFIG").map(PathBuf::from),
        };
        let Some(path) = resolved_path else {
            return Ok(Self::default());
        };
        Self::load_from_path(&path)
    }

    pub fn load_from_path(path: &Path) -> exn::Result<Self, CliError> {
        if !goose_ir::GlobalContext::current().host_file_is_regular(path) {
            return Err(CliError::invalid_arg(format!(
                "Server configuration file not found: {}",
                path.display()
            ))
            .into());
        }
        let text = goose_ir::GlobalContext::current()
            .read_host_to_string(path)
            .map_err(|e| {
                CliError::invalid_arg(format!(
                    "Failed to read server configuration file {}: {e}",
                    path.display()
                ))
            })?;
        let mut cfg: Self = toml::from_str(&text).map_err(|e| {
            CliError::invalid_arg(format!(
                "Invalid server configuration in {}: {}",
                path.display(),
                if e.message().starts_with("unknown field") {
                    "unknown field"
                } else {
                    "invalid field or value"
                }
            ))
        })?;
        if cfg.auth.token.is_some() && cfg.auth.token_file.is_some() {
            return Err(CliError::invalid_arg(
                "Server configuration [auth] cannot set both 'token' and 'token_file'",
            )
            .into());
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        for tf in [
            &mut cfg.auth.token_file,
            &mut cfg.auth.cluster_token_file,
            &mut cfg.auth.hmac_secret_file,
        ]
        .into_iter()
        .flatten()
        {
            *tf = resolve_config_path(tf, dir)?;
        }
        if let Some(script) = &mut cfg.server.workspace {
            if !goose_io::is_remote_uri(script)
                && !script.to_ascii_lowercase().starts_with("file://")
            {
                *script = dir.join(&*script).to_string_lossy().into_owned();
            }
        }
        Ok(cfg)
    }

    pub fn auth_credential(&self) -> exn::Result<Option<String>, CliError> {
        resolve_explicit_credential(self.auth.token.as_deref(), self.auth.token_file.as_deref())
    }
}

fn resolve_config_path(p: &Path, base_dir: &Path) -> exn::Result<PathBuf, CliError> {
    if let Ok(tail) = p.strip_prefix("~") {
        let home = goose_ir::GlobalContext::current()
            .home_dir()
            .ok_or_else(|| CliError::internal("Cannot resolve home directory"))?;
        Ok(home.join(tail))
    } else if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(base_dir.join(p))
    }
}

pub fn non_empty_env(key: &str) -> Option<String> {
    let context = goose_ir::GlobalContext::current();
    context
        .env_var_os(key)
        .or_else(|| {
            let suffix = key.strip_prefix("GOOSE_")?;
            context.env_var_os(format!("BRISK_{suffix}"))
        })
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.trim().is_empty())
}

pub(crate) fn insecure_no_auth(flag: bool) -> exn::Result<bool, CliError> {
    match non_empty_env("GOOSE_INSECURE_NO_AUTH")
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("false" | "0") => Ok(flag),
        Some("true" | "1") => Ok(true),
        _ => Err(CliError::invalid_arg("GOOSE_INSECURE_NO_AUTH must be true or false").into()),
    }
}

pub(crate) fn resolve_allow_local_paths(flag: bool, fallback: bool) -> exn::Result<bool, CliError> {
    if flag {
        return Ok(true);
    }
    let Some(value) = non_empty_env("GOOSE_ALLOW_LOCAL_PATHS") else {
        return Ok(fallback);
    };
    match value.trim() {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => exn::bail!(CliError::invalid_arg(
            "GOOSE_ALLOW_LOCAL_PATHS must be true or false"
        )),
    }
}

pub fn parse_env_size(key: &str) -> exn::Result<Option<ByteSize>, CliError> {
    match non_empty_env(key) {
        Some(raw) => ByteSize::from_str(&raw)
            .map(Some)
            .map_err(|e| CliError::invalid_arg(format!("Invalid {key}='{raw}': {e}")).into()),
        None => Ok(None),
    }
}

fn parse_env_int<T: std::str::FromStr>(key: &str) -> exn::Result<Option<T>, CliError> {
    match non_empty_env(key) {
        Some(raw) => raw.trim().parse::<T>().map(Some).map_err(|_| {
            CliError::invalid_arg(format!("Invalid {key} value '{raw}': expected integer")).into()
        }),
        None => Ok(None),
    }
}

pub fn parse_env_u64(key: &str) -> exn::Result<Option<u64>, CliError> {
    parse_env_int(key)
}

pub fn parse_env_usize(key: &str) -> exn::Result<Option<usize>, CliError> {
    parse_env_int(key)
}

pub fn parse_env_provisioner(key: &str) -> exn::Result<Option<ProvisionerKind>, CliError> {
    match non_empty_env(key) {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "manual" => Ok(Some(ProvisionerKind::Manual)),
            "webhook" => Ok(Some(ProvisionerKind::Webhook)),
            _ => Err(CliError::invalid_arg(format!(
                "Invalid {key} value '{raw}'; expected manual or webhook"
            ))
            .into()),
        },
        None => Ok(None),
    }
}

pub fn resolve_remote_with_fallback(
    opts: RemoteResolveOptions<'_>,
    fallback: impl FnOnce() -> exn::Result<Option<String>, CliError>,
) -> exn::Result<CoordinatorTarget, CliError> {
    let endpoint = opts
        .explicit_endpoint
        .map(str::to_owned)
        .or_else(|| {
            opts.use_env_endpoint
                .then(|| non_empty_env("GOOSE_ENDPOINT"))
                .flatten()
        })
        .ok_or_else(|| CliError::invalid_arg(opts.missing_url_msg))?;
    let token = resolve_bearer_credential(opts.explicit_token, opts.explicit_token_file, fallback)?;
    Ok(CoordinatorTarget {
        endpoint: endpoint.trim_end_matches('/').to_owned(),
        token,
    })
}

pub fn resolve_default_remote(
    endpoint: Option<&str>,
    token: Option<&str>,
    token_file: Option<&Path>,
) -> exn::Result<CoordinatorTarget, CliError> {
    resolve_remote_with_fallback(
        RemoteResolveOptions {
            explicit_endpoint: endpoint,
            explicit_token: token,
            explicit_token_file: token_file,
            use_env_endpoint: true,
            missing_url_msg: "Missing remote endpoint",
        },
        || Ok(None),
    )
}

pub fn resolve_bearer_credential(
    token: Option<&str>,
    token_file: Option<&Path>,
    fallback: impl FnOnce() -> exn::Result<Option<String>, CliError>,
) -> exn::Result<Option<String>, CliError> {
    if let Some(token) = resolve_explicit_credential(token, token_file)? {
        return Ok(Some(token));
    }
    if let Some(token) = env_credential()? {
        return Ok(Some(token));
    }
    fallback()
}

pub fn resolve_explicit_credential(
    token: Option<&str>,
    token_file: Option<&Path>,
) -> exn::Result<Option<String>, CliError> {
    if token.is_some() && token_file.is_some() {
        return Err(
            CliError::invalid_arg("Choose either --token or --token-file, not both").into(),
        );
    }
    if let Some(t) = token {
        return Ok(Some(t.to_string()));
    }
    if let Some(path) = token_file {
        return read_token(path).map(Some);
    }
    Ok(None)
}

pub fn env_credential() -> exn::Result<Option<String>, CliError> {
    if let Some(t) = non_empty_env("GOOSE_TOKEN") {
        return Ok(Some(t));
    }
    if let Some(file) = non_empty_env("GOOSE_TOKEN_FILE") {
        return read_token(Path::new(&file)).map(Some);
    }
    Ok(None)
}

pub fn cluster_credential(
    explicit: Option<&Path>,
    file: &AuthSection,
) -> exn::Result<Option<String>, CliError> {
    let env_path = non_empty_env("GOOSE_CLUSTER_TOKEN_FILE").map(PathBuf::from);
    explicit
        .or(env_path.as_deref())
        .or(file.cluster_token_file.as_deref())
        .map(read_token)
        .transpose()
}

pub fn read_token(path: &Path) -> exn::Result<String, CliError> {
    const MAX: usize = 32 * 1024;
    let bytes = goose_ir::GlobalContext::current()
        .read_host_file_limited(path, MAX + 3)
        .map_err(|_| {
            CliError::auth_required(format!("Cannot read token file '{}'", path.display()))
        })?;
    if bytes.len() > MAX + 2 {
        return Err(CliError::auth_required("Credential file exceeds size limit").into());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| CliError::auth_required("Invalid credential file"))?;
    let value = text.trim_end_matches(['\r', '\n']);
    if !goose_io::auth::valid_bearer(value) {
        return Err(CliError::auth_required("Invalid credential file").into());
    }
    Ok(value.into())
}
