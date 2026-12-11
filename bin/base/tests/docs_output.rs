//! Subprocess tests for documentation output on redirected stdout.

use std::time::Duration;

use axum::{Router, routing::get};
use rstest::rstest;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, process::Command, time::timeout};

#[rstest]
#[case("json")]
#[case("pretty")]
#[tokio::test]
async fn docs_stdout_contains_only_the_requested_output(#[case] format: &str) {
    let home = TempDir::new().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/test.md", get(|| async { "# Test page\n\nTest body.\n" }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let output = timeout(
        Duration::from_secs(10),
        Command::new(env!("CARGO_BIN_EXE_base"))
            .args(["docs", "/test", "--format", format, "--docs-url", &origin])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("RUST_LOG", "info")
            .env("BASE_NODE_LOG_VERBOSITY", "3")
            .env("BASE_NODE_LOG_FORMAT", "json")
            .env("BASE_NODE_METRICS_ENABLED", "true")
            .env("BASE_NODE_METRICS_ADDR", "127.0.0.1")
            .env("BASE_NODE_METRICS_PORT", "0")
            .env_remove("BASE_CHAIN")
            .env_remove("BASE_NODE_LOG_DIR")
            .env_remove("NO_COLOR")
            .kill_on_drop(true)
            .output(),
    )
    .await;
    server.abort();
    let output = output.unwrap().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8(output.stdout).unwrap();
    if format == "json" {
        let result = serde_json::from_str::<Value>(&stdout).unwrap_or_else(|error| {
            panic!("expected one JSON value on stdout: {error}\n{stdout}");
        });
        assert_eq!(
            result,
            json!({
                "title": "Test page",
                "path": "/test",
                "url": format!("{origin}/test"),
                "markdown": "# Test page\n\nTest body.\n",
            })
        );
    } else {
        assert!(stdout.contains("Test body."));
        assert!(stdout.contains(&format!("Source: {origin}/test")));
        assert!(!stdout.contains('\x1b'));
        assert!(!stdout.contains("Serving metrics"));
    }
}
