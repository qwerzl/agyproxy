mod accounts;
mod acp;
mod config;
mod diagnostics;
mod error;
mod keys;
mod native;
mod openai;
mod quota;
mod responses;
mod server;
mod telemetry;
mod token_usage;
mod translate;
mod ui;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tokio::net::TcpListener;
use tokio::process::Command as ProcessCommand;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::accounts::AccountPool;
use crate::acp::AcpPool;
use crate::config::{AgyArgs, Cli, Command, LoginArgs, ServeArgs};
use crate::keys::KeyStore;
use crate::quota::QuotaStore;
use crate::server::{AppState, build_router};
use crate::telemetry::TelemetryStore;

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();

    let result = match cli.command {
        Some(Command::Serve(args)) => run_serve(args).await,
        Some(Command::Login(args)) => run_login(args).await,
        Some(Command::Usage(args)) => run_usage(args).await,
        Some(Command::Models(args)) => run_models(args).await,
        Some(Command::Doctor(args)) => run_doctor(args).await,
        None => run_serve(cli.serve).await,
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("agyproxy=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();
}

async fn run_serve(args: ServeArgs) -> Result<(), String> {
    let api_keys = args.normalized_api_keys();
    let managed_keys = KeyStore::load(args.api_keys_file.clone())?;
    if !args.bind.ip().is_loopback() && api_keys.is_empty() && !managed_keys.enabled() {
        warn!(
            bind = %args.bind,
            "Server is binding to a non-loopback address WITHOUT `--api-key` / `AGYPROXY_API_KEY`! Anyone who can reach this port can use your Antigravity quota."
        );
    }

    if args.enable_agent_tools {
        warn!(
            "`--enable-agent-tools` is active: Antigravity local agent tools are enabled. Do not expose this mode to untrusted callers."
        );
    }

    let accounts = AccountPool::load(&args).await?;

    match accounts.catalog_snapshot().await {
        Ok(cat) => {
            info!(
                agy_version = %cat.agy_version,
                tier = %cat.subscription_tier.as_deref().unwrap_or("Authenticated"),
                default_model = %args.default_model.as_deref().unwrap_or(&cat.default_model_id),
                models = cat.available_models.len(),
                "Antigravity subscription verified"
            );
        }
        Err(err) => {
            warn!(
                "Initial ACP warmup did not complete ({err}). Server will still start and retry on incoming requests."
            );
        }
    }

    let state = AppState {
        native: crate::native::NativeStore::new(),
        accounts,
        telemetry: Arc::new(TelemetryStore::new()),
        api_keys: Arc::new(api_keys),
        managed_keys,
        default_model: args.default_model.clone(),
        strict_models: args.strict_models,
        include_reasoning: args.include_reasoning,
        ui_enabled: !args.disable_ui,
    };

    let app = build_router(state, &args);
    let listener = TcpListener::bind(args.bind)
        .await
        .map_err(|e| format!("Failed to bind HTTP listener on {}: {e}", args.bind))?;

    let web_ui = if args.disable_ui {
        "disabled".to_string()
    } else {
        format!("http://{}/ui", args.bind)
    };

    info!(
        listen = %args.bind,
        openai_base_url = %format!("http://{}/v1", args.bind),
        web_ui = %web_ui,
        auth_required = !args.normalized_api_keys().is_empty() || args.api_keys_file.is_some(),
        workers = args.workers.max(1),
        "agyproxy listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("HTTP server error: {e}"))?;

    info!("agyproxy shut down cleanly");
    Ok(())
}

async fn run_login(args: LoginArgs) -> Result<(), String> {
    println!(
        "Starting interactive Google Antigravity sign-in (`{} acp --login`)...",
        args.agy_bin
    );
    println!(
        "Tip: On a remote SSH server, copy the printed Google OAuth URL into your local browser and paste the authorization code back here.\n"
    );

    let status = ProcessCommand::new(&args.agy_bin)
        .arg("acp")
        .arg("--login")
        .status()
        .await
        .map_err(|e| {
            format!(
                "Failed to execute `{}`: {e}. Install Antigravity CLI with: curl -fsSL https://antigravity.google/cli/install.sh | bash",
                args.agy_bin
            )
        })?;

    if status.success() {
        println!("\nAuthentication succeeded. You can now start the proxy with `agyproxy serve`.");
        Ok(())
    } else {
        Err(format!(
            "`{} acp --login` exited with status {status}. On headless Linux, ensure a D-Bus keyring session is unlocked (see README.md).",
            args.agy_bin
        ))
    }
}

async fn run_usage(args: AgyArgs) -> Result<(), String> {
    let store = QuotaStore::new(args.agy_bin);
    let snap = store.get(true).await.map_err(|e| e.message)?;

    println!(
        "{:<24} {:<16} {:<14} RESET",
        "QUOTA POOL", "WINDOW", "REMAINING"
    );
    println!("{}", "-".repeat(82));
    for g in &snap.groups {
        for b in &g.buckets {
            println!(
                "{:<24} {:<16} {:>5.1}% ({:>4.1}% used)  {}",
                g.name,
                b.window,
                b.remaining_pct(),
                b.used_pct(),
                b.reset_summary()
            );
        }
    }
    if let Some(credits) = snap.remaining_credits {
        println!("\nAI Credits Remaining: {credits}");
    }
    Ok(())
}

async fn run_models(args: AgyArgs) -> Result<(), String> {
    let pool = AcpPool::new(
        args.agy_bin,
        args.runtime_dir,
        1,
        1,
        Some(Duration::from_secs(30)),
        false,
    );
    let cat = pool.warmup().await.map_err(|e| e.message)?;

    println!(
        "Subscription Tier : {}",
        cat.subscription_tier.as_deref().unwrap_or("Authenticated")
    );
    println!("Antigravity CLI   : v{}", cat.agy_version);
    println!("Default Model     : {}\n", cat.default_model_id);
    println!("{:<34} DISPLAY NAME", "MODEL ID");
    println!("{}", "-".repeat(66));
    for m in &cat.available_models {
        println!("{:<34} {}", m.model_id, m.name);
    }
    if !cat.base_families.is_empty() {
        println!("\n{:<34} DESCRIPTION", "FAMILY ALIAS");
        println!("{}", "-".repeat(66));
        for fam in &cat.base_families {
            println!("{:<34} {} (uses reasoning_effort)", fam.model_id, fam.name);
        }
    }
    Ok(())
}

async fn run_doctor(args: AgyArgs) -> Result<(), String> {
    println!("Checking Antigravity CLI (`{}`)...", args.agy_bin);
    let ver_out = ProcessCommand::new(&args.agy_bin)
        .arg("--version")
        .output()
        .await
        .map_err(|e| {
            format!(
                "Could not execute `{}`: {e}\nInstall via: curl -fsSL https://antigravity.google/cli/install.sh | bash",
                args.agy_bin
            )
        })?;

    let cli_version = String::from_utf8_lossy(&ver_out.stdout).trim().to_string();
    println!("  [OK] Binary found: v{cli_version}");

    println!("Testing `agy acp` handshake & subscription credentials...");
    let pool = AcpPool::new(
        args.agy_bin,
        args.runtime_dir,
        1,
        1,
        Some(Duration::from_secs(30)),
        false,
    );
    let cat = pool
        .warmup()
        .await
        .map_err(|e| format!("  [FAIL] {}", e.message))?;

    println!("  [OK] ACP Server v{}", cat.agy_version);
    println!(
        "  [OK] Subscription: {}",
        cat.subscription_tier.as_deref().unwrap_or("Authenticated")
    );
    println!(
        "  [OK] Models available: {} (default: `{}`)",
        cat.available_models.len(),
        cat.default_model_id
    );
    println!("\nReady! Start the server with: agyproxy --bind 127.0.0.1:8080");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Received SIGINT, shutting down..."),
        _ = terminate => info!("Received SIGTERM, shutting down..."),
    }
}
