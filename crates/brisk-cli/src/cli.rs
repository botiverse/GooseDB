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

use std::path::PathBuf;

use clap::Args;
use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;
use serde::Deserialize;
use serde::Serialize;

use crate::config::ByteSize;
use crate::error::CliError;

#[derive(Debug, Parser)]
#[command(
    name = "brisk",
    version,
    about = "Zero-Trust SQL Sandbox & Serverless Open-Data Compute Engine",
    propagate_version = true,
    after_help = r#"Shorthands:
  brisk "<SQL>"
  brisk [sql] <WAREHOUSE> ["<SQL>"]
  brisk --endpoint <URL> ["<SQL>"]"#
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

const KNOWN_SUBCOMMANDS: &[&str] = &["sql", "serve", "worker"];

/// Parses SQL shorthand and opens a positional Brisk database or warehouse.
pub fn parse_cli_from<I, T>(itr: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let mut raw: Vec<std::ffi::OsString> = itr.into_iter().map(Into::into).collect();
    let first = raw.get(1).and_then(|arg| arg.to_str()).unwrap_or_default();
    if first == "sql" {
        promote_sql_warehouse(&mut raw);
        return Cli::try_parse_from(raw);
    }
    if KNOWN_SUBCOMMANDS.contains(&first)
        || matches!(
            first,
            "--help" | "-h" | "--version" | "-V" | "compact" | "context" | "jobs" | "mcp" | "help"
        )
    {
        return Cli::try_parse_from(raw);
    }

    // Accept connection flags before an explicit sql subcommand.
    let mut index = 1;
    while let Some(arg) = raw.get(index).and_then(|arg| arg.to_str()) {
        if matches!(arg, "--endpoint" | "--token" | "--token-file") {
            index += 2;
        } else if ["--endpoint=", "--token=", "--token-file="]
            .iter()
            .any(|flag| arg.starts_with(flag))
        {
            index += 1;
        } else {
            break;
        }
    }
    if index > 1
        && raw
            .get(index)
            .and_then(|arg| arg.to_str())
            .is_some_and(|arg| arg == "sql")
    {
        let command = raw.remove(index);
        raw.insert(1, command);
        promote_sql_warehouse(&mut raw);
        return Cli::try_parse_from(raw);
    }
    raw.insert(1, "sql".into());
    promote_sql_warehouse(&mut raw);
    Cli::try_parse_from(raw)
}

fn promote_sql_warehouse(args: &mut Vec<std::ffi::OsString>) {
    const VALUE_OPTIONS: &[&str] = &[
        "-w",
        "--workspace",
        "--endpoint",
        "--token",
        "--token-file",
        "--format",
        "--threads",
        "--memory-limit",
        "--scratch-dir",
        "--cache-dir",
        "--cache-disk",
        "--cache-memory",
        "-f",
        "--file",
        "-c",
        "--command",
    ];
    let mut first_positional = None;
    let mut end_of_options = None;
    let mut index = 2;
    while let Some(arg) = args.get(index) {
        let Some(arg) = arg.to_str() else {
            first_positional.get_or_insert(index);
            index += 1;
            continue;
        };
        if arg == "--" {
            end_of_options = Some(index);
            if index + 1 < args.len() {
                first_positional.get_or_insert(index + 1);
            }
            break;
        }
        let (option, inline_value) = arg
            .split_once('=')
            .map_or((arg, false), |(key, _)| (key, true));
        if matches!(option, "--warehouse" | "--database") {
            return;
        }
        if !arg.starts_with('-') || arg == "-" {
            first_positional.get_or_insert(index);
        } else if option == "--init-workspace" && !inline_value {
            if args
                .get(index + 1)
                .is_some_and(|v| !v.to_string_lossy().starts_with('-'))
            {
                index += 1;
            }
        } else if !inline_value && VALUE_OPTIONS.contains(&option) {
            index += 1;
        }
        index += 1;
    }
    let Some(position) = first_positional else {
        return;
    };
    if !args[position].to_str().is_some_and(is_warehouse_shorthand) {
        return;
    }
    if let Some(delimiter) = end_of_options.filter(|delimiter| *delimiter < position) {
        let warehouse = args.remove(position);
        args.splice(delimiter..delimiter, ["--warehouse".into(), warehouse]);
    } else {
        args.insert(position, "--warehouse".into());
    }
}

