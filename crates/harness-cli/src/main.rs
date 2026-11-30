//! `masse` — an AI coding harness with a TUI and an HTTP/WebSocket server,
//! both sharing one persisted `session.csv`.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("masse only supports Linux and macOS");

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use harness_core::{
    build_lean_system_prompt, build_system_prompt, format_cost, format_tokens, Agent, AgentConfig,
    AgentEvent, AgentHandle, MockProvider, OpenAiProvider, ProjectContext, Provider,
    DEFAULT_COMPACT_AT_PERCENT,
};
use harness_server::AppState;
use harness_session::{
    friction::{self, Category, Report},
    Event, SessionManager,
};
use harness_tools::skill_tools::SkillTool;
use harness_tools::{builtin_registry, ToolContext};
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast;

mod config;
use config::ConfigAction;

const DEFAULT_BASE_URL: &str = "https://api.deepseek.com/v1";
const DEFAULT_MODEL: &str = "deepseek-chat";

const OPENCODE_GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
const OPENCODE_GO_MODEL: &str = "deepseek-v4.1-flash";
/// Console API keys (Go and pay-as-you-go) all start like this.
const OPENCODE_KEY_PREFIX: &str = "oc_sk_";

/// Ollama's OpenAI-compatible endpoint. It needs no API key.
const OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434/v1";

/// Local models are slow: a 4B model prefilling a 38k-token prompt can take
/// minutes, so the 120 s cloud default would time out on the first turn.
const LOCAL_REQUEST_TIMEOUT: u64 = 600;

/// Profiles that work with only `provider` and `api_key`: the endpoint and a
/// default model are built in. A value in the config file still wins. `None`
/// for the model means the user must choose one (Ollama serves whatever was
/// pulled locally, so there is no sensible default).
const KNOWN_PROFILES: &[(&str, &str, Option<&str>)] = &[
    ("opencode-go", OPENCODE_GO_BASE_URL, Some(OPENCODE_GO_MODEL)),
    (
        "opencode",
        "https://opencode.ai/inference/openai/v1",
        Some(OPENCODE_GO_MODEL),
    ),
    ("ollama", OLLAMA_BASE_URL, None),
];

/// Built-in `(base_url, model)` defaults for a profile name.
fn known_profile(name: &str) -> Option<(&'static str, Option<&'static str>)> {
    KNOWN_PROFILES
        .iter()
        .find(|(profile, _, _)| *profile == name)
        .map(|(_, base_url, model)| (*base_url, *model))
}

