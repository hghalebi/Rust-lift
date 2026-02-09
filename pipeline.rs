// Copyright (c) 2026 Hamze Ghalebi. All rights reserved.
// Licensed under the Rustlift Non-Commercial Licence v1.0.

//! Typestate deployment pipeline for Azure Web Apps.
//!
//! This module implements the core state machine that drives the entire
//! deployment lifecycle. It uses the **typestate pattern** — a Rust idiom
//! where generic type parameters encode the *state* of an object at
//! compile time.
//!
//! # Learning: The Typestate Pattern
//!
//! In most languages, you would track pipeline state with an enum field
//! and add runtime checks ("am I authenticated?"). If you forget a check,
//! you get a runtime bug.
//!
//! In Rust, we can do better. Each state is a **separate type**:
//!
//! ```text
//! Init ──authenticate──▸ Authenticated ──ensure_infrastructure──▸ InfraReady
//!   ──build_and_package──▸ ArtifactReady ──deploy_and_verify──▸ Live
//! ```
//!
//! The `Pipeline<State>` struct is generic over `State`. Methods like
//! `authenticate()` are defined *only* on `Pipeline<Init>`, so calling
//! them on `Pipeline<InfraReady>` is a **compile error**. No runtime
//! checks needed — the compiler enforces the correct call order.
//!
//! # Learning: `PhantomData`
//!
//! You may notice `_marker: PhantomData<State>` in the struct definition.
//! This tells the compiler "I use the `State` type parameter even though
//! I do not store a value of that type." Without `PhantomData`, Rust
//! would reject the unused type parameter. It has **zero runtime cost**.
//!
//! # Learning: Ownership Transfer (Move Semantics)
//!
//! Each transition method takes `self` (not `&self`), which **consumes**
//! the current pipeline and returns a new one in the next state. This
//! means the old state is no longer accessible — the compiler prevents
//! you from accidentally using an outdated state.

use azure_core::auth::TokenCredential;
use azure_identity::AzureCliCredential;
use azure_mgmt_resources::{
    models::ResourceGroup, package_resources_2021_04::Client as ResourcesClient,
};
use azure_mgmt_web::package_2024_04::{
    models::{
        app_service_plan, site, AppServicePlan, NameValuePair, Resource, Site, SiteConfig,
        SkuDescription,
    },
    Client as WebSiteManagementClient,
};
use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;

use crate::errors::{DeployError, Result};
use crate::resilience::reliable_op;

// ---------------------------------------------------------------------------
// State Types — zero-sized markers for the typestate machine
// ---------------------------------------------------------------------------

/// Initial state — configuration loaded, dependencies verified, no
/// credentials acquired yet.
///
/// This is the entry point. The only method available is
/// [`Pipeline::new`], which performs pre-flight checks.
///
/// # Examples
///
/// ```
/// use rustlift::pipeline::Init;
///
/// assert_eq!(std::mem::size_of::<Init>(), 0);
/// ```
///
/// # Safety
///
/// This marker type is always safe to use. It stores no raw pointers and
/// encodes only compile-time state.
pub struct Init;

/// Post-authentication state — holds a valid Azure token credential.
///
/// The `creds` field is an `Arc<dyn TokenCredential>`, which is a
/// reference-counted trait object. Using `Arc` allows sharing the
/// credential across multiple async tasks without cloning the
/// underlying implementation.
///
/// # Learning: Trait Objects (`dyn Trait`)
///
/// `dyn TokenCredential` means "any type that implements the
/// `TokenCredential` trait." We use `dyn` here because the Azure
/// Identity crate has multiple credential types (CLI, environment,
/// managed identity), and we want to be agnostic.
///
/// # Examples
///
/// ```
/// use rustlift::pipeline::Authenticated;
///
/// assert_eq!(
///     std::any::type_name::<Authenticated>(),
///     "rustlift::pipeline::Authenticated"
/// );
/// ```
///
/// # Safety
///
/// This state is safe to reference as a type. Construction is controlled by
/// [`Pipeline::authenticate`], which validates Azure credentials first.
pub struct Authenticated {
    creds: Arc<dyn TokenCredential>,
}