fn is_warehouse_shorthand(arg: &str) -> bool {
    if brisk_io::is_sample_uri(arg) {
        return !arg.chars().any(char::is_whitespace);
    }
    let path = std::path::Path::new(arg);
    if path.is_dir() {
        return true;
    }
    if path.is_file() {
        return true;
    }
    let first = arg.split_ascii_whitespace().next().unwrap_or_default();
    let begins_sql = [
        "SELECT",
        "WITH",
        "VALUES",
        "CALL",
        "CREATE",
        "DROP",
        "INSERT",
        "COPY",
        "DESCRIBE",
        "DESC",
        "EXPLAIN",
        "SHOW",
        "PIVOT",
        "UNPIVOT",
        "SUMMARIZE",
        "ATTACH",
        "DETACH",
        "USE",
        "SET",
        "OPTIMIZE",
    ]
    .iter()
    .any(|word| first.eq_ignore_ascii_case(word));
    !begins_sql
        && !arg.starts_with('-')
        && !arg.starts_with("/*")
        && (brisk_io::brisk_db::is_brisk_location(arg)
            || (brisk_io::is_remote_uri(arg) && !arg.chars().any(char::is_whitespace)))
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run SQL or open a local or remote SQL REPL
    Sql(SqlArgs),
    /// Serve SQL over HTTP with an embedded console
    Serve(Box<ServeArgs>),
    /// Join a coordinator as an elastic worker
    Worker(WorkerArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Box,
    Table,
    Markdown,
    Json,
    #[value(alias = "ndjson")]
    Jsonl,
    Csv,
    Tsv,
    Line,
}

impl OutputFormat {
    pub const fn names() -> &'static [&'static str] {
        &[
            "box", "table", "markdown", "csv", "tsv", "json", "jsonl", "ndjson", "line",
        ]
    }

    pub fn name(self) -> String {
        self.to_possible_value()
            .expect("output format name")
            .get_name()
            .to_owned()
    }

    pub fn parse(s: &str) -> exn::Result<Self, CliError> {
        Self::from_str(s, true).map_err(|error| CliError::invalid_arg(error).into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShuffleModeArg {
    Auto,
    #[value(name = "direct-tcp")]
    DirectTcp,
    #[value(name = "object-store")]
    ObjectStore,
}

impl From<ShuffleModeArg> for brisk_exec::ShuffleMode {
    fn from(value: ShuffleModeArg) -> Self {
        match value {
            ShuffleModeArg::Auto => brisk_exec::ShuffleMode::Auto,
            ShuffleModeArg::DirectTcp => brisk_exec::ShuffleMode::DirectTcp,
            ShuffleModeArg::ObjectStore => brisk_exec::ShuffleMode::ObjectStore,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProvisionerKind {
    Manual,
    Webhook,
}

#[derive(Debug, Default, Args)]
pub struct ExecutionArgs {
    /// Number of morsel execution driver threads (env: BRISK_THREADS)
    #[arg(help_heading = "Execution & Output", long, value_name = "N")]
    pub threads: Option<usize>,
    /// Per-query execution memory limit (e.g. 512MiB, 4GiB; env: BRISK_MEMORY_LIMIT)
    #[arg(help_heading = "Execution & Output", long, value_name = "SIZE")]
    pub memory_limit: Option<ByteSize>,
    /// Disposable scratch space for cache, operator spill, and server query results.
    /// The server clears its previous results at startup (env: BRISK_SCRATCH_DIR).
    #[arg(help_heading = "Execution & Output", long, value_name = "DIR")]
    pub scratch_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Args)]
pub struct ObjectCacheArgs {
    /// Local object-cache directory (env: BRISK_CACHE_DIR)
    #[arg(help_heading = "Execution & Output", long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,
    /// Disk cache capacity (e.g. 1GiB, 10GiB; env: BRISK_CACHE_DISK)
    #[arg(help_heading = "Execution & Output", long, value_name = "SIZE")]
    pub cache_disk: Option<ByteSize>,
    /// In-memory cache capacity (e.g. 256MiB, 2GiB; env: BRISK_CACHE_MEMORY)
    #[arg(help_heading = "Execution & Output", long, value_name = "SIZE")]
    pub cache_memory: Option<ByteSize>,
}

#[derive(Args)]
pub struct SqlArgs {
    /// Write a starter workspace (default: ./Briskfile), then exit.
    #[arg(help_heading = "Workspace & Data", long, num_args=0..=1, value_name="PATH", default_missing_value="Briskfile", conflicts_with_all=["file", "command", "sql", "warehouse", "workspace", "endpoint", "no_workspace"])]
    pub init_workspace: Option<PathBuf>,
    /// Read a declarative workspace from a file or URI (env: BRISK_WORKSPACE).
    #[arg(
        help_heading = "Workspace & Data",
        short = 'w',
        long,
        value_name = "FILE"
    )]
    pub workspace: Option<String>,
    /// Disable automatic Briskfile discovery.
    #[arg(help_heading = "Workspace & Data", long)]
    pub no_workspace: bool,

    /// Use a local .brisk database, a local directory, or a remote warehouse URI (env:
    /// BRISK_WAREHOUSE)
    #[arg(
        help_heading = "Workspace & Data",
        long,
        alias = "database",
        value_name = "DIR_OR_URI"
    )]
    pub warehouse: Option<String>,

    /// Remote coordinator HTTP(S) endpoint for ad-hoc remote execution (env: BRISK_ENDPOINT)
    #[arg(help_heading = "Network & Auth", long, value_name = "URL")]
    pub endpoint: Option<String>,
    /// Bearer token for remote coordinator authentication (env: BRISK_TOKEN)
    #[arg(
        help_heading = "Network & Auth",
        long,
        value_name = "TOKEN",
        conflicts_with = "token_file",
        allow_hyphen_values = true
    )]
    pub token: Option<String>,
    /// Path to file containing bearer token (env: BRISK_TOKEN_FILE)
    #[arg(
        help_heading = "Network & Auth",
        long,
        value_name = "PATH",
        conflicts_with = "token"
    )]
    pub token_file: Option<PathBuf>,
    #[command(flatten)]
    pub common: ExecutionArgs,
    #[command(flatten)]
    pub cache: ObjectCacheArgs,
    /// Output format (defaults to box in an interactive terminal and table otherwise)
    #[arg(help_heading = "Execution & Output", long, value_enum)]
    pub format: Option<OutputFormat>,
    /// Print logical, optimized, and physical plans
    #[arg(help_heading = "Execution & Output", long)]
    pub explain: bool,
    /// Print white-box operator execution profile
    #[arg(help_heading = "Execution & Output", long)]
    pub profile: bool,
    /// Execute SQL non-interactively and exit
    #[arg(
        help_heading = "Execution & Output",
        short = 'c',
        long = "command",
        value_name = "SQL",
        conflicts_with = "sql",
        allow_hyphen_values = true
    )]
    pub command: Option<String>,
    /// Execute statements from a SQL script and exit
    #[arg(help_heading = "Execution & Output", short = 'f', long = "file", value_name = "PATH", conflicts_with_all = ["command", "sql"])]
    pub file: Option<PathBuf>,
    /// Positional SQL statement to execute non-interactively (alternative to -c/--command)
    #[arg(value_name = "SQL", conflicts_with = "command")]
    pub sql: Option<String>,
}

