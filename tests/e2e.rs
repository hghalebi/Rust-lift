use std::path::Path;
use std::process::Command;
use std::time::Duration;
use uuid::Uuid;

const AZURE_LOCATION: &str = "eastus";

fn get_subscription_id() -> String {
    std::env::var("AZURE_SUBSCRIPTION_ID").expect("AZURE_SUBSCRIPTION_ID must be set")
}

struct TestContext {
    app_name: String,
    rg_name: String,
}

impl TestContext {
    fn new(prefix: &str) -> Self {
        let uuid = Uuid::new_v4().simple().to_string();
        let app_name = format!("{}-{}", prefix, &uuid[0..8]);
        let rg_name = format!("{}-rg", app_name);
        Self { app_name, rg_name }
    }

    fn deploy(&self, fixture_path: &Path, binary_name: Option<&str>) {
        println!("🚀 Deploying {} from {:?}", self.app_name, fixture_path);

        let mut cmd = Command::new("cargo");
        cmd.args(["run", "--bin", "rustlift", "--", "deploy"]);
        cmd.arg("--subscription-id").arg(get_subscription_id());
        cmd.arg("--app-name").arg(&self.app_name);
        cmd.arg("--location").arg(AZURE_LOCATION);
        cmd.env("DOCKER_DEFAULT_PLATFORM", "linux/amd64");

        if let Some(bin) = binary_name {
            cmd.arg("--binary-name").arg(bin);
        }

        // Run from the fixture directory so that cargo detects the correct Cargo.toml
        cmd.current_dir(fixture_path);

        // Use the rustlift binary from the workspace root (relative to fixture)
        // Actually, 'cargo run --bin rustlift' needs to run from workspace root
        // BUT we want it to act on the fixture.
        // The current implementation of rustlift assumes it runs in the target project dir.
        // So we must run the *compiled* rustlift binary from the fixture dir.

        let workspace_root = std::env::current_dir().unwrap();
        let rustlift_bin = workspace_root.join("target/debug/rustlift");

        // Ensure rustlift is built
        let build_status = Command::new("cargo")
            .args(["build", "--bin", "rustlift"])
            .current_dir(&workspace_root)
            .status()
            .expect("Failed to build rustlift");
        assert!(build_status.success(), "Failed to build rustlift binary");

        let mut deploy_cmd = Command::new(&rustlift_bin);
        deploy_cmd.arg("deploy");
        deploy_cmd
            .arg("--subscription-id")
            .arg(get_subscription_id());
        deploy_cmd.arg("--app-name").arg(&self.app_name);
        deploy_cmd.arg("--location").arg(AZURE_LOCATION);
        deploy_cmd.env("DOCKER_DEFAULT_PLATFORM", "linux/amd64");

        if let Some(bin) = binary_name {
            deploy_cmd.arg("--binary-name").arg(bin);
        }

        deploy_cmd.current_dir(fixture_path);

        // Pass necessary env vars
        deploy_cmd.env("RUST_LOG", "info");

        let status = deploy_cmd.status().expect("Failed to execute rustlift");
        assert!(status.success(), "Deployment failed for {}", self.app_name);
    }
}

impl Drop for TestContext {
    fn drop(&mut self) {
        println!("🧹 Cleaning up resource group: {}", self.rg_name);
        let status = Command::new("az")
            .args([
                "group",
                "delete",
                "--name",
                &self.rg_name,
                "--yes",
                "--no-wait",
            ])
            .status();

        if let Ok(s) = status {
            if !s.success() {
                eprintln!("⚠️ Failed to initiate deletion for {}", self.rg_name);
            }
        } else {
            eprintln!("⚠️ Failed to execute az group delete for {}", self.rg_name);
        }
    }
}

async fn verify_endpoint(app_name: &str, path: &str, expected_contain: &str) {
    let url = format!("https://{}.azurewebsites.net{}", app_name, path);
    println!("🔍 Verifying {}", url);

    let client = reqwest::Client::new();
    let mut attempts = 0;

    // Retry loop for cold start
    while attempts < 10 {
        match client.get(&url).send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    let text = resp.text().await.unwrap();
                    println!("✅ response: {}", text);
                    if text.contains(expected_contain) {
                        return;
                    }
                }
            }
            Err(e) => println!("   Retry {}/10: {}", attempts, e),
        }
        attempts += 1;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    panic!("❌ Failed to verify {} after multiple attempts", url);
}

#[tokio::test]
#[ignore] // Expensive/Slow
async fn test_e2e_basic() {
    let ctx = TestContext::new("e2e-basic");
    let fixture = std::fs::canonicalize("tests/fixtures/app-basic").unwrap();

    ctx.deploy(&fixture, None); // Should detect "app-basic" from Cargo.toml
    verify_endpoint(&ctx.app_name, "/", "Hello World").await;
}

#[tokio::test]
#[ignore]
async fn test_e2e_json() {
    let ctx = TestContext::new("e2e-json");
    let fixture = std::fs::canonicalize("tests/fixtures/app-json").unwrap();

    ctx.deploy(&fixture, None);
    verify_endpoint(&ctx.app_name, "/json", r#""value":42"#).await;
}

#[tokio::test]
#[ignore]
async fn test_e2e_state() {
    let ctx = TestContext::new("e2e-state");
    let fixture = std::fs::canonicalize("tests/fixtures/app-state").unwrap();

    ctx.deploy(&fixture, None);

    // Stateful verification
    verify_endpoint(&ctx.app_name, "/count", "Count: 1").await;
    verify_endpoint(&ctx.app_name, "/count", "Count: 2").await; // Should increment
}