/// Infrastructure converged — Resource Group, App Service Plan, and Web
/// App are confirmed to exist on Azure.
///
/// # Examples
///
/// ```
/// use rustlift::pipeline::InfraReady;
///
/// assert_eq!(
///     std::any::type_name::<InfraReady>(),
///     "rustlift::pipeline::InfraReady"
/// );
/// ```
///
/// # Safety
///
/// This state type is safe to use. Instances are produced only after Azure
/// infrastructure operations complete successfully.
pub struct InfraReady {
    creds: Arc<dyn TokenCredential>,
}

/// Release artifact built and archived — ready for deployment.
///
/// # Examples
///
/// ```
/// use rustlift::pipeline::ArtifactReady;
///
/// assert_eq!(
///     std::any::type_name::<ArtifactReady>(),
///     "rustlift::pipeline::ArtifactReady"
/// );
/// ```
///
/// # Safety
///
/// This state type is safe to use. Instances are created only by
/// [`Pipeline::build_and_package`], which validates build output.
pub struct ArtifactReady {
    creds: Arc<dyn TokenCredential>,
    zip_path: PathBuf,
}

/// Terminal state — application deployed and health check passed.
///
/// No further transitions are available from this state.
///
/// # Examples
///
/// ```
/// use rustlift::pipeline::Live;
///
/// assert_eq!(std::mem::size_of::<Live>(), 0);
/// ```
///
/// # Safety
///
/// This marker type is always safe to use and represents a completed
/// deployment lifecycle.
pub struct Live;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// NewType Definitions
// ---------------------------------------------------------------------------

/// The Azure Subscription ID (GUID).
#[derive(Clone, Debug)]
pub struct SubscriptionId(pub String);

impl std::fmt::Display for SubscriptionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The name of the Azure Web App (globally unique).
#[derive(Clone, Debug)]
pub struct AppName(pub String);

impl AppName {
    /// Derives the resource group name from the app name.
    pub fn resource_group(&self) -> ResourceGroupName {
        ResourceGroupName(format!("{}-rg", self.0))
    }
}

impl std::fmt::Display for AppName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The name of the Azure Resource Group.
#[derive(Clone, Debug)]
pub struct ResourceGroupName(pub String);

impl std::fmt::Display for ResourceGroupName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The Azure region (e.g. "eastus").
#[derive(Clone, Debug)]
pub struct Location(pub String);

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Deployment target configuration.
///
/// Can be populated from environment variables or CLI arguments.
#[derive(Clone, Debug)]
pub struct Config {
    /// Azure subscription GUID.
    pub sub_id: SubscriptionId,
    /// Web App resource name (also used as the DNS prefix).
    pub app_name: AppName,
    /// Resource Group name, derived as `"{app_name}-rg"`.
    pub rg_name: ResourceGroupName,
    /// Azure region (e.g. `"eastus"`, `"westeurope"`).
    pub location: Location,
    /// Name of the compiled binary inside the deploy zip.
    pub binary_name: String,
}

impl Config {
    /// Creates a configuration from environment variables.
    ///
    /// # Errors
    ///
    /// Returns [`DeployError::Config`] if required variables are missing.
    pub fn from_env() -> Result<Self> {
        let sub_id = std::env::var("AZURE_SUBSCRIPTION_ID")
            .map_err(|_| DeployError::Config("Missing AZURE_SUBSCRIPTION_ID".into()))?;

        let app_name = AppName(
            std::env::var("APP_NAME").unwrap_or_else(|_| "rust-enterprise-api".to_string()),
        );

        Ok(Self {
            rg_name: app_name.resource_group(),
            app_name,
            sub_id: SubscriptionId(sub_id),
            location: Location(std::env::var("AZURE_LOCATION").unwrap_or_else(|_| "eastus".into())),
            binary_name: "server".to_string(),
        })
    }
}