#[derive(Args)]
pub struct ServeArgs {
    /// Generate a temporary client token and print it once to stderr.
    #[arg(help_heading = "Network & Auth", long, conflicts_with_all = ["insecure_no_auth", "token", "token_file"])]
    pub dev_token: bool,
    /// Explicitly serve without client authentication (env: BRISK_INSECURE_NO_AUTH).
    #[arg(help_heading = "Network & Auth", long)]
    pub insecure_no_auth: bool,
    /// Internal worker RPC credential file (env: BRISK_CLUSTER_TOKEN_FILE).
    #[arg(help_heading = "Network & Auth", long, value_name = "PATH")]
    pub cluster_token_file: Option<PathBuf>,
    /// Read a declarative workspace from a file or URI (env: BRISK_WORKSPACE).
    #[arg(
        help_heading = "Workspace & Data",
        short = 'w',
        long,
        value_name = "FILE"
    )]
    pub workspace: Option<String>,

    /// Optional local .brisk database, local directory, or remote URI warehouse root
    /// to auto-discover on startup and use as the default `CREATE TABLE` location (env:
    /// BRISK_WAREHOUSE)
    #[arg(value_name = "WAREHOUSE")]
    pub warehouse: Option<String>,
    /// Permit SQL and API access to all local filesystem paths (env: BRISK_ALLOW_LOCAL_PATHS).
    #[arg(help_heading = "Workspace & Data", long)]
    pub allow_local_paths: bool,
    /// Allow a specific CORS origin. Repeat the option or separate origins with commas.
    #[arg(help_heading = "Network & Auth", long, value_delimiter = ',')]
    pub cors_allow_origin: Vec<String>,
    /// Explicit server TOML configuration file (env: BRISK_SERVER_CONFIG)
    #[arg(help_heading = "Workspace & Data", long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Automatically compact fragmented Iceberg tables while the server has zero active queries
    #[arg(hide = true, long)]
    pub auto_compact: bool,
    #[command(flatten)]
    pub cache: ObjectCacheArgs,
    /// Require bearer authorization on API routes (env: BRISK_TOKEN)
    #[arg(
        help_heading = "Network & Auth",
        long,
        value_name = "TOKEN",
        conflicts_with = "token_file",
        allow_hyphen_values = true
    )]
    pub token: Option<String>,
    /// Load required server bearer authorization from file (env: BRISK_TOKEN_FILE)
    #[arg(
        help_heading = "Network & Auth",
        long,
        value_name = "PATH",
        conflicts_with = "token"
    )]
    pub token_file: Option<PathBuf>,
    /// Default job execution deadline in seconds
    #[arg(help_heading = "Execution & Output", long, value_name = "SECONDS")]
    pub default_timeout_secs: Option<u64>,
    /// Default estimated scan byte limit (e.g. 10GiB; env: BRISK_DEFAULT_MAX_SCAN)
    #[arg(help_heading = "Execution & Output", long, value_name = "SIZE")]
    pub default_max_scan: Option<ByteSize>,
    /// HTTP API + Embedded Console bind address (default: 127.0.0.1:8080; env: BRISK_HTTP_ADDR)
    #[arg(
        help_heading = "Network & Auth",
        long,
        visible_alias = "listen",
        alias = "bind",
        value_name = "HOST:PORT"
    )]
    pub http: Option<String>,
    /// Adaptive scale-out scan threshold when warm workers exist (e.g. 64MiB; env:
    /// BRISK_SCALE_OUT_THRESHOLD)
    #[arg(help_heading = "Execution & Output", long, value_name = "SIZE")]
    pub scale_out_threshold: Option<ByteSize>,
    /// Distributed shuffle transfer strategy (default: auto)
    #[arg(help_heading = "Execution & Output", long, value_enum)]
    pub shuffle_mode: Option<ShuffleModeArg>,
    /// Optional object-store shuffle root URI (e.g. `s3://bucket/_brisk_shuffle`)
    #[arg(help_heading = "Execution & Output", long, value_name = "URI")]
    pub shuffle_uri: Option<String>,
    /// Maximum seconds to drain in-flight queries on SIGTERM/shutdown (default: 25; env:
    /// BRISK_DRAIN_TIMEOUT_SECS)
    #[arg(help_heading = "Execution & Output", long, value_name = "SECONDS")]
    pub drain_timeout_secs: Option<u64>,
    /// Self-exit cleanly with code 0 after being idle (0 active queries and jobs) for this many
    /// seconds (env: BRISK_IDLE_EXIT_SECS)
    #[arg(help_heading = "Execution & Output", long, value_name = "SECONDS")]
    pub idle_exit_secs: Option<u64>,
    /// Minimum warm workers in the pool (env: BRISK_MIN_WORKERS)
    #[arg(help_heading = "Worker Pool", long, value_name = "N")]
    pub min_workers: Option<usize>,
    /// Maximum workers in the pool (env: BRISK_MAX_WORKERS)
    #[arg(help_heading = "Worker Pool", long, value_name = "N")]
    pub max_workers: Option<usize>,
    /// Idle worker drain TTL in seconds (env: BRISK_IDLE_TTL_SECS)
    #[arg(help_heading = "Worker Pool", long, value_name = "SECONDS")]
    pub idle_ttl_secs: Option<u64>,
    /// Worker provisioning backend (default: manual; env: BRISK_PROVISIONER)
    #[arg(help_heading = "Worker Pool", long, value_enum)]
    pub provisioner: Option<ProvisionerKind>,
    /// Provisioner webhook URL (required when --provisioner webhook)
    #[arg(help_heading = "Worker Pool", long, value_name = "URL")]
    pub provisioner_webhook: Option<String>,
    /// Optional Bearer token for --provisioner webhook (env: BRISK_PROVISIONER_WEBHOOK_TOKEN)
    #[arg(
        help_heading = "Worker Pool",
        long,
        value_name = "TOKEN",
        allow_hyphen_values = true
    )]
    pub provisioner_webhook_token: Option<String>,
    #[command(flatten)]
    pub common: ExecutionArgs,
}

