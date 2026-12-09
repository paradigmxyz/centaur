//! centaur-brain: runs agent loops for harness `nanocode` outside sandboxes.

mod activity_summary;
mod blocks;
mod codemode;
mod hands;
mod http;
mod migrate;
mod otel;
mod projector;
mod prompt;
mod server;
mod sessions;
mod translate;
mod worker;

use centaur_telemetry::{TelemetryConfig, init_telemetry};
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(about = "Runs Centaur agent loops outside sandboxes")]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Serve the brain API for api-rs.
    Serve(ServeArgs),
    /// Apply the brain's schema migrations with the database owner's
    /// credentials, then exit.
    Migrate(MigrateArgs),
}

#[derive(clap::Args)]
struct MigrateArgs {
    /// Postgres DSN of a role that may create schemas and roles.
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: String,
    /// The brain's own DSN; when set, its password becomes the brain role's
    /// login password.
    #[arg(long, env = "BRAIN_DATABASE_URL", hide_env_values = true)]
    brain_database_url: Option<String>,
}

#[derive(clap::Args)]
struct ServeArgs {
    #[arg(long, env = "BRAIN_LISTEN", default_value = "0.0.0.0:8790")]
    listen: String,
    /// Postgres DSN for durable sessions; in-memory when unset.
    #[arg(long, env = "BRAIN_DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,
    #[arg(long, env = "BRAIN_DEFAULT_MODEL", default_value = "luna")]
    default_model: String,
    #[arg(long, env = "BRAIN_DEFAULT_THINKING", default_value = "low")]
    thinking: String,
    #[arg(long, env = "OPENAI_BASE_URL")]
    openai_base_url: Option<String>,
    #[arg(long, env = "ANTHROPIC_BASE_URL")]
    anthropic_base_url: Option<String>,
    #[arg(long, env = "GEMINI_BASE_URL")]
    gemini_base_url: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let telemetry = init_telemetry(TelemetryConfig::from_env_with_service_name("centaur-brain"))?;
    let args = match Cli::parse().command {
        CliCommand::Serve(args) => args,
        CliCommand::Migrate(args) => {
            migrate::run(&args.database_url, args.brain_database_url.as_deref()).await?;
            tracing::info!("brain migrations applied");
            telemetry.shutdown();
            return Ok(());
        }
    };
    let sessions = sessions::SessionIds::new(args.database_url.as_deref())?;
    let setup = codemode::Setup::from_env()?;
    tracing::info!(executor = %setup.endpoints.executor_url, "Code Mode executor");
    let code_mode = std::sync::Arc::new(codemode::CodeMode::new(
        setup.endpoints,
        tokio::runtime::Handle::current(),
    )?);
    let hands = hands::from_env()?;
    match &hands {
        Some(_) => tracing::info!("hand tools are on"),
        None => tracing::info!("hand tools are off"),
    }
    let (commands, receiver) = mpsc::unbounded_channel();
    let activity_events = if let Some(config) =
        activity_summary::from_env(args.openai_base_url.as_deref())
    {
        let worker = activity_summary::BrainActivitySummaryWorker::new(config, commands.clone())?;
        let (activity_tx, activity_rx) = mpsc::channel(activity_summary::ACTIVITY_CHANNEL_CAPACITY);
        tokio::spawn(worker.run(activity_rx));
        Some(activity_tx)
    } else {
        None
    };
    let _worker = worker::spawn(
        worker::Config {
            database_url: args.database_url,
            default_model: args.default_model,
            thinking: args.thinking,
            openai_base_url: args.openai_base_url,
            anthropic_base_url: args.anthropic_base_url,
            gemini_base_url: args.gemini_base_url,
            code_mode,
            hands,
            activity_events,
            tracer: telemetry.tracer("centaur-brain"),
            capture_transcripts: otel::capture_transcripts_from_env(),
            capture_tool_traces: otel::capture_tool_traces_from_env(),
        },
        receiver,
    )?;
    let listener = tokio::net::TcpListener::bind(&args.listen).await?;
    tracing::info!(listen = %args.listen, "centaur-brain listening");
    axum::serve(
        listener,
        server::router(server::AppState {
            commands,
            sessions,
            verifier: setup.verifier,
            hands_verifier: setup.hands_verifier,
        }),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    telemetry.shutdown();
    Ok(())
}