// ---------------------------------------------------------------------------
// Pipeline Struct
// ---------------------------------------------------------------------------

/// State-machine driver for the deployment workflow.
///
/// The generic `State` parameter progresses through:
/// [`Init`] → [`Authenticated`] → [`InfraReady`] → [`ArtifactReady`] → [`Live`].
///
/// Each transition method consumes `self` and returns the next state,
/// preventing reuse of an outdated pipeline instance.
///
/// # Learning: Why `PhantomData`?
///
/// The `State` type parameter is used to select which `impl` block is
/// active, but the struct itself may not store a value of type `State`
/// (for `Init` and `Live`, the state carries no data). `PhantomData`
/// satisfies the compiler's requirement that every generic parameter
/// must be "used" without adding any runtime cost.
///
/// # Examples
///
/// ```
/// use rustlift::pipeline::{Init, Pipeline};
///
/// let name = std::any::type_name::<Pipeline<Init>>();
/// assert_eq!(name.contains("Pipeline"), true);
/// ```
///
/// ```compile_fail
/// use rustlift::pipeline::{Init, Pipeline};
///
/// # async fn demo() -> rustlift::errors::Result<()> {
/// let p = Pipeline::<Init>::new(None)?;
/// let _ = p.deploy_and_verify().await?;
/// # Ok(())
/// # }
/// ```
///
/// # Safety
///
/// `Pipeline<State>` is safe to move and consume. State transitions are
/// type-checked and do not require unsafe caller guarantees.
pub struct Pipeline<State> {
    config: Config,
    state: State,
    _marker: PhantomData<State>,
}

// ---------------------------------------------------------------------------
// Init → Authenticated
// ---------------------------------------------------------------------------

impl Pipeline<Init> {
    /// Initializes the pipeline with a specific configuration.
    ///
    /// If `config` is `None`, it attempts to load from environment variables.
    ///
    /// # Errors
    ///
    /// - [`DeployError::Config`] if `config` is None and env vars are missing.
    /// - [`DeployError::Dependency`] if `az` or `cargo` cannot be found.
    pub fn new(config: Option<Config>) -> Result<Self> {
        // Pre-flight dependency checks — fail fast before any cloud calls.
        which::which("az")
            .map_err(|_| DeployError::Dependency("Azure CLI ('az') not found".into()))?;
        which::which("cargo")
            .map_err(|_| DeployError::Dependency("Rust Toolchain ('cargo') not found".into()))?;

        let config = match config {
            Some(c) => c,
            None => Config::from_env()?,
        };

        info!(app = %config.app_name, location = %config.location, "Pipeline initialised");

        Ok(Self {
            config,
            state: Init,
            _marker: PhantomData,
        })
    }

    /// Acquires an Azure CLI credential and verifies it can mint a token.
    ///
    /// Uses [`reliable_op`] to retry transient auth failures (e.g. token
    /// cache refresh race conditions).
    ///
    /// # Learning: `Arc<dyn TokenCredential>`
    ///
    /// `Arc` (Atomic Reference Counting) is Rust's thread-safe
    /// shared-ownership pointer. We need it because the credential is
    /// shared across multiple pipeline stages (authenticate, provision,
    /// deploy) which may run on different async tasks.
    ///
    /// `dyn TokenCredential` is a **trait object** — it erases the
    /// concrete type and allows any credential implementation.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rustlift::pipeline::{Init, Pipeline};
    ///
    /// # async fn demo() -> rustlift::errors::Result<()> {
    /// # std::env::set_var(
    /// #     "AZURE_SUBSCRIPTION_ID",
    /// #     "00000000-0000-0000-0000-000000000000",
    /// # );
    /// let init = Pipeline::<Init>::new(None)?;
    /// let authed = init.authenticate().await?;
    /// assert_eq!(
    ///     std::any::type_name_of_val(&authed).contains("Authenticated"),
    ///     true
    /// );
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`DeployError::Auth`] if `az login` has not been run or the
    ///   session has expired.
    ///
    /// # Panics
    ///
    /// This function does not panic.
    ///
    /// # Safety
    ///
    /// Safe to call. Credential acquisition is handled internally and
    /// requires no unsafe preconditions from the caller.
    pub async fn authenticate(self) -> Result<Pipeline<Authenticated>> {
        info!("🔐 [1/4] Authenticating via Azure CLI...");

        let creds = reliable_op("Auth Handshake", || async {
            let credential = AzureCliCredential::new();
            // Verify the token immediately — fail fast before provisioning.
            credential
                .get_token(&["https://management.azure.com/.default"])
                .await
                .map_err(DeployError::Auth)?;
            Ok(Arc::new(credential) as Arc<dyn TokenCredential>)
        })
        .await?;

        Ok(Pipeline {
            config: self.config,
            state: Authenticated { creds },
            _marker: PhantomData,
        })
    }
}