/// Whether `base_url` points at this machine. Loopback servers (Ollama, LM
/// Studio, vLLM) accept unauthenticated requests, so they need no API key.
fn is_local_endpoint(base_url: &str) -> bool {
    url::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host().map(|host| host.to_string()))
        .is_some_and(|host| {
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .map_or(host == "localhost", |ip| ip.is_loopback())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_profiles_bundle_an_endpoint_and_a_model() {
        let (base_url, model) = known_profile("opencode-go").unwrap();
        assert_eq!(base_url, "https://opencode.ai/inference/go/openai/v1");
        assert_eq!(model, Some("deepseek-v4.1-flash"));
        assert!(known_profile("opencode").is_some());
        // Ollama has a built-in endpoint but no default model.
        let (base_url, model) = known_profile("ollama").unwrap();
        assert_eq!(base_url, OLLAMA_BASE_URL);
        assert_eq!(model, None);
        // Ordinary profiles still rely on the config file.
        assert!(known_profile("deepseek").is_none());
    }

    #[test]
    fn only_loopback_endpoints_are_local() {
        for url in [
            "http://127.0.0.1:11434/v1",
            "http://localhost:1234/v1",
            "http://[::1]:8080/v1",
        ] {
            assert!(is_local_endpoint(url), "{url} should be local");
        }
        for url in [
            "https://api.deepseek.com/v1",
            "http://192.168.1.20:11434/v1",
        ] {
            assert!(!is_local_endpoint(url), "{url} should not be local");
        }
    }

    fn try_resolve_from(args: &[&str]) -> Result<Resolved> {
        let matches = Cli::command().get_matches_from(args);
        let cli = Cli::from_arg_matches(&matches).unwrap();
        resolve(&cli, &matches)
    }

    fn resolve_from(args: &[&str]) -> Resolved {
        try_resolve_from(args).unwrap()
    }

    /// A path that does not exist, so the tests see an empty config. Tests that
    /// write must use [`temp_config`] instead: they run in parallel.
    fn absent_config() -> String {
        std::env::temp_dir()
            .join(format!("masse-resolve-test-{}", std::process::id()))
            .join("config")
            .display()
            .to_string()
    }

    /// A private, empty config path for a test that writes to it.
    fn temp_config(name: &str) -> String {
        let dir =
            std::env::temp_dir().join(format!("masse-resolve-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("config").display().to_string()
    }

    #[test]
    fn an_opencode_console_key_alone_selects_go() {
        let config = absent_config();
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--api-key",
            "oc_sk_test",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.base_url, OPENCODE_GO_BASE_URL);
        assert_eq!(resolved.model, OPENCODE_GO_MODEL);

        // An explicit model is kept.
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--api-key",
            "oc_sk_test",
            "--model",
            "glm-5.3",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.base_url, OPENCODE_GO_BASE_URL);
        assert_eq!(resolved.model, "glm-5.3");

        // Any explicit endpoint or profile wins over the inference.
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--api-key",
            "oc_sk_test",
            "--base-url",
            "https://example.test/v1",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.base_url, "https://example.test/v1");
        assert_eq!(resolved.model, DEFAULT_MODEL);

        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--api-key",
            "oc_sk_test",
            "--provider",
            "deepseek",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn the_ollama_profile_works_without_a_key() {
        let config = absent_config();
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--provider",
            "ollama",
            "--model",
            "qwen3.5:4b",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.base_url, OLLAMA_BASE_URL);
        assert_eq!(resolved.model, "qwen3.5:4b");
        assert!(resolved.api_key.is_none());
        assert!(resolved.keyless);
    }

    #[test]
    fn a_local_profile_gets_a_longer_request_timeout() {
        let config = absent_config();
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--provider",
            "ollama",
            "--model",
            "qwen3.5:4b",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.request_timeout, LOCAL_REQUEST_TIMEOUT);

        // An explicit flag still wins, and a remote endpoint keeps 120 s.
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--provider",
            "ollama",
            "--model",
            "qwen3.5:4b",
            "--request-timeout",
            "30",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.request_timeout, 30);

        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--api-key",
            "sk-test",
            "--base-url",
            "https://example.test/v1",
            "-C",
            ".",
        ]);
        assert_eq!(resolved.request_timeout, 120);
    }

    #[test]
    fn a_profile_can_turn_on_the_lean_prompt() {
        let config = temp_config("lean");
        config::set(Path::new(&config), "ollama.lean_prompt", "true").unwrap();
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--provider",
            "ollama",
            "--model",
            "qwen3.5:4b",
            "-C",
            ".",
        ]);
        assert!(resolved.lean_prompt);

        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--provider",
            "deepseek",
            "--api-key",
            "sk-test",
            "-C",
            ".",
        ]);
        assert!(!resolved.lean_prompt);
    }

    #[test]
    fn the_ollama_profile_asks_for_a_model() {
        let config = absent_config();
        let err = try_resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--provider",
            "ollama",
            "-C",
            ".",
        ])
        .unwrap_err()
        .to_string();
        assert!(err.contains("--model"), "{err}");
    }

    #[test]
    fn an_explicit_local_endpoint_needs_no_key() {
        let config = absent_config();
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--base-url",
            "http://127.0.0.1:11434/v1",
            "--model",
            "gemma3:1b",
            "-C",
            ".",
        ]);
        assert!(resolved.keyless);
        assert_eq!(resolved.model, "gemma3:1b");
    }

    #[test]
    fn a_local_profile_ignores_an_inherited_key() {
        let config = temp_config("inherited-key");
        // A shared top-level key must not be sent to a local server, and must
        // not make masse think it is talking to a remote provider.
        config::set(Path::new(&config), "api_key", "oc_sk_inherited").unwrap();
        let resolved = resolve_from(&[
            "masse",
            "--config-file",
            &config,
            "--provider",
            "ollama",
            "--model",
            "qwen3.5:4b",
            "-C",
            ".",
        ]);
        assert!(resolved.keyless);
        assert!(resolved.api_key.is_none());
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "masse",
    version,
    about = "An AI coding harness (TUI + server) that shares one session.csv",
    long_about = None,
)]
struct Cli {
    /// Project working directory. All tool paths are confined to it.
    #[arg(long, short = 'C', default_value = ".")]
    workspace: PathBuf,

    /// Use one exact CSV instead of the managed sessions under `.masse/sessions/`.
    #[arg(long, conflicts_with_all = ["new", "resume"])]
    session: Option<PathBuf>,

    /// Start a new session instead of resuming the workspace's current one.
    #[arg(long, conflicts_with = "resume")]
    new: bool,

    /// Resume a session by id, or `last` for the most recent one.
    #[arg(long, value_name = "ID")]
    resume: Option<String>,

    /// Compact the model context at this percentage of the context window.
    /// The full conversation is always kept in session.csv. 0 disables it.
    #[arg(long, default_value_t = DEFAULT_COMPACT_AT_PERCENT, value_name = "PERCENT", env = "MASSE_COMPACT_AT")]
    compact_at: u64,

    /// Run the terminal UI (default).
    #[arg(long, conflicts_with = "serve")]
    tui: bool,

    /// Run the HTTP/WebSocket server instead of the terminal UI.
    #[arg(long, conflicts_with = "tui")]
    serve: bool,

    /// Address to bind in serve mode.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Port to bind in serve mode.
    #[arg(long, default_value_t = 7001)]
    port: u16,

    /// Model id passed to the provider. Defaults to the config file, then
    /// `deepseek-chat`.
    #[arg(long, env = "MASSE_MODEL")]
    model: Option<String>,

    /// OpenAI-compatible base URL (no trailing /chat/completions needed).
    /// Defaults to the config file, then `https://api.deepseek.com/v1`.
    #[arg(long, env = "MASSE_BASE_URL")]
    base_url: Option<String>,

    /// Named provider profile from the config file (its `base_url`, `model` and
    /// `api_key`). Built in: `opencode-go`, `opencode`, `ollama`. Overrides the
    /// file's top-level `provider` key.
    #[arg(long, env = "MASSE_PROVIDER")]
    provider: Option<String>,

