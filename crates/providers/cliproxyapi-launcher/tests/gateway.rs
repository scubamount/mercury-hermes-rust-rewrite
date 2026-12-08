use hermes_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::process::{Child, Command};

const BINARY: &str = env!("CARGO_BIN_EXE_hermes-cliproxyapi-gateway");

async fn start_owner(root: &Path) -> (Child, owner::OwnerConnection) {
    let process = Command::new(BINARY)
        .args(["gateway", "run", "--ephemeral-token", "--port", "0", "--data-dir"])
        .arg(root)
        .env("HERMES_RUST_PROVIDER_KIND", "auto")
        .env("HERMES_RUST_BASE_URL", "http://127.0.0.1:1/v1")
        .env("HERMES_RUST_MODEL", "operator-model")
        .env_remove("HERMES_RUST_API_KEY")
        .env_remove("HERMES_RUST_CLIPROXYAPI_SETTINGS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let owner = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(owner) = owner::discover(root).await.unwrap() {
                break owner;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    (process, owner)
}

async fn invoke(command: &mut Command) -> Output {
    tokio::time::timeout(Duration::from_secs(10), command.kill_on_drop(true).output())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn gateway_environment_overrides_a_preferred_profile_endpoint() {
    hermes_cliproxyapi_plugin::register();
    let profile = TempDir::new().unwrap();
    let root = profile.path();
    std::fs::write(
        root.join("config.yaml"),
        r#"
cliproxyapi:
  instances:
    work: {base_url: 'http://127.0.0.1:2', key_env: MERCURY_CPA_FIXTURE_KEY}
model: {provider: cpa-work, default: saved-model}
"#,
    )
    .unwrap();
    std::fs::write(root.join(".env"), "MERCURY_CPA_FIXTURE_KEY=fixture-client\n").unwrap();
    assert!(
        hermes_engine::models::configured_cliproxyapi(root)
            .iter()
            .any(|entry| entry.preferred && entry.config.model == "saved-model")
    );

    let (mut process, owner) = start_owner(root).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let session = client.request("session.create", json!({})).await.unwrap();
    let info = client
        .request("session.info", json!({"session_id": session["session_id"]}))
        .await
        .unwrap();
    assert_eq!(info["model"], "operator-model");
    client.close();
    owner.stop().await.unwrap();
    assert!(process.wait().await.unwrap().success());
}

#[tokio::test]
async fn gateway_reports_missing_session_as_structured_rpc_error() {
    let profile = TempDir::new().unwrap();
    let root = profile.path();
    let (mut process, owner) = start_owner(root).await;
    let missing = invoke(
        Command::new(BINARY)
            .args(["gateway", "admin", "--data-dir"])
            .arg(root)
            .args([
                "sessions",
                "get",
                "--params",
                r#"{"session_id":"01234567-89ab-cdef-0123-456789abcdef"}"#,
            ]),
    )
    .await;

    owner.stop().await.unwrap();
    assert!(process.wait().await.unwrap().success());
    assert!(!missing.status.success(), "missing session unexpectedly succeeded");
    assert!(missing.stdout.is_empty());
    let report: Value = serde_json::from_slice(&missing.stderr).unwrap_or_else(|error| {
        panic!("{error}: {}", String::from_utf8_lossy(&missing.stderr))
    });
    assert_eq!(report["error"]["stage"], "rpc");
    assert_eq!(report["error"]["code"], 4004);
    assert_eq!(report["error"]["data"]["reason"], "not_found");
}

#[tokio::test]
async fn gateway_reports_invalid_port_on_startup() {
    let invalid = invoke(Command::new(BINARY).args(["gateway", "run", "--port", "invalid"])).await;
    assert!(!invalid.status.success());
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.contains("Invalid port"), "{stderr}");
}