// ---------------------------------------------------------------------------
// Authenticated → InfraReady
// ---------------------------------------------------------------------------

impl Pipeline<Authenticated> {
    /// Idempotently provisions a Resource Group, App Service Plan
    /// (Linux/B1), and Web App configured for custom binary deployment.
    ///
    /// All ARM calls go through [`reliable_op`] for transient-failure
    /// resilience.
    ///
    /// # Azure Configuration Applied
    ///
    /// | Setting                    | Value                          |
    /// |----------------------------|--------------------------------|
    /// | `linux_fx_version`         | `DOTNETCORE\|8.0` (base image) |
    /// | `app_command_line`         | `sh startup.sh`                |
    /// | `WEBSITES_PORT`            | `8080`                         |
    /// | `WEBSITE_RUN_FROM_PACKAGE` | `1`                            |
    /// | `https_only`               | `true`                         |
    ///
    /// # Learning: Idempotent Provisioning
    ///
    /// The code uses `create_or_update` rather than separate `create` and
    /// `update` calls. This means running the pipeline twice produces
    /// the same result — a crucial property for deployment automation
    /// where retries and re-runs are common.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rustlift::pipeline::{Init, Pipeline};
    ///
    /// # async fn demo() -> rustlift::errors::Result<()> {
    /// # std::env::set_var(
    /// #     "AZURE_SUBSCRIPTION_ID",
    /// #     "00000000-0000-0000-0000-000000000000",
    /// # );
    /// let infra = Pipeline::<Init>::new(None)?
    ///     .authenticate()
    ///     .await?
    ///     .ensure_infrastructure()
    ///     .await?;
    /// assert_eq!(
    ///     std::any::type_name_of_val(&infra).contains("InfraReady"),
    ///     true
    /// );
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`DeployError::Infra`] if any ARM call fails or returns non-2xx.
    ///
    /// # Panics
    ///
    /// Panics only if the hard-coded ARM endpoint
    /// `https://management.azure.com` becomes an invalid URL.
    ///
    /// # Safety
    ///
    /// Safe to call. All Azure SDK calls are encapsulated and no unsafe
    /// caller contract is required.
    pub async fn ensure_infrastructure(self) -> Result<Pipeline<InfraReady>> {
        info!("🏗️  [2/4] Converging Infrastructure...");
        let cfg = self.config.clone();
        let creds = self.state.creds.clone();

        reliable_op("Azure Provisioning (Group)", || {
            let cfg = cfg.clone();
            let creds = creds.clone();
            async move { ensure_resource_group(&cfg, creds).await }
        })
        .await?;

        reliable_op("Azure Provisioning (Plan)", || {
            let cfg = cfg.clone();
            let creds = creds.clone();
            async move {
                let plan_id = ensure_app_service_plan(&cfg, creds).await?;
                Ok(plan_id)
            }
        })
        .await?;

        // We need to pass the plan_id to the web app provisioning
        let plan_id = format!(
            "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Web/serverfarms/{}-plan",
            cfg.sub_id, cfg.rg_name, cfg.app_name
        );

        reliable_op("Azure Provisioning (App)", || {
            let cfg = cfg.clone();
            let creds = creds.clone();
            let plan_id = plan_id.clone();
            async move { ensure_web_app(&cfg, creds, &plan_id).await }
        })
        .await?;

        Ok(Pipeline {
            config: self.config,
            state: InfraReady {
                creds: self.state.creds,
            },
            _marker: PhantomData,
        })
    }
}

