#![cfg_attr(doc, doc = include_str!("../README.md"))]

use std::env;
use std::net::SocketAddr;

use axum::Router;
use axum::routing::{get, post};
use clap::{CommandFactory as _, Parser as _};
use clap_complete::generate;
use redirector::cli::SubCommand::Completions;
use redirector::cli::{Cli, SubCommand};
use redirector::config::{AppState, FileConfig, get_file_config};
use redirector::{periodic_update, resolve, update_bangs};
use tokio::net::TcpListener;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;
use tracing::level_filters::LevelFilter;
use tracing::{error, info};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, fmt, registry};

mod server;

#[tokio::main]
async fn main() {
    let cli_config = Cli::parse();

    let level = match cli_config.verbose {
        0 => LevelFilter::WARN,
        1 => LevelFilter::INFO,
        2 => LevelFilter::DEBUG,
        _ => LevelFilter::TRACE,
    };

    registry()
        .with(
            EnvFilter::builder()
                .with_default_directive(level.into())
                .from_env_lossy(),
        )
        .with(fmt::layer().with_writer(std::io::stderr))
        .init();

    let file_config = get_file_config().unwrap_or_else(|e| {
        if e.downcast_ref::<std::io::Error>()
            .is_none_or(|error| error.kind() != std::io::ErrorKind::NotFound)
        {
            error!("Failed to load configuration, using defaults and CLI options: {e:#}");
        }
        FileConfig::default()
    });

    let app_config = file_config.merge(cli_config.clone().into());

    let app_state = AppState::new(app_config.clone());

    match cli_config.command {
        Some(SubCommand::Serve { .. }) | None => {
            tokio::spawn(periodic_update(app_state.clone()));

            let app = Router::new()
                .route("/", get(server::handler))
                .route("/bangs", get(server::list_bangs))
                .route("/opensearch.xml", get(server::opensearch))
                .route("/favicon.ico", get(server::favicon))
                .route("/suggest", get(server::suggestions_proxy))
                .route("/add_bang", post(server::add_bang))
                .route("/reload", get(server::reload))
                .route("/restart", get(server::restart))
                .layer(TraceLayer::new_for_http())
                .layer(CompressionLayer::new())
                .with_state(app_state);
            let addr = SocketAddr::new(app_config.ip, app_config.port);
            let listener = match TcpListener::bind(addr).await {
                Ok(listener) => listener,
                Err(e) => {
                    error!("Failed to bind to address '{addr}': {e}");
                    return;
                },
            };
            info!(
                "Server running on '{}'",
                listener.local_addr().unwrap_or(addr)
            );
            axum::serve(listener, app).await.unwrap();
        },
        Some(SubCommand::Resolve { query }) => {
            if let Err(e) = update_bangs(&app_state, false).await {
                error!("Failed to update bang commands: {e}");
            }
            println!("{}", resolve(&app_state, &query));
        },
        Some(Completions { shell }) => {
            generate(
                shell,
                &mut Cli::command(),
                env!("CARGO_PKG_NAME"),
                &mut std::io::stdout(),
            );
        },
    }
}
