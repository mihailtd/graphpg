//! CLI entrypoint for `graphpg-worker`.

use apalis_board::axum::sse::{TracingBroadcaster, TracingSubscriber};
use clap::{Parser, Subcommand};
use graphpg_worker::config::{load_from_path, Mode, Role, WorkerConfig};
use graphpg_worker::db;
use graphpg_worker::logs::{self, LogReceiver};
use graphpg_worker::schema;
use graphpg_worker::telemetry::{self, BoxLayer};
use graphpg_worker::worker::run_with_logs;
use sqlx::postgres::PgPoolOptions;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

#[global_allocator]
static ALLOCATOR: graphpg_worker::memory::Counted = graphpg_worker::memory::Counted;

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

fn main() -> ExitCode {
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

    let (log_layer, log_receiver) = if config.telemetry.logs.store.enabled {
        let (layer, receiver) = logs::channel();
        (Some(layer), Some(receiver))
    } else {
        (None, None)
    };

    let mut layers: Vec<BoxLayer> = Vec::new();
    if let Some(layer) = log_layer {
        layers.push(Box::new(layer));
    }
    if let Some(broadcaster) = &broadcaster {
        layers.push(Box::new(TracingSubscriber::new(broadcaster).layer()));
    }
    // Outlives the runtime: the exporters end outside of it
    let _telemetry = telemetry::init(&config.telemetry, layers);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the async runtime starts");
    runtime.block_on(start(config, cli.mode, broadcaster, log_receiver))
}

async fn start(
    config: WorkerConfig,
    mode: Mode,
    broadcaster: Option<Arc<Mutex<TracingBroadcaster>>>,
    log_receiver: Option<LogReceiver>,
) -> ExitCode {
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

    if let Err(err) = run_with_logs(
        pool,
        config,
        mode,
        broadcaster,
        log_receiver,
        shutdown_signal(),
    )
    .await
    {
        tracing::error!(error = %err, "worker exited with error");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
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