#[derive(Args)]
pub struct WorkerArgs {
    /// Internal worker RPC credential file (env: BRISK_CLUSTER_TOKEN_FILE).
    #[arg(help_heading = "Network & Auth", long, value_name = "PATH")]
    pub cluster_token_file: Option<PathBuf>,
    /// Explicit server TOML configuration file (env: BRISK_SERVER_CONFIG)
    #[arg(help_heading = "Workspace & Data", long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Optional single local scratch directory (derives `<DIR>/cache` and `<DIR>/spill` when
    /// unset; env: BRISK_SCRATCH_DIR; omitting keeps local disk untouched for
    /// `readOnlyRootFilesystem: true`)
    #[arg(help_heading = "Execution & Output", long, value_name = "DIR")]
    pub scratch_dir: Option<PathBuf>,
    #[command(flatten)]
    pub cache: ObjectCacheArgs,
    /// Coordinator HTTP(S) URL for worker registration (env: BRISK_COORDINATOR_URL)
    #[arg(help_heading = "Network & Auth", long, value_name = "URL")]
    pub join: Option<String>,
    /// Worker TCP listener (0.0.0.0:0 with cluster credentials, loopback for local unauthenticated
    /// use).
    #[arg(help_heading = "Network & Auth", long, value_name = "HOST:PORT")]
    pub direct_bind: Option<String>,
    /// Worker RPC address advertised to the cluster (defaults to the coordinator-facing address).
    #[arg(help_heading = "Network & Auth", long, value_name = "HOST:PORT")]
    pub advertise: Option<String>,
    /// Self-exit cleanly after being idle with 0 active stages for this many seconds (env:
    /// BRISK_IDLE_EXIT_SECS)
    #[arg(help_heading = "Execution & Output", long, value_name = "SECONDS")]
    pub idle_exit_secs: Option<u64>,
    /// Maximum seconds to drain in-flight stages on SIGTERM (default: 25; env:
    /// BRISK_DRAIN_TIMEOUT_SECS)
    #[arg(help_heading = "Execution & Output", long, value_name = "SECONDS")]
    pub drain_timeout_secs: Option<u64>,
    /// Bearer token for coordinator authentication (env: BRISK_TOKEN)
    #[arg(
        help_heading = "Network & Auth",
        long,
        value_name = "TOKEN",
        conflicts_with = "token_file",
        allow_hyphen_values = true
    )]
    pub token: Option<String>,
    /// Path to file containing coordinator bearer token (env: BRISK_TOKEN_FILE)
    #[arg(
        help_heading = "Network & Auth",
        long,
        value_name = "PATH",
        conflicts_with = "token"
    )]
    pub token_file: Option<PathBuf>,
    /// Unique worker identifier
    #[arg(help_heading = "Worker Pool", long, value_name = "WORKER_ID")]
    pub id: Option<String>,
    /// Number of morsel driver threads on this worker (env: BRISK_THREADS)
    #[arg(help_heading = "Execution & Output", long, value_name = "N")]
    pub threads: Option<usize>,
    /// Per-query execution memory limit (e.g. 1GiB; env: BRISK_MEMORY_LIMIT)
    #[arg(help_heading = "Execution & Output", long, value_name = "SIZE")]
    pub memory_limit: Option<ByteSize>,
}

