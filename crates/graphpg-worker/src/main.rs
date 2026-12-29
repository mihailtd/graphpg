//! CLI entrypoint for `graphpg-worker`.

use apalis_board::axum::sse::{TracingBroadcaster, TracingSubscriber};
use clap::{Parser, Subcommand};
use graphpg_worker::config::{load_from_path, LogFormat, Mode, Role, WorkerConfig};
use graphpg_worker::db;
use graphpg_worker::schema;
use graphpg_worker::worker::run_with_shutdown;
use sqlx::postgres::PgPoolOptions;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "graphpg-worker",
    version,
    about = "PostgreSQL-backed background worker and board for graphpg"
)]
struct Cli {
    /// Path to graphpg-worker YAML config (defaults to ./graphpg-worker.yaml if present).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Runtime mode: `dev` enables the board by default, `prod` keeps it off unless configured.
    #[arg(long, value_enum, default_value_t = Mode::Dev, global = true)]
    mode: Mode,

    /// What this process does, instead of `worker.role`: `all`, `board` (UI and API only) or
    /// `worker` (jobs and schedules only).
    #[arg(long, value_enum, global = true)]
    role: Option<Role>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print the PostgreSQL SQL façade DDL for manual installation.
    Sql,
    /// Validate configuration and exit.
    Check,
    /// Print the JSON Schema for graphpg-worker.yaml.
    Schema,
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let cli = Cli::parse();

    let mut config = match load_from_path(cli.config.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration error: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(role) = cli.role {
        config.worker.role = role;
    }

    match cli.command {
        Some(Command::Sql) => {
            print!("{}", db::render_facade_sql(&config.worker.schema));
            return ExitCode::SUCCESS;
        }
        Some(Command::Check) => {
            if let Err(err) = config.validate_start(cli.mode) {
                eprintln!("configuration error: {err}");
                return ExitCode::FAILURE;
            }
            println!("configuration OK");
            return ExitCode::SUCCESS;
        }
        Some(Command::Schema) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&schema::config_json_schema())
                    .expect("valid JSON schema")
            );
            return ExitCode::SUCCESS;
        }
        None => {}
    }

    let board_enabled = config.board_enabled(cli.mode);
    let broadcaster = if board_enabled {
        Some(TracingBroadcaster::create())
    } else {
        None
    };

    init_tracing(&config, broadcaster.as_ref());

    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        tracing::error!("DATABASE_URL environment variable is required");
        return ExitCode::FAILURE;
    };

    let pool = match PgPoolOptions::new()
        .max_connections(config.database.pool_size)
        .connect(&database_url)
        .await
    {
        Ok(p) => p,
        Err(err) => {
            tracing::error!(error = %err, "failed to connect to PostgreSQL");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) =
        run_with_shutdown(pool, config, cli.mode, broadcaster, shutdown_signal()).await
    {
        tracing::error!(error = %err, "worker exited with error");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn init_tracing(config: &WorkerConfig, broadcaster: Option<&Arc<Mutex<TracingBroadcaster>>>) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(config.telemetry.logs.level.clone()));

    let registry = tracing_subscriber::registry().with(filter);

    match (config.telemetry.logs.format, broadcaster) {
        (LogFormat::Json, Some(b)) => {
            registry
                .with(tracing_subscriber::fmt::layer().json())
                .with(TracingSubscriber::new(b).layer())
                .init();
        }
        (LogFormat::Json, None) => {
            registry
                .with(tracing_subscriber::fmt::layer().json())
                .init();
        }
        (LogFormat::Text, Some(b)) => {
            registry
                .with(tracing_subscriber::fmt::layer())
                .with(TracingSubscriber::new(b).layer())
                .init();
        }
        (LogFormat::Text, None) => {
            registry.with(tracing_subscriber::fmt::layer()).init();
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
