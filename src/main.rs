// Copyright (c) 2026 Hamze Ghalebi. All rights reserved.
// Licensed under the Rustlift Non-Commercial Licence v1.0.

//! Command-line interface for the Rustlift deployment tool.
//!
//! This module uses `clap` to parse arguments and `tracing` for structured logging.
//! It constructs a [`Config`] object from the CLI flags and passes it to the
//! [`Pipeline`] for execution.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rustlift::pipeline::{
    AppName, Config, Init, Location, Pipeline, ResourceGroupName, SubscriptionId,
};
use std::path::Path;
use tracing::{error, info, Level};
use tracing_subscriber::FmtSubscriber;

/// Azure Deployment CLI
///
/// Automates the deployment of Axum web services to Azure Web Apps.
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Deploy the current project to Azure.
    ///
    /// This command will:
    /// 1. Authenticate with Azure CLI.
    /// 2. Provision necessary infrastructure (Resource Group, App Service Plan, Web App).
    /// 3. Cross-compile the project for Linux (x86_64-unknown-linux-musl).
    /// 4. Package and deploy the artifact.
    Deploy {
        /// Azure Subscription ID (GUID).
        #[arg(long, env = "AZURE_SUBSCRIPTION_ID")]
        subscription_id: String,

        /// Web App Name (must be globally unique).
        #[arg(long, env = "APP_NAME", default_value = "rust-enterprise-api")]
        app_name: String,

        /// Azure Region.
        #[arg(long, env = "AZURE_LOCATION", default_value = "eastus")]
        location: String,

        /// Binary name to deploy (defaults to package name from Cargo.toml).
        #[arg(long)]
        binary_name: Option<String>,
    },
}

/// The main entry point.
#[tokio::main]
async fn main() {
    // 1. Initialize Logging
    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .with_target(false)
        .finish();

    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");

    // 2. Parse CLI Arguments
    let cli = Cli::parse();

    // 3. Execute Command
    let result = match cli.command {
        Commands::Deploy {
            subscription_id,
            app_name,
            location,
            binary_name,
        } => run_deploy(subscription_id, app_name, location, binary_name).await,
    };

    // 4. Handle Final Outcome
    if let Err(e) = result {
        error!("🛑 CRITICAL FAILURE");
        error!("==================================================");
        error!("{:#}", e);
        error!("==================================================");

        // Hints...
        let error_msg = e.to_string();
        if error_msg.contains("az login") || error_msg.contains("Auth") {
            error!("👉 HINT: Run 'az login' to authenticate with Azure.");
        } else if error_msg.contains("dependency") {
            error!(
                "👉 HINT: Check that 'az', 'cargo', and 'cross' are installed and on your PATH."
            );
        }

        std::process::exit(1);
    } else {
        info!("✅ COMMAND SUCCESSFUL");
    }
}

/// Executes the deployment pipeline.
async fn run_deploy(
    sub_id: String,
    app_name: String,
    location: String,
    binary_name: Option<String>,
) -> Result<()> {
    // Determine binary name: CLI arg > Cargo.toml package name > "server" (fallback)
    let binary = match binary_name {
        Some(b) => b,
        None => {
            detect_binary_name(Path::new("Cargo.toml")).unwrap_or_else(|_| "server".to_string())
        }
    };

    let config = Config {
        sub_id: SubscriptionId(sub_id),
        rg_name: ResourceGroupName(format!("{}-rg", app_name)),
        app_name: AppName(app_name),
        location: Location(location),
        binary_name: binary.clone(),
    };

    info!(
        "🚀 Starting deployment for '{}' (binary: '{}') in '{}'...",
        config.app_name, config.binary_name, config.location
    );

    Pipeline::<Init>::new(Some(config))?
        .authenticate()
        .await?
        .ensure_infrastructure()
        .await?
        .build_and_package()
        .await?
        .deploy_and_verify()
        .await?;

    Ok(())
}

/// Reads the package name from a `Cargo.toml` file.
fn detect_binary_name(manifest_path: &Path) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        package: Package,
    }

    #[derive(serde::Deserialize)]
    struct Package {
        name: String,
    }

    let manifest_content = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("Failed to read manifest at {:?}", manifest_path))?;

    let manifest: Manifest =
        toml::from_str(&manifest_content).context("Failed to parse Cargo.toml")?;

    Ok(manifest.package.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_detect_binary_name() {
        // Create a temporary Cargo.toml
        let mut file = NamedTempFile::new().expect("Failed to create temp file");
        writeln!(
            file,
            r#"
            [package]
            name = "test-app"
            version = "0.1.0"
            "#
        )
        .expect("Failed to write to temp file");

        let name = detect_binary_name(file.path()).expect("Failed to detect binary name");
        assert_eq!(name, "test-app");
    }
}