    /// API key. When absent (and --mock is not set) masse runs the mock
    /// provider, unless the endpoint is local (Ollama, LM Studio, vLLM).
    #[arg(long, env = "MASSE_API_KEY")]
    api_key: Option<String>,

    /// Read the API key from a file instead of passing it on the command line,
    /// which is visible to other users via `ps`. Suits containers and systemd
    /// (for example a mounted secret). Takes precedence over --api-key.
    #[arg(long, env = "MASSE_API_KEY_FILE", value_name = "PATH")]
    api_key_file: Option<PathBuf>,

    /// Configuration file. Defaults to <user config dir>/masse/config.
    #[arg(long, env = config::CONFIG_FILE_ENV, value_name = "PATH")]
    config_file: Option<PathBuf>,

    /// Force the offline mock provider.
    #[arg(long)]
    mock: bool,

    #[command(subcommand)]
    command: Option<Command>,

    /// Bialet binary to invoke.
    #[arg(long, env = "MASSE_BIALET_BIN", default_value = "bialet")]
    bialet_bin: String,

    /// Directory with Bialet/Wren documentation for the bialet_docs tool.
    #[arg(long, env = "MASSE_BIALET_DOCS")]
    bialet_docs: Option<PathBuf>,

    /// Default timeout for external commands, in seconds.
    #[arg(long, default_value_t = 30)]
    timeout: u64,

    /// Maximum tool iterations per user turn (safety cap).
    #[arg(long, default_value_t = 120)]
    max_iterations: usize,

    /// Disable the automatic git commit after every turn.
    #[arg(long)]
    no_auto_commit: bool,

    /// After each auto-commit, `git push origin HEAD` (the remote's hook
    /// deploys). Ignored when --no-auto-commit is set.
    #[arg(long, env = "MASSE_AUTO_PUSH")]
    auto_push: bool,

    /// Show the full log (tool calls, results, retries, intermediate messages).
    /// This is the default; the flag is accepted so existing invocations keep
    /// working. Use `--user-mode` to collapse the output.
    #[arg(long, conflicts_with = "user_mode")]
    debug: bool,

    /// Collapse each turn to the question the model asks and its final summary,
    /// hiding tool calls, results, retries and intermediate narration.
    #[arg(long, env = "MASSE_USER_MODE")]
    user_mode: bool,

    /// Sampling temperature.
    #[arg(long, default_value_t = 0.2)]
    temperature: f32,

    /// Retries per model call for transient provider errors (0 disables).
    #[arg(long, default_value_t = 3)]
    max_retries: usize,

    /// Base delay for the retry backoff, in milliseconds.
    #[arg(long, default_value_t = 800)]
    retry_delay_ms: u64,

    /// Price for prompt (input) tokens in USD per million, overriding the
    /// built-in table. Pair it with --price-output for a fully custom model.
    #[arg(long, env = "MASSE_PRICE_INPUT")]
    price_input: Option<f64>,

    /// Price for completion (output) tokens in USD per million, overriding the
    /// built-in table.
    #[arg(long, env = "MASSE_PRICE_OUTPUT")]
    price_output: Option<f64>,

    /// Per-request provider timeout, in seconds. Prevents a hung endpoint from
    /// freezing a turn. Local endpoints default to 600 s unless set explicitly.
    #[arg(long, default_value_t = 120)]
    request_timeout: u64,

    /// Omit the embedded Bialet and Wren guides from the system prompt and use
    /// the `bialet_docs` tool instead. Makes the ~38k-token prompt small enough
    /// for local models with a limited context window.
    #[arg(long, env = "MASSE_LEAN_PROMPT")]
    lean_prompt: bool,

    /// Extra initial prompt file appended to the system prompt (for example a
    /// framework's AI prompt such as Bialet's docs/ai-prompt.md). Relative paths
    /// resolve against the workspace.
    #[arg(long, env = "MASSE_PROMPT_FILE")]
    prompt_file: Option<PathBuf>,