impl std::fmt::Debug for SqlArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqlArgs").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ServeArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeArgs").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for WorkerArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerArgs").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positional_brisk_and_local_directory_open_a_warehouse() {
        let dir = std::env::temp_dir().join(brisk_io::new_run_id());
        std::fs::create_dir_all(&dir).unwrap();
        let dir_name = dir.to_str().unwrap();
        let missing = dir.join("new database.brisk");
        let missing = missing.to_str().unwrap();
        let existing = dir.join("already.brisk");
        std::fs::write(&existing, []).unwrap();
        let existing = existing.to_str().unwrap();
        let parse_sql = |args: &[&str]| {
            let Command::Sql(sql) = parse_cli_from(args.iter().copied()).unwrap().command else {
                panic!("Expected SQL command");
            };
            sql
        };
        for location in [missing, existing, dir_name] {
            assert_eq!(
                parse_sql(&["brisk", location]).warehouse.as_deref(),
                Some(location)
            );
            let flag = parse_sql(&["brisk", location, "-c", "SELECT 1"]);
            assert_eq!(flag.warehouse.as_deref(), Some(location));
            assert_eq!(flag.command.as_deref(), Some("SELECT 1"));
            let file = parse_sql(&["brisk", location, "-f", "setup.sql"]);
            assert_eq!(file.file.unwrap(), std::path::Path::new("setup.sql"));
            let positional = parse_sql(&["brisk", location, "SELECT 2"]);
            assert_eq!(positional.sql.as_deref(), Some("SELECT 2"));
        }
        let explicit = parse_sql(&["brisk", "sql", "--database", missing, "SELECT 3"]);
        assert_eq!(explicit.warehouse.as_deref(), Some(missing));
        let select = parse_sql(&["brisk", "SELECT * FROM app.brisk"]);
        assert_eq!(select.sql.as_deref(), Some("SELECT * FROM app.brisk"));
        assert!(select.warehouse.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn serve_listen_aliases() {
        for flag in ["--http", "--listen", "--bind"] {
            let Command::Serve(args) = parse_cli_from(["brisk", "serve", flag, "localhost:0"])
                .unwrap()
                .command
            else {
                panic!("Expected serve command");
            };
            assert_eq!(args.http.as_deref(), Some("localhost:0"));
        }
    }

    #[test]
    fn positional_sample_warehouses_and_calls_parse() {
        let warehouse = "sample://tpch?sf=0.01";
        let call = "CALL tpch(6)";
        let cli = parse_cli_from(["brisk", warehouse, call]).unwrap();
        let Command::Sql(args) = cli.command else {
            panic!("Expected SQL command");
        };
        assert_eq!(args.warehouse.as_deref(), Some(warehouse));
        assert_eq!(args.sql.as_deref(), Some(call));

        for sql in [
            call,
            "sample://tpch?sf= 0.01",
            " sample://tpch",
            "sample://tpch\t",
        ] {
            let cli = parse_cli_from(["brisk", sql]).unwrap();
            let Command::Sql(args) = cli.command else {
                panic!("Expected SQL command");
            };
            assert!(args.warehouse.is_none(), "{sql:?}");
            assert_eq!(args.sql.as_deref(), Some(sql));
        }

        let cli = parse_cli_from(["brisk", "serve", warehouse]).unwrap();
        let Command::Serve(args) = cli.command else {
            panic!("Expected serve command");
        };
        assert_eq!(args.warehouse.as_deref(), Some(warehouse));
    }

    #[test]
    fn positional_sql_and_warehouse_flags_parse() {
        let cli = parse_cli_from(["brisk", "SELECT 1 AS a", "--format", "json"]).unwrap();
        match cli.command {
            Command::Sql(args) => {
                assert_eq!(args.sql.as_deref(), Some("SELECT 1 AS a"));
                assert!(args.command.is_none());
                assert_eq!(args.format, Some(OutputFormat::Json));
            }
            other => panic!("expected Sql command, got {other:?}"),
        }

        let cli2 = parse_cli_from(["brisk", "sql", "SELECT 2"]).unwrap();
        match cli2.command {
            Command::Sql(args) => {
                assert_eq!(args.sql.as_deref(), Some("SELECT 2"));
            }
            other => panic!("expected Sql command, got {other:?}"),
        }

        for fmt_flag in ["jsonl", "ndjson"] {
            let cli_jl = parse_cli_from(["brisk", "SELECT 1 AS a", "--format", fmt_flag]).unwrap();
            match cli_jl.command {
                Command::Sql(args) => {
                    assert_eq!(args.format, Some(OutputFormat::Jsonl));
                }
                other => panic!("expected Sql command for --format {fmt_flag}, got {other:?}"),
            }
            assert_eq!(OutputFormat::parse(fmt_flag).unwrap(), OutputFormat::Jsonl);
        }

        let serve = parse_cli_from([
            "brisk",
            "serve",
            "s3://my-bucket/lake",
            "--auto-compact",
            "--provisioner",
            "manual",
            "--scale-out-threshold",
            "64MiB",
        ])
        .unwrap();
        match serve.command {
            Command::Serve(args) => {
                assert_eq!(args.warehouse.as_deref(), Some("s3://my-bucket/lake"));
                assert!(args.auto_compact);
                assert_eq!(args.provisioner, Some(ProvisionerKind::Manual));
                assert_eq!(args.scale_out_threshold, Some(ByteSize(64 << 20)));
            }
            other => panic!("expected Serve command, got {other:?}"),
        }
    }
}