// --- Infrastructure Helpers ---

async fn ensure_resource_group(cfg: &Config, creds: Arc<dyn TokenCredential>) -> Result<()> {
    let resources_client = ResourcesClient::new(
        azure_core::Url::parse("https://management.azure.com").expect("Invalid Azure URL"),
        creds,
        vec!["https://management.azure.com/.default".to_string()],
        azure_core::ClientOptions::default(),
    );
    let rg_client = resources_client.resource_groups_client();

    if rg_client
        .get(cfg.rg_name.to_string(), cfg.sub_id.to_string())
        .await
        .is_err()
    {
        let rg = ResourceGroup::new(cfg.location.to_string());
        rg_client
            .create_or_update(cfg.rg_name.to_string(), rg, cfg.sub_id.to_string())
            .await
            .map_err(|e| DeployError::Infra(format!("RG Error: {e}")))?;
    }
    Ok(())
}

async fn ensure_app_service_plan(cfg: &Config, creds: Arc<dyn TokenCredential>) -> Result<String> {
    let web_client = WebSiteManagementClient::new(
        azure_core::Url::parse("https://management.azure.com").expect("Invalid Azure URL"),
        creds,
        vec!["https://management.azure.com/.default".to_string()],
        azure_core::ClientOptions::default(),
    );
    let plan_name = format!("{}-plan", cfg.app_name);

    let resource = Resource::new(cfg.location.to_string());
    let mut plan = AppServicePlan::new(resource);
    plan.resource.kind = Some("linux".into());
    plan.sku = Some(SkuDescription {
        name: Some("B1".into()),
        tier: Some("Basic".into()),
        ..Default::default()
    });
    plan.properties = Some(app_service_plan::Properties {
        reserved: Some(true), // Critical for Linux
        ..Default::default()
    });

    // Workaround for azure_mgmt_web 0.21.0 deserialization bug
    let response = web_client
        .app_service_plans_client()
        .create_or_update(
            cfg.rg_name.to_string(),
            &plan_name,
            plan,
            cfg.sub_id.to_string(),
        )
        .send()
        .await
        .map_err(|e| DeployError::Infra(format!("Plan Error: {e}")))?;

    let status = response.into_raw_response().status();
    if !status.is_success() {
        return Err(DeployError::Infra(format!(
            "HTTP {status} from App Service Plan API"
        )));
    }

    Ok(format!(
        "/subscriptions/{}/resourceGroups/{}/providers/Microsoft.Web/serverfarms/{}",
        cfg.sub_id, cfg.rg_name, plan_name
    ))
}

