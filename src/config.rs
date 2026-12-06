use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "agyproxy",
    version,
    about = "Small, server-hostable OpenAI-compatible API proxy backed by your Google Antigravity subscription"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub serve: ServeArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the OpenAI-compatible HTTP proxy server (default)
    Serve(ServeArgs),
    /// Sign in interactively with your Google Antigravity subscription via `agy acp --login`
    Login(LoginArgs),
    /// Show live 5-hour and weekly subscription quota limits (`agy -p /usage`)
    Usage(AgyArgs),
    /// List models available on your authenticated Antigravity subscription
    Models(AgyArgs),
    /// Check `agy` CLI installation, ACP handshake, and subscription status
    Doctor(AgyArgs),
}

#[derive(Debug, Clone, Args)]
pub struct AgyArgs {
    /// Path or command name for the Antigravity CLI binary
    #[arg(long, env = "AGY_BIN", default_value = "agy")]
    pub agy_bin: String,

    /// Directory used for the isolated sandboxed workspace and no-tools agent profile
    #[arg(long, env = "AGYPROXY_RUNTIME_DIR")]
    pub runtime_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct LoginArgs {
    /// Path or command name for the Antigravity CLI binary
    #[arg(long, env = "AGY_BIN", default_value = "agy")]
    pub agy_bin: String,
}

#[derive(Debug, Clone, Args)]
pub struct ServeArgs {
    /// JSON file listing ordered account names, CLI executables and optional runtime directories
    #[arg(long, env = "AGYPROXY_ACCOUNTS_FILE")]
    pub accounts_file: Option<PathBuf>,

    /// Address and port to bind the HTTP server to (use 0.0.0.0:8080 on a server)
    #[arg(short, long, env = "AGYPROXY_BIND", default_value = "127.0.0.1:8080")]
    pub bind: SocketAddr,

    /// Bearer API key(s) required for client requests (comma-separated or repeatable).
    /// Strongly recommended when binding to 0.0.0.0 on a remote server.
    #[arg(
        long = "api-key",
        env = "AGYPROXY_API_KEY",
        value_delimiter = ',',
        num_args = 1..
    )]
    pub api_keys: Vec<String>,

    /// Writable JSON file for API keys created and revoked through the portal
    #[arg(long, env = "AGYPROXY_API_KEYS_FILE")]
    pub api_keys_file: Option<PathBuf>,

    /// Path or command name for the Antigravity CLI binary
    #[arg(long, env = "AGY_BIN", default_value = "agy")]
    pub agy_bin: String,

    /// Default model ID when a client omits `model`, sends `"default"`, or uses an OpenAI alias like `gpt-4o`
    #[arg(long, env = "AGYPROXY_DEFAULT_MODEL")]
    pub default_model: Option<String>,

    /// Number of persistent `agy acp` background worker processes to pool
    #[arg(long, env = "AGYPROXY_WORKERS", default_value_t = 1)]
    pub workers: usize,

    /// Maximum concurrent in-flight completion requests across the proxy
    #[arg(long, env = "AGYPROXY_MAX_CONCURRENT", default_value_t = 32)]
    pub max_concurrent: usize,

    /// Per-request timeout in seconds (0 disables timeout)
    #[arg(long, env = "AGYPROXY_REQUEST_TIMEOUT_SECS", default_value_t = 600)]
    pub request_timeout_secs: u64,

    /// Disable mapping common OpenAI model aliases (e.g. `gpt-4o`, `gpt-4o-mini`, `o3`) to Antigravity models
    #[arg(long, env = "AGYPROXY_STRICT_MODELS", default_value_t = false)]
    pub strict_models: bool,

    /// Include `reasoning_content` thoughts in chat completion responses and streams when emitted
    #[arg(long, env = "AGYPROXY_INCLUDE_REASONING", default_value_t = true)]
    pub include_reasoning: bool,

    /// Allow Antigravity agent host tools (filesystem/commands) instead of running strictly as a pure LLM API.
    /// Keep false on shared or public servers.
    #[arg(long, env = "AGYPROXY_ENABLE_AGENT_TOOLS", default_value_t = false)]
    pub enable_agent_tools: bool,

    /// Directory used for the isolated workspace and no-tools agent profile
    #[arg(long, env = "AGYPROXY_RUNTIME_DIR")]
    pub runtime_dir: Option<PathBuf>,

    /// Maximum HTTP request body size in MiB (for base64 multimodal images and large contexts)
    #[arg(long, env = "AGYPROXY_MAX_BODY_MIB", default_value_t = 32)]
    pub max_body_mib: usize,

    /// Disable the built-in Dioxus SSR Web UI (`/ui`)
    #[arg(long, env = "AGYPROXY_DISABLE_UI", default_value_t = false)]
    pub disable_ui: bool,
}

impl ServeArgs {
    pub fn request_timeout(&self) -> Option<Duration> {
        if self.request_timeout_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(self.request_timeout_secs))
        }
    }

    pub fn normalized_api_keys(&self) -> Vec<String> {
        self.api_keys
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect()
    }
}
