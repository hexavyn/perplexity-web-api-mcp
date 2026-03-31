//! MCP server exposing Perplexity AI tools for search, research, and reasoning.
#![feature(gen_blocks)]

mod combine;
mod server;

use perplexity_web_api::{AuthCookies, Client, ReasonModel, SearchModel};
use rmcp::{
    transport::{
        stdio,
        streamable_http_server::{session::local::LocalSessionManager, StreamableHttpService},
    },
    ServiceExt,
};
use std::{env, env::VarError};
use tracing_subscriber::{fmt, EnvFilter};

use crate::server::PerplexityServer;

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    match signal(SignalKind::terminate()) {
        Ok(mut sigterm) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        Err(err) => {
            tracing::warn!("Failed to register SIGTERM handler: {}", err);
            if let Err(ctrl_c_err) = tokio::signal::ctrl_c().await {
                tracing::warn!("Failed to listen for SIGINT: {}", ctrl_c_err);
            }
        }
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!("Failed to listen for shutdown signal: {}", err);
    }
}

/// Reads an optional string environment variable, returning `None` if not present.
fn optional_env(name: &str) -> Result<Option<String>, std::io::Error> {
    match env::var(name) {
        Ok(value) => {
            let trimmed = value.trim().to_owned();
            if trimmed.is_empty() { Ok(None) } else { Ok(Some(trimmed)) }
        }
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(std::io::Error::other(format!(
            "Environment variable {name} must be valid UTF-8"
        ))),
    }
}

/// Reads an optional default model from environment.
fn optional_model_env<T>(name: &str) -> Result<Option<T>, std::io::Error>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }

            trimmed.parse::<T>().map(Some).map_err(|e| {
                std::io::Error::other(format!("Invalid environment variable {name}: {e}"))
            })
        }
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(std::io::Error::other(format!(
            "Environment variable {name} must be valid UTF-8"
        ))),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize tracing (logs to stderr to not interfere with stdio transport)
    fmt()
        .with_env_filter(
            EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let session_token = optional_env("PERPLEXITY_SESSION_TOKEN")?;
    let csrf_token = optional_env("PERPLEXITY_CSRF_TOKEN")?;

    if session_token.is_none() || csrf_token.is_none() {
        return Err(std::io::Error::other(
            "Authentication tokens are required for model configuration.\n\nTo use model \
             configuration, provide both:\nPERPLEXITY_SESSION_TOKEN  - Perplexity session \
             token\nPERPLEXITY_CSRF_TOKEN     - Perplexity CSRF token",
        )
        .into());
    }

    let (default_ask_model, default_reason_model) = {
        let ask = optional_model_env::<SearchModel>("PERPLEXITY_ASK_MODEL")?
            .unwrap_or(SearchModel::ProAuto);
        let reason = optional_model_env::<ReasonModel>("PERPLEXITY_REASON_MODEL")?
            .unwrap_or(ReasonModel::Gemini31Pro);
        (Some(ask), Some(reason))
    };

    tracing::info!("Starting Perplexity MCP server");

    let mut builder = Client::builder();
    if let (Some(session), Some(csrf)) = (session_token, csrf_token) {
        builder = builder.cookies(AuthCookies::new(session, csrf));
    }

    let client = builder.build().await.map_err(|e| {
        tracing::error!("Failed to create Perplexity client: {}", e);
        e
    })?;

    tracing::info!("Perplexity client initialized");

    let incognito =
        optional_env("PERPLEXITY_INCOGNITO")?.unwrap_or_else(|| "true".to_owned()) == "true";
    let server =
        PerplexityServer::new(client, default_ask_model, default_reason_model, incognito);

    let transport =
        optional_env("MCP_TRANSPORT")?.unwrap_or_else(|| "streamable-http".to_owned());

    match transport.as_str() {
        "stdio" => {
            let service = server.serve(stdio()).await.inspect_err(|e| {
                tracing::error!("Server error: {:?}", e);
            })?;

            tracing::info!("MCP server running on stdio");

            tokio::select! {
                result = service.waiting() => {
                    result?;
                }
                _ = shutdown_signal() => {
                    tracing::info!("Shutdown signal received, stopping MCP server");
                }
            }
        }
        "streamable-http" => {
            let host = optional_env("MCP_HOST")?.unwrap_or_else(|| "0.0.0.0".to_owned());
            let port = optional_env("MCP_PORT")?.unwrap_or_else(|| "8080".to_owned());
            let addr = format!("{host}:{port}");

            let http_service = StreamableHttpService::new(
                move || Ok(server.clone()),
                LocalSessionManager::default().into(),
                Default::default(),
            );

            let app = axum::Router::new().nest_service("/mcp", http_service);
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            tracing::info!("MCP server listening on http://{addr}/mcp");
            axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await?;
        }
        other => {
            return Err(std::io::Error::other(format!(
                "Unknown MCP_TRANSPORT value: '{other}'. Valid values: 'stdio', \
                 'streamable-http'"
            ))
            .into());
        }
    }

    Ok(())
}