    /// Print the resolved configuration and exit without starting a front end.
    #[arg(long)]
    print_config: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Read or write the persistent user configuration.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// List, create, rename or archive conversations.
    Sessions {
        #[command(subcommand)]
        action: SessionsAction,
    },
    /// Show the Bialet friction log mined from session logs.
    ///
    /// The log records where the model tripped while building a Bialet app:
    /// failed syntax checks, red tests, docs misses and runtime errors. It is
    /// regenerated from `.masse/sessions/*/session.csv`, never hand-edited.
    Friction {
        /// Write a portable copy instead of refreshing `.masse/friction.md`.
        #[arg(long)]
        export: bool,
        /// Print the report to stdout instead of writing a file.
        #[arg(long, conflicts_with = "export")]
        print: bool,
        /// Where to write the export (default: `friction-YYYYMMDD.md` in the
        /// workspace).
        #[arg(long, short = 'o', requires = "export")]
        output: Option<PathBuf>,
        /// Report one session id instead of every managed session.
        #[arg(long, value_name = "ID")]
        id: Option<String>,
        /// Only failures first seen on or after this date (YYYY-MM-DD).
        #[arg(long)]
        since: Option<String>,
        /// Only one category: syntax, tests, runtime, docs, other.
        #[arg(long)]
        category: Option<String>,
        /// Include sessions in `.masse/archive/` (published drafts).
        #[arg(long)]
        include_archived: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SessionsAction {
    /// List sessions in this workspace, most recently active first.
    List,
    /// Create a session and make it the current one.
    New {
        /// Optional title; otherwise it is derived from the first message.
        title: Option<String>,
    },
    /// Make an existing session current.
    Open {
        /// Session id, or `last`.
        id: String,
    },
    /// Give a session a title (appended to its log).
    Rename {
        /// Session id, or `last`.
        id: String,
        title: String,
    },
    /// Move a session out of the picker. The log is kept, never deleted.
    Archive {
        /// Session id, or `last`.
        id: String,
    },
}

/// Provider settings after layering the config file, the environment and the
/// command line (lowest to highest precedence).
#[derive(Debug)]
struct Resolved {
    base_url: String,
    model: String,
    api_key: Option<String>,
    /// Where the key came from, for `--print-config`.
    api_key_source: String,
    /// True when the endpoint needs no key (local server such as Ollama), so a
    /// missing key must not fall back to the mock provider.
    keyless: bool,
    /// Effective per-request timeout; longer for local models.
    request_timeout: u64,
    /// Drop the embedded Bialet/Wren guides from the system prompt.
    lean_prompt: bool,
    /// The profile in effect, if any.
    profile: Option<String>,
    config_path: Option<PathBuf>,
    config_loaded: bool,
}

fn from_flag(matches: &clap::ArgMatches, id: &str) -> bool {
    matches.value_source(id) == Some(ValueSource::CommandLine)
}

/// The mock provider is the fallback only when there is no key *and* the
/// endpoint does not accept unauthenticated requests (local servers do).
fn uses_mock(cli: &Cli, resolved: &Resolved) -> bool {
    cli.mock || (resolved.api_key.is_none() && !resolved.keyless)
}

fn from_env(matches: &clap::ArgMatches, id: &str) -> bool {
    matches.value_source(id) == Some(ValueSource::EnvVariable)
}

/// Resolve the provider settings. A flag beats an env var, an env var beats the
/// config file, and within one layer a key *file* beats a bare key value (the
/// file is the deployment-safe choice).
fn resolve(cli: &Cli, matches: &clap::ArgMatches) -> Result<Resolved> {
    let config_path = config::path(cli.config_file.as_deref());
    let file = match &config_path {
        Some(p) => config::load(p)?,
        None => config::Config::default(),
    };

    // An explicit --provider/MASSE_PROVIDER wins over the file's `provider` key.
    let profile = cli.provider.clone().or_else(|| file.provider.clone());
    let selected = file.resolve(profile.as_deref());
    let known = profile.as_deref().and_then(known_profile);
    let lean_prompt = cli.lean_prompt || selected.lean_prompt.unwrap_or(false);

    let (mut api_key, api_key_source) = if from_flag(matches, "api_key_file") {
        let p = cli.api_key_file.clone().unwrap_or_default();
        (
            Some(read_key_file(&p)?),
            format!("--api-key-file {}", p.display()),
        )
    } else if from_flag(matches, "api_key") {
        (cli.api_key.clone(), "--api-key".to_string())
    } else if from_env(matches, "api_key_file") {
        let p = cli.api_key_file.clone().unwrap_or_default();
        (
            Some(read_key_file(&p)?),
            format!("MASSE_API_KEY_FILE {}", p.display()),
        )
    } else if from_env(matches, "api_key") {
        (cli.api_key.clone(), "MASSE_API_KEY".to_string())
    } else if selected.api_key.is_some() {
        let where_ = match &profile {
            Some(p) => format!("config file [{p}]"),
            None => "config file".to_string(),
        };
        (selected.api_key, where_)
    } else {
        (None, "none".to_string())
    };

    // An OpenCode Console key (`oc_sk_…`) with no endpoint or profile chosen
    // means the user intended Console. Default to the Go endpoint; an explicit
    // base URL, model or profile always wins.
    let console_key = profile.is_none()
        && cli.base_url.is_none()
        && selected.base_url.is_none()
        && api_key
            .as_deref()
            .is_some_and(|key| key.starts_with(OPENCODE_KEY_PREFIX));

    let base_url = cli
        .base_url
        .clone()
        .or(selected.base_url)
        .or_else(|| known.map(|(base_url, _)| base_url.to_string()))
        .unwrap_or_else(|| {
            if console_key {
                OPENCODE_GO_BASE_URL.to_string()
            } else {
                DEFAULT_BASE_URL.to_string()
            }
        });

    // A known profile without a built-in model (Ollama) cannot guess one:
    // whatever was pulled locally is the right answer. Fail loudly instead of
    // silently sending a DeepSeek model id to a local server.
    let configured_model = cli.model.clone().or(selected.model.clone());
    if configured_model.is_none() && known.is_some() && known.and_then(|(_, m)| m).is_none() {
        let name = profile.as_deref().unwrap_or_default();
        bail!(
            "provider `{name}` needs a model: pass --model or set {name}.model in the config file"
        );
    }
    let model = configured_model
        .or_else(|| known.and_then(|(_, model)| model).map(str::to_string))
        .or_else(|| console_key.then(|| OPENCODE_GO_MODEL.to_string()))
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    // Loopback endpoints and Ollama need no key. Drop a key inherited from the
    // top-level config instead of sending it to a local server; an explicit
    // --api-key/MASSE_API_KEY still wins, for local gateways that want one.
    let explicit_key = from_flag(matches, "api_key_file")
        || from_flag(matches, "api_key")
        || from_env(matches, "api_key_file")
        || from_env(matches, "api_key");
    let keyless = profile.as_deref() == Some("ollama") || is_local_endpoint(&base_url);
    if keyless && !explicit_key {
        api_key = None;
    }

    let request_timeout = if !from_flag(matches, "request_timeout") && keyless {
        LOCAL_REQUEST_TIMEOUT
    } else {
        cli.request_timeout
    };

    if let Some(key) = &api_key {
        if key.trim().is_empty() {
            bail!("API key is empty (use --mock to run offline)");
        }
    }

    Ok(Resolved {
        base_url,
        model,
        api_key,
        api_key_source,
        keyless,
        request_timeout,
        lean_prompt,
        profile,
        config_path,
        config_loaded: file.loaded,
    })
}

fn read_key_file(path: &Path) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read API key file {}", path.display()))?;
    let key = raw.trim();
    if key.is_empty() {
        bail!("API key file {} is empty", path.display());
    }
    Ok(key.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("masse: error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches)?;

    // `masse config …` is workspace-independent: handle it before touching the
    // project so it works from anywhere (including before the first run).
    if let Some(Command::Config { action }) = &cli.command {
        return config::run(action, cli.config_file.clone()).await;
    }

    let resolved = resolve(&cli, &matches)?;

    let root = std::fs::canonicalize(&cli.workspace)
        .with_context(|| format!("cannot resolve workspace {}", cli.workspace.display()))?;
    if !root.is_dir() {
        bail!("workspace is not a directory: {}", root.display());
    }

    // `masse sessions …` only needs the workspace, not a provider.
    if let Some(Command::Sessions { action }) = &cli.command {
        if let Err(e) = harness_core::context::ensure_workspace_gitignore(&root).await {
            eprintln!("[masse] warning: could not update .gitignore: {e}");
        }
        return run_sessions(&root, action).await;
    }

    // Named sessions live under `.masse/sessions/`; `--session` keeps the old
    // escape hatch of pointing at an exact CSV.
    let explicit = cli.session.as_ref().map(|path| {
        if path.is_absolute() {
            path.clone()
        } else {
            root.join(path)
        }
    });
    let sessions = SessionManager::load(&root, explicit)
        .await
        .context("opening the session store")?;

    // `masse friction …` only needs the logs, not a provider or a front end.
    if let Some(Command::Friction {
        export,
        print,
        output,
        id,
        since,
        category,
        include_archived,
    }) = &cli.command
    {
        return run_friction(
            &sessions,
            *export,
            *print,
            output.as_deref(),
            id.as_deref(),
            since.as_deref(),
            category.as_deref(),
            *include_archived,
        )
        .await;
    }

    if cli.new {
        let info = sessions.create(None).await?;
        eprintln!("[masse] new session {}", info.id);
    } else if let Some(selector) = cli.resume.as_deref() {
        let info = sessions.open(selector).await?;
        eprintln!("[masse] resumed session {}", info.id);
    }
    let session_path = sessions.active_path().await;

    // Project context: AGENTS.md, skills, docs.
    let project = ProjectContext::load(&root, cli.bialet_docs.clone()).await;

    // Keep runtime state out of the user's Git history.
    if let Err(e) = harness_core::context::ensure_workspace_gitignore(&root).await {
        eprintln!("[masse] warning: could not update .gitignore: {e}");
    }

    // Human-readable runtime log: this is where errors and retries are written,
    // so there is always a place to see what the agent ran into.
    let runtime_log = root.join(".masse").join("masse.log");

    // Tools: built-ins plus one tool per discovered skill.
    let mut registry = builtin_registry();
    for skill in &project.skills {
        registry.register(Arc::new(SkillTool::new(skill.clone())));
    }
    let tool_names = registry.names();

    let mut ctx = ToolContext::new(&root);
    ctx.default_timeout = Duration::from_secs(cli.timeout);
    ctx.bialet_bin = cli.bialet_bin.clone();
    ctx.docs_dir = project.docs_dir.clone();
    let processes = ctx.processes.clone();

    // Provider.
    let provider: Arc<dyn Provider> = if uses_mock(&cli, &resolved) {
        if !cli.mock {
            eprintln!(
                "[masse] no API key set; using the offline mock provider \
                 (set one with `masse config set-api-key`, --api-key, --api-key-file or MASSE_API_KEY)"
            );
        }
        Arc::new(MockProvider::new())
    } else {
        Arc::new(OpenAiProvider::with_timeout(
            resolved.base_url.clone(),
            resolved.api_key.clone().unwrap_or_default(),
            resolved.model.clone(),
            Duration::from_secs(resolved.request_timeout),
        ))
    };

    let mut system_prompt = if resolved.lean_prompt {
        build_lean_system_prompt(&project, cli.show_full_log())
    } else {
        build_system_prompt(&project, cli.show_full_log())
    };
    if let Some(path) = &cli.prompt_file {
        let prompt_path = if path.is_absolute() {
            path.clone()
        } else {
            root.join(path)
        };
        let extra = std::fs::read_to_string(&prompt_path)
            .with_context(|| format!("cannot read prompt file {}", prompt_path.display()))?;
        system_prompt.push_str(&format!(
            "\n\n# Project-supplied initial prompt ({})\n\n",
            prompt_path.display()
        ));
        system_prompt.push_str(extra.trim());
        system_prompt.push('\n');
    }
    let config = AgentConfig {
        model: resolved.model.clone(),
        temperature: cli.temperature,
        max_iterations: cli.max_iterations,
        max_retries: cli.max_retries,
        retry_delay_ms: cli.retry_delay_ms,
        auto_commit: !cli.no_auto_commit,
        auto_push: cli.auto_push && !cli.no_auto_commit,
        system_prompt,
        price_input: cli.price_input,
        price_output: cli.price_output,
        compact_at_percent: cli.compact_at,
    };

    let session = sessions.active_store().await;
    let history = session.read_all().await?;
    let registry = Arc::new(registry);

    if cli.print_config {
        print_config(
            &cli,
            &resolved,
            &root,
            &runtime_log,
            &project,
            &tool_names,
            &sessions,
        )
        .await;
        return Ok(());
    }

    let agent = Agent::new(
        provider.clone(),
        registry.clone(),
        ctx,
        session.clone(),
        config,
    )
    .await
    .context("initializing agent")?;
    let handle = AgentHandle::spawn(agent, sessions.clone());

    // Subscribe a durable logger to every event, independent of the front end.
    spawn_event_logger(handle.subscribe(), runtime_log.clone());

    // Refresh the friction log when a turn ends, so it never lags far behind.
    spawn_friction_writer(handle.subscribe(), sessions.clone());

    let result = if !cli.serve {
        eprintln!(
            "[masse] TUI · provider={} model={} tools={} session={} log={}",
            provider.name(),
            resolved.model,
            tool_names.len(),
            session_path.display(),
            runtime_log.display()
        );
        let tui_config = harness_tui::TuiConfig {
            provider_name: provider.name().to_string(),
            model: resolved.model.clone(),
            session_path: session_path.display().to_string(),
            session_id: sessions.active_id().await,
            session_title: sessions
                .active_info()
                .await
                .map(|info| info.title)
                .unwrap_or_default(),
            tool_count: tool_names.len(),
            history,
            root: root.display().to_string(),
            debug: cli.show_full_log(),
        };
        harness_tui::run(tui_config, handle.clone()).await
    } else {
        let addr: SocketAddr = format!("{}:{}", cli.host, cli.port)
            .parse()
            .with_context(|| format!("invalid bind address {}:{}", cli.host, cli.port))?;
        eprintln!(
            "[masse] server · provider={} model={} tools={} session={} log={}",
            provider.name(),
            resolved.model,
            tool_names.len(),
            session_path.display(),
            runtime_log.display()
        );
        let state = AppState {
            handle: handle.clone(),
            sessions: sessions.clone(),
            tools: registry.clone(),
            provider_name: provider.name().to_string(),
            model: resolved.model.clone(),
            root: root.display().to_string(),
            log_path: Some(runtime_log.clone()),
            debug: cli.show_full_log(),
            turn: Arc::new(std::sync::Mutex::new(harness_server::TurnState::default())),
        };
        harness_server::serve(state, addr).await
    };

    // Kill any background process we started, then stop the actor cleanly.
    processes.stop_all().await;
    handle.shutdown();

    // Final sweep: catches turns that were cancelled or a run that was quit
    // mid-turn. Best effort — a report problem must not fail a good run.
    if let Err(e) = regenerate_friction(&sessions).await {
        eprintln!("[masse] warning: could not write the friction log: {e}");
    }
    result
}

impl Cli {
    /// The full log is shown unless `--user-mode` was requested. `--debug` is
    /// the default and is accepted so older invocations keep working.
    fn show_full_log(&self) -> bool {
        self.debug || !self.user_mode
    }
}

async fn print_config(
    cli: &Cli,
    resolved: &Resolved,
    root: &std::path::Path,
    runtime_log: &std::path::Path,
    project: &ProjectContext,
    tool_names: &[String],
    sessions: &SessionManager,
) {
    println!("workspace      : {}", root.display());
    println!(
        "session        : {} ({})",
        sessions.active_id().await,
        sessions.active_path().await.display()
    );
    println!("sessions dir   : {}", sessions.dir().display());
    println!("compact at     : {}%", cli.compact_at);
    println!("runtime log    : {}", runtime_log.display());
    let front = if cli.serve { "serve" } else { "tui" };
    println!("front end      : {front}");
    if cli.serve {
        println!("bind           : {}:{}", cli.host, cli.port);
    }
    println!(
        "provider       : {}",
        if uses_mock(cli, resolved) {
            "mock (no API key)".to_string()
        } else {
            let name = resolved.profile.as_deref().unwrap_or("default");
            let note = if resolved.keyless {
                ", no key needed"
            } else {
                ""
            };
            format!("openai-compatible [profile {name}{note}]")
        }
    );
    match &resolved.config_path {
        Some(p) => println!(
            "config file    : {} ({})",
            p.display(),
            if resolved.config_loaded {
                "loaded"
            } else {
                "absent"
            }
        ),
        None => println!("config file    : (no config directory)"),
    }
    println!("base url       : {}", resolved.base_url);
    println!("model          : {}", resolved.model);
    println!(
        "lean prompt    : {}",
        if resolved.lean_prompt {
            "on (bialet_docs instead of the embedded guides)"
        } else {
            "off"
        }
    );
    match &resolved.api_key {
        Some(k) => println!(
            "api key        : {} (from {})",
            config::mask(k),
            resolved.api_key_source
        ),
        None => println!("api key        : (none)"),
    }
    println!("request timeout: {}s", resolved.request_timeout);
    println!(
        "retries        : {} (base {}ms)",
        cli.max_retries, cli.retry_delay_ms
    );
    match (cli.price_input, cli.price_output) {
        (None, None) => println!("pricing        : built-in table (USD / 1M tokens)"),
        (input, output) => println!(
            "pricing        : override in={} out={} (USD / 1M tokens)",
            input
                .map(|v| format!("${v}"))
                .unwrap_or_else(|| "table".into()),
            output
                .map(|v| format!("${v}"))
                .unwrap_or_else(|| "table".into()),
        ),
    }
    println!(
        "auto-commit    : {}",
        if cli.no_auto_commit {
            "off"
        } else {
            "on (git init if needed)"
        }
    );
    println!(
        "auto-push      : {}",
        if cli.auto_push && !cli.no_auto_commit {
            "on (git push origin HEAD)"
        } else {
            "off"
        }
    );
    println!(
        "mode           : {}",
        if cli.show_full_log() {
            "full log (tool calls, results, retries)"
        } else {
            "user (questions and final summary only)"
        }
    );
    match &cli.prompt_file {
        Some(p) => println!("prompt file    : {}", p.display()),
        None => println!("prompt file    : (none)"),
    }
    println!("bialet binary  : {}", cli.bialet_bin);
    match &project.docs_dir {
        Some(d) => println!("bialet docs    : {}", d.display()),
        None => println!("bialet docs    : (not found)"),
    }
    println!(
        "AGENTS.md      : {}",
        if project.agents_md.is_some() {
            "loaded"
        } else {
            "absent"
        }
    );
    println!("skills         : {:?}", project.skill_names());
    match &project.framework_prompt {
        Some(fp) => println!("framework guide: {} (live)", fp.source.display()),
        None => println!("framework guide: bundled with masse"),
    }
    println!("tools ({}):", tool_names.len());
    for name in tool_names {
        println!("  - {name}");
    }
}

/// `masse sessions …`: workspace-scoped session maintenance, no provider.
async fn run_sessions(root: &Path, action: &SessionsAction) -> Result<()> {
    let sessions = SessionManager::load(root, None).await?;
    match action {
        SessionsAction::List => {
            let active = sessions.active_id().await;
            let list = sessions.list().await;
            if list.is_empty() {
                println!(
                    "no sessions yet in {} (the first message creates one)",
                    sessions.dir().display()
                );
                return Ok(());
            }
            for info in list {
                let mark = if info.id == active { "*" } else { " " };
                let title = if info.title.is_empty() {
                    "(untitled)"
                } else {
                    info.title.as_str()
                };
                println!(
                    "{mark} {:<34} {:>5} events  {:<24} {}",
                    info.id, info.events, info.updated, title
                );
            }
            println!(
                "\n* = current session; every log stays under {}",
                sessions.dir().display()
            );
        }
        SessionsAction::New { title } => {
            let info = sessions.create(title.as_deref()).await?;
            println!("{}", info.id);
        }
        SessionsAction::Open { id } => {
            let info = sessions.open(id).await?;
            println!("{} {}", info.id, info.path.display());
        }
        SessionsAction::Rename { id, title } => {
            let info = sessions
                .rename(&resolve_session_id(&sessions, id).await?, title)
                .await?;
            println!("renamed {} to {:?}", info.id, info.title);
        }
        SessionsAction::Archive { id } => {
            let dest = sessions
                .archive(&resolve_session_id(&sessions, id).await?)
                .await?;
            println!("archived to {}", dest.display());
        }
    }
    Ok(())
}

/// `last` for rename/archive without changing which session is active.
async fn resolve_session_id(sessions: &SessionManager, id: &str) -> Result<String> {
    if id != "last" {
        return Ok(id.to_string());
    }
    sessions
        .list()
        .await
        .first()
        .map(|info| info.id.clone())
        .context("there are no sessions yet")
}

/// `masse friction …`: render the Bialet friction log from the session logs.
///
/// This never calls the provider and never modifies a session log, so it works
/// offline and on any workspace that already has `.masse/sessions/`.
async fn run_friction(
    sessions: &SessionManager,
    export: bool,
    print: bool,
    output: Option<&Path>,
    id: Option<&str>,
    since: Option<&str>,
    category: Option<&str>,
    include_archived: bool,
) -> Result<()> {
    let since = match since {
        Some(value) => Some(
            chrono::NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
                .with_context(|| format!("invalid --since date `{value}` (use YYYY-MM-DD)"))?,
        ),
        None => None,
    };
    let category = match category {
        Some(value) => Some(Category::parse(value).with_context(|| {
            format!("unknown category `{value}` (syntax, tests, runtime, docs, other)")
        })?),
        None => None,
    };

    let sources = friction_sources(sessions, id, include_archived).await?;
    let report = Report::build(&sources, sessions.root(), since, category);

    if print {
        print!("{}", report.render());
        return Ok(());
    }

    let path = if export {
        match output {
            Some(path) => {
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    sessions.root().join(path)
                }
            }
            None => sessions.root().join(format!(
                "friction-{}.md",
                chrono::Utc::now().format("%Y%m%d")
            )),
        }
    } else {
        sessions.root().join(".masse").join("friction.md")
    };

    friction::write_report(&path, &report)
        .await
        .with_context(|| format!("cannot write {}", path.display()))?;

    println!(
        "{} distinct · {} occurrences · {} → {}",
        report.entries.len(),
        report.occurrences,
        if report.sessions == 1 {
            "1 session".to_string()
        } else {
            format!("{} sessions", report.sessions)
        },
        path.display()
    );
    Ok(())
}

/// The session logs a report should cover.
///
/// An explicit `--session <csv>` is not managed under `.masse/sessions/`, so it
/// is reported alone. Otherwise every managed session contributes; archived
/// logs stay out of the default report.
async fn friction_sources(
    sessions: &SessionManager,
    id: Option<&str>,
    include_archived: bool,
) -> Result<Vec<(String, Vec<Event>)>> {
    if let Some(id) = id {
        let id = resolve_session_id(sessions, id).await?;
        let info = sessions.info(&id).await?;
        let events = info.store().read_all().await?;
        return Ok(vec![(id, events)]);
    }

    if !sessions.active_path().await.starts_with(sessions.dir()) {
        let events = sessions.active_store().await.read_all().await?;
        return Ok(vec![(sessions.active_id().await, events)]);
    }

    let mut out = Vec::new();
    for info in sessions.list().await {
        let events = info.store().read_all().await?;
        out.push((info.id, events));
    }
    if include_archived {
        for info in sessions.list_archived().await {
            let events = info.store().read_all().await?;
            out.push((info.id, events));
        }
    }
    Ok(out)
}

/// Rewrite `.masse/friction.md` from every managed session.
async fn regenerate_friction(sessions: &SessionManager) -> Result<()> {
    let sources = friction_sources(sessions, None, true).await?;
    let report = Report::build(&sources, sessions.root(), None, None);
    let path = sessions.root().join(".masse").join("friction.md");
    friction::write_report(&path, &report).await?;
    Ok(())
}

/// Refresh the friction log at the end of every turn: that is when the model
/// has just stopped and the errors it hit are still cheap to read back.
fn spawn_friction_writer(mut rx: broadcast::Receiver<AgentEvent>, sessions: Arc<SessionManager>) {
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(
                    AgentEvent::Finished { .. } | AgentEvent::TurnFinished | AgentEvent::Error(_),
                ) => {
                    if let Err(e) = regenerate_friction(&sessions).await {
                        let log = sessions.root().join(".masse").join("masse.log");
                        let ts =
                            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                        let _ = append_line(&log, &format!("{ts} FRICTION   write failed: {e}\n"))
                            .await;
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Append every agent event to a human-readable runtime log, independently of
/// the front end. This is where provider errors and retries are recorded, so
/// there is always somewhere to look when a turn fails.
fn spawn_event_logger(mut rx: broadcast::Receiver<AgentEvent>, path: PathBuf) {
    tokio::spawn(async move {
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let line = format_event(&event);
                    if append_line(&path, &line).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

async fn append_line(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    file.write_all(line.as_bytes()).await?;
    file.flush().await
}

fn format_event(event: &AgentEvent) -> String {
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    match event {
        AgentEvent::UserMessage(text) => format!("{ts} USER       {text}\n"),
        AgentEvent::AssistantMessage(text) => format!("{ts} ASSISTANT  {text}\n"),
        AgentEvent::ToolCall { name, args } => format!("{ts} TOOL_CALL  {name} {args}\n"),
        AgentEvent::ToolResult {
            name,
            status,
            output,
            exit_code,
        } => format!(
            "{ts} TOOL_RESULT [{status}] {name} exit={}\n{output}\n",
            exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".into())
        ),
        AgentEvent::Retrying {
            attempt,
            max,
            reason,
        } => format!("{ts} RETRY      {attempt}/{max}: {reason}\n"),
        AgentEvent::Notice(message) => format!("{ts} NOTICE     {message}\n"),
        AgentEvent::Usage(report) => {
            let cost = match (report.turn_cost_usd, report.total_cost_usd) {
                (Some(turn), Some(total)) => {
                    format!(" turn={} total={}", format_cost(turn), format_cost(total))
                }
                _ => String::new(),
            };
            let ctx = match report.context_percent() {
                Some(pct) => format!(
                    " ctx={}/{} ({pct:.0}%)",
                    format_tokens(report.context_tokens),
                    format_tokens(report.context_window.unwrap_or(0))
                ),
                None => String::new(),
            };
            format!(
                "{ts} USAGE      turn_tokens={} total_tokens={}{cost}{ctx}\n",
                report.turn.normalized_total(),
                report.total.normalized_total(),
            )
        }
        AgentEvent::Finished { summary, success } => {
            format!("{ts} FINISHED   success={success}: {summary}\n")
        }
        AgentEvent::Error(message) => format!("{ts} ERROR      {message}\n"),
        AgentEvent::TurnFinished => format!("{ts} TURN_FINISHED\n"),
        AgentEvent::SessionChanged {
            id, title, path, ..
        } => {
            format!("{ts} SESSION    id={id} title={title:?} path={path}\n")
        }
    }
}