async fn ensure_web_app(
    cfg: &Config,
    creds: Arc<dyn TokenCredential>,
    plan_id: &str,
) -> Result<()> {
    let web_client = WebSiteManagementClient::new(
        azure_core::Url::parse("https://management.azure.com").expect("Invalid Azure URL"),
        creds,
        vec!["https://management.azure.com/.default".to_string()],
        azure_core::ClientOptions::default(),
    );

    let resource = Resource::new(cfg.location.to_string());
    let mut site = Site::new(resource);
    site.resource.kind = Some("app,linux".into());

    let site_config = SiteConfig {
        linux_fx_version: Some("DOTNETCORE|8.0".into()),
        app_command_line: Some("cd /home/site/wwwroot && sh startup.sh".into()),
        app_settings: vec![
            NameValuePair {
                name: Some("WEBSITES_PORT".into()),
                value: Some("8080".into()),
            },
            // Prevent Oryx from attempting to "build" our pre-compiled binary.
            // Without this, Oryx detects the dotnet runtime stack and tries
            // to run dotnet build, which fails for a Rust binary.
            NameValuePair {
                name: Some("SCM_DO_BUILD_DURING_DEPLOYMENT".into()),
                value: Some("false".into()),
            },
        ],
        ..Default::default()
    };

    site.properties = Some(site::Properties {
        server_farm_id: Some(plan_id.to_string()),
        site_config: Some(site_config),
        https_only: Some(true),
        ..Default::default()
    });

    // Workaround for azure_mgmt_web 0.21.0 deserialization bug
    let response = web_client
        .web_apps_client()
        .create_or_update(
            cfg.rg_name.to_string(),
            cfg.app_name.to_string(),
            site,
            cfg.sub_id.to_string(),
        )
        .send()
        .await
        .map_err(|e| DeployError::Infra(format!("WebApp Error: {e}")))?;

    let status = response.into_raw_response().status();
    if !status.is_success() {
        return Err(DeployError::Infra(format!(
            "HTTP {status} from Web App API"
        )));
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// InfraReady → ArtifactReady
// ---------------------------------------------------------------------------

impl Pipeline<InfraReady> {
    /// Cross-compiles the server binary via `cross` and bundles it with
    /// `startup.sh` into a deployable zip archive.
    ///
    /// The zip includes two entries:
    /// - `server` — the `x86_64-unknown-linux-musl` release binary
    ///   (mode `0o755`).
    /// - `startup.sh` — the process wrapper that uses `exec` for signal
    ///   propagation.
    ///
    /// # Learning: `spawn_blocking`
    ///
    /// Zip creation involves synchronous disk I/O (reading a large binary,
    /// writing compressed data). Running this on the async runtime would
    /// **block** the Tokio worker thread, starving other tasks.
    ///
    /// `tokio::task::spawn_blocking` moves the work to a dedicated
    /// thread pool designed for blocking operations, keeping the async
    /// runtime responsive.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rustlift::pipeline::{Init, Pipeline};
    ///
    /// # async fn demo() -> rustlift::errors::Result<()> {
    /// # std::env::set_var(
    /// #     "AZURE_SUBSCRIPTION_ID",
    /// #     "00000000-0000-0000-0000-000000000000",
    /// # );
    /// let artifact = Pipeline::<Init>::new(None)?
    ///     .authenticate()
    ///     .await?
    ///     .ensure_infrastructure()
    ///     .await?
    ///     .build_and_package()
    ///     .await?;
    /// assert_eq!(
    ///     std::any::type_name_of_val(&artifact).contains("ArtifactReady"),
    ///     true
    /// );
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`DeployError::Build`] if `cross build` returns non-zero or the
    ///   binary is missing.
    /// - [`DeployError::Io`] if any file read/write fails.
    /// - [`DeployError::Zip`] if the archive cannot be finalised.
    /// - [`DeployError::JoinError`] if the background zip task panics or is
    ///   cancelled.
    ///
    /// # Panics
    ///
    /// This function does not panic.
    ///
    /// # Safety
    ///
    /// Safe to call. Blocking file work is moved to
    /// [`tokio::task::spawn_blocking`] and does not rely on unsafe caller
    /// behavior.
    pub async fn build_and_package(self) -> Result<Pipeline<ArtifactReady>> {
        info!("📦 [3/4] Building Release...");
        let cfg = self.config.clone();

        // ── A. Cross-compile for Linux musl ─────────────────────────
        reliable_op("Cargo Build", || async {
            let status = tokio::process::Command::new("cross")
                .args([
                    "build",
                    "--release",
                    "--target",
                    "x86_64-unknown-linux-musl",
                ])
                .status()
                .await
                .map_err(|e| DeployError::Io {
                    source: e,
                    context: "Spawning cross".into(),
                })?;

            if !status.success() {
                return Err(DeployError::Build(
                    "Compilation failed (ensure target is valid)".into(),
                ));
            }
            Ok(())
        })
        .await?;

        // ── B. Zip creation (blocking I/O, offloaded) ───────────────
        let zip_path = PathBuf::from("deploy.zip");
        let zip_clone = zip_path.clone();
        let bin_name = cfg.binary_name.clone();

        let bin_path = PathBuf::from(format!(
            "target/x86_64-unknown-linux-musl/release/{}",
            cfg.binary_name
        ));

        if !bin_path.exists() {
            return Err(DeployError::Build(format!(
                "Binary not found at {}",
                bin_path.display()
            )));
        }

        info!("   Compressing Artifact (Off-thread)...");

        // Learning: Extracted helper for cognitive clarity
        compress_artifact(zip_clone.clone(), bin_path, bin_name).await?;

        Ok(Pipeline {
            config: self.config,
            state: ArtifactReady {
                creds: self.state.creds,
                zip_path,
            },
            _marker: PhantomData,
        })
    }
}

/// Helper to compress the binary and startup script into a zip archive.
///
/// This runs on a blocking thread to avoid stalling the async runtime.
async fn compress_artifact(zip_path: PathBuf, bin_path: PathBuf, bin_name: String) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        use std::io::Write;
        let file = std::fs::File::create(&zip_path).map_err(|e| DeployError::Io {
            source: e,
            context: "Creating zip file".into(),
        })?;

        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::FileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o755);

        // Entry 1: the server binary
        zip.start_file(&bin_name, options)?;
        let data = std::fs::read(&bin_path).map_err(|e| DeployError::Io {
            source: e,
            context: "Reading binary".into(),
        })?;
        zip.write_all(&data).map_err(|e| DeployError::Io {
            source: e,
            context: "Writing to zip".into(),
        })?;

        // Entry 2: startup.sh — generated dynamically so the binary name
        // matches the actual crate output. We skip `chmod` because the zip
        // entry already sets unix_permissions(0o755), and Azure App Service
        // may mount /home/site/wwwroot as read-only after zipdeploy.
        zip.start_file("startup.sh", options)?;
        let startup_script = format!(
            "#!/bin/sh\n# Auto-generated — exec replaces shell for clean signal propagation\nexec ./{bin_name}\n"
        );
        zip.write_all(startup_script.as_bytes())
            .map_err(|e| DeployError::Io {
                source: e,
                context: "Writing startup.sh to zip".into(),
            })?;

        zip.finish()?;
        Ok(())
    })
    .await?
}

// ---------------------------------------------------------------------------
// ArtifactReady → Live
// ---------------------------------------------------------------------------

impl Pipeline<ArtifactReady> {
    /// Uploads the zip artifact via `az webapp deployment source config-zip`
    /// and polls the `/health` endpoint until it returns HTTP 2xx.
    ///
    /// Both the CLI upload and the health poll use [`reliable_op`] for
    /// automatic retry with exponential backoff.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rustlift::pipeline::{Init, Pipeline};
    ///
    /// # async fn demo() -> rustlift::errors::Result<()> {
    /// # std::env::set_var(
    /// #     "AZURE_SUBSCRIPTION_ID",
    /// #     "00000000-0000-0000-0000-000000000000",
    /// # );
    /// let live = Pipeline::<Init>::new(None)?
    ///     .authenticate()
    ///     .await?
    ///     .ensure_infrastructure()
    ///     .await?
    ///     .build_and_package()
    ///     .await?
    ///     .deploy_and_verify()
    ///     .await?;
    /// assert_eq!(std::any::type_name_of_val(&live).contains("Live"), true);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`DeployError::Cli`] if the `az` command returns a non-zero exit
    ///   code.
    /// - [`DeployError::PathEncoding`] if the deploy zip path is not valid
    ///   UTF-8.
    /// - [`DeployError::Io`] if spawning the Azure CLI process fails.
    /// - [`DeployError::Health`] or [`DeployError::Network`] if the health
    ///   endpoint is unreachable within the retry window.
    ///
    /// # Panics
    ///
    /// This function does not panic.
    ///
    /// # Safety
    ///
    /// Safe to call. Process execution and HTTP polling are contained
    /// within safe abstractions.
    /// Uploads the zip artifact directly to the Kudu SCM endpoint.
    ///
    /// # Reliability
    /// - Retries on network errors.
    /// - Validates HTTP 200 OK from Kudu.
    async fn deploy_with_kudu(&self) -> Result<()> {
        info!("   Fetching Kudu credentials...");

        // 1. Initialize Management Client
        let web_client = WebSiteManagementClient::new(
            azure_core::Url::parse("https://management.azure.com").expect("Invalid Azure URL"),
            self.state.creds.clone(),
            vec!["https://management.azure.com/.default".to_string()],
            azure_core::ClientOptions::default(),
        );

        // 2. Fetch Publishing Credentials
        let publishing_creds = web_client
            .web_apps_client()
            .list_publishing_credentials(
                self.config.app_name.resource_group().0,
                self.config.app_name.0.clone(),
                self.config.sub_id.0.clone(),
            )
            .await
            .map_err(|e| {
                DeployError::Infra(format!("Failed to list publishing credentials: {e}"))
            })?;

        // 3. Extract User/Pass
        // Assuming Response Body is User -> Properties
        let properties = publishing_creds.properties.ok_or_else(|| {
            DeployError::Infra("Publishing credentials properties missing".to_string())
        })?;

        let username = properties.publishing_user_name;
        let password = properties.publishing_password.ok_or_else(|| {
            DeployError::Infra("Publishing credentials password missing".to_string())
        })?;

        info!("   Found credentials for user: {}", username);

        // 4. POST zip to Kudu
        let kudu_url = format!(
            "https://{}.scm.azurewebsites.net/api/zipdeploy",
            self.config.app_name
        );

        // Read zip file content
        let file_content =
            tokio::fs::read(&self.state.zip_path)
                .await
                .map_err(|e| DeployError::Io {
                    source: e,
                    context: format!("Reading zip artifact at {}", self.state.zip_path.display()),
                })?;

        // Perform upload via reqwest
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300)) // 5 minutes upload timeout
            .build()
            .map_err(|e| DeployError::Infra(format!("Reqwest client build failed: {e}")))?;

        let response = client
            .post(&kudu_url)
            .basic_auth(username, Some(password))
            .body(file_content)
            .send()
            .await
            .map_err(DeployError::Network)?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response
                .text()
                .await
                .unwrap_or_else(|_| "<no body>".to_string());
            return Err(DeployError::Infra(format!(
                "Kudu upload failed with status {status}: {text}"
            )));
        }

        info!("✅ Kudu ZipDeploy successful!");
        Ok(())
    }

    /// Deploys the artifact to Azure and verifies the health endpoint.
    ///
    /// This method uses the Kudu `ZipDeploy` API to upload the artifact and then
    /// polls the application's health endpoint until it returns a 200 OK status
    /// or the timeout is reached.
    ///
    /// # Errors
    ///
    /// Returns a `DeployError` if:
    /// - The Kudu `ZipDeploy` fails (network or infrastructure error).
    /// - The health check times out or returns a non-success status.
    pub async fn deploy_and_verify(self) -> Result<Pipeline<Live>> {
        info!("🚀 [4/4] Deploying to Azure...");
        let cfg = self.config.clone();

        // ── A. Kudu ZipDeploy (Native) ──────────────────────────────
        reliable_op("Kudu ZipDeploy", || async { self.deploy_with_kudu().await }).await?;

        // ── B. Health Verification ──────────────────────────────────
        info!("🏥 Verifying Health...");
        let url = format!("https://{}.azurewebsites.net/health", cfg.app_name);
        let client = reqwest::Client::new();

        reliable_op("Health Check", || async {
            let resp = client
                .get(&url)
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await?;

            if resp.status().is_success() {
                Ok(())
            } else {
                Err(DeployError::Health(format!("Status: {}", resp.status())))
            }
        })
        .await?;

        Ok(Pipeline {
            config: self.config.clone(),
            state: Live,
            _marker: PhantomData,
        })
    }
}
