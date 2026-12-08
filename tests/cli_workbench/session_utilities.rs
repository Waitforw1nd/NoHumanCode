use super::*;
#[path = "../support/mcp_fixture.rs"]
pub(super) mod mcp_fixture;
use std::{fs, io::Write, path::Path, process::Stdio};

fn command(data: &Path, workspace: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_coda"));
    c.arg("--data-dir")
        .arg(data)
        .arg("--workspace")
        .arg(workspace)
        .env_remove("CODA_MCP_HTTP_SERVERS")
        .env_remove("CODA_KEY_POOLS");
    c
}

fn decoded(out: std::process::Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn doctor_and_mcp_listing_are_read_only_and_distinguish_sources_and_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let data = tmp.path().join("uninitialized");
    fs::create_dir_all(workspace.join(".coda")).unwrap();
    fs::write(workspace.join(".mcp.json"),r#"{"mcpServers":{"disabled":{"command":"ignored","disabled":true},"docs":{"command":"local-docs"},"active":{"command":"base"}}}"#).unwrap();
    fs::write(
        workspace.join(".coda/mcp.json"),
        r#"{"mcpServers":{"active":{"command":"override"}}}"#,
    )
    .unwrap();
    let servers = json!([{"workspace":workspace,"name":"docs","url":"https://docs.example/mcp","oauth":{"issuer":"https://auth.example/tenant","clientId":"coda","scopes":["docs.read"]}},
        {"workspace":workspace,"name":"remote","url":"https://example.org/mcp","bearerTokenEnv":"CODA_TEST_BEARER_READINESS"}]);
    let report = decoded(
        command(&data, &workspace)
            .args(["--json", "mcp", "list"])
            .env("CODA_MCP_HTTP_SERVERS", servers.to_string())
            .env("CODA_TEST_BEARER_READINESS", "test-only-must-not-appear")
            .output()
            .unwrap(),
    );
    let rows = report["servers"].as_array().unwrap();
    for (source, name, status) in [
        (".mcp.json", "docs", "shadowed by HTTP namespace"),
        (".mcp.json", "disabled", "disabled"),
        (".mcp.json", "active", "overridden by .coda/mcp.json"),
        (".coda/mcp.json", "active", "enabled"),
    ] {
        assert!(
            rows.iter()
                .any(|r| r["source"] == source && r["name"] == name && r["status"] == status),
            "{rows:?}"
        );
    }
    assert!(
        rows.iter()
            .any(|r| r["name"] == "docs" && r["authentication"] == "OAuth login required")
    );
    assert!(
        rows.iter()
            .any(|r| r["name"] == "remote" && r["authentication"] == "Bearer ready")
    );
    assert!(!report.to_string().contains("test-only-must-not-appear"));
    fs::write(workspace.join(".mcp.json"), "{broken").unwrap();
    let doctor = decoded(
        command(&data, &workspace)
            .args(["--json", "doctor"])
            .output()
            .unwrap(),
    );
    assert_eq!(doctor["database"]["state"], "absent");
    assert_eq!(doctor["instance_lock"], "absent");
    assert!(!doctor["mcp"]["issues"].as_array().unwrap().is_empty());
    assert!(!data.exists(), "basic diagnostics created a data directory");
}

#[test]
fn probe_stdio_fixture() {
    if mcp_fixture::serve_if_child() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("no-database");
    let cfg = mcp_fixture::server("session_utilities::probe_stdio_fixture");
    fs::write(
        tmp.path().join(".mcp.json"),
        json!({"mcpServers":{"local":cfg}}).to_string(),
    )
    .unwrap();
    let report = decoded(
        command(&data, tmp.path())
            .args(["mcp", "list", "--json", "--probe"])
            .output()
            .unwrap(),
    );
    assert_eq!(report["servers"][0]["tool_count"], 1);
    assert!(!data.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_and_reopen_preserves_latest_fork_todo_receipt() {
    async fn model(Json(body): Json<Value>) -> impl IntoResponse {
        let latest = body["messages"].as_array().unwrap().last().unwrap();
        let todo = match (latest["role"].as_str(), latest["content"].as_str()) {
            (Some("user"), Some("set original list")) => Some("original checklist"),
            (Some("user"), Some("set branch list")) => Some("updated branch checklist"),
            _ => None,
        };
        let (delta, finish) = if let Some(name) = todo {
            let args =
                json!({"todos":[{"id":"one","content":name,"status":"in_progress"}]}).to_string();
            (
                json!({"tool_calls":[{"index":0,"id":uuid::Uuid::new_v4().to_string(),"type":"function","function":{"name":"todo_write","arguments":args}}]}),
                "tool_calls",
            )
        } else {
            (json!({"content":"done"}), "stop")
        };
        let chunk = json!({"choices":[{"delta":delta,"finish_reason":finish}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}});
        (
            [("content-type", "text/event-stream")],
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        )
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/v1/chat/completions", post(model)),
        )
        .await
        .unwrap()
    });
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let launch = |args: &[&str], input: &str| {
        let mut child = command(&data, tmp.path())
            .args(args)
            .env("OPENAI_API_KEY", "fixture-todo-key")
            .env("OPENAI_BASE_URL", &base)
            .env("CODA_MODEL", "gpt-fixture")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let mut input = String::from("set original list\n/fork todo-branch\nset branch list\n");
    for i in 0..34 {
        input.push_str(&format!("follow up {i}\n"));
    }
    input.push_str("/compact\n/exit\n");
    let first = launch(&["chat"], &input);
    assert!(first.contains("Context compacted"), "{first}");
    let after = launch(
        &["chat", "--resume", "todo-branch"],
        "/todos\n/fork nested-branch\n/todos\n/exit\n",
    );
    assert_eq!(
        after.matches("updated branch checklist").count(),
        2,
        "{after}"
    );
    assert!(!after.contains("original checklist"));
    let original = launch(
        &["chat", "--resume", "set original list"],
        "/todos\n/exit\n",
    );
    assert!(
        original.contains("original checklist") && !original.contains("updated branch checklist")
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_exports_inherited_history_and_preserves_original_and_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("repo");
    fs::create_dir(&workspace).unwrap();
    let data = tmp.path().join("data");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/v1/chat/completions", post(recording_completions))
        .with_state(RecordingMockLlm {
            requests: requests.clone(),
            replies: Arc::new(vec![
                ("source answer".into(), (11, 3, 14)),
                ("branch answer".into(), (12, 4, 16)),
            ]),
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let launch = || {
        let mut c = command(&data, &workspace);
        c.env("OPENAI_BASE_URL", &base)
            .env("OPENAI_API_KEY", "fixture-fork-private-value")
            .env("CODA_MODEL", "gpt-test");
        c
    };
    let original = decoded(
        launch()
            .args([
                "--json",
                "ask",
                "source question fixture-fork-private-value",
            ])
            .output()
            .unwrap(),
    );
    let original_id = original["session_id"].as_str().unwrap();
    let mut child = launch()
        .args(["chat", "--resume", original_id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(),"/fork alternative\nbranch-only question\n/export branch.md\n/resume {original_id}\n/export original.md\n/exit").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("共用同一工作目录"),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let branch = fs::read_to_string(workspace.join("branch.md")).unwrap();
    let old = fs::read_to_string(workspace.join("original.md")).unwrap();
    assert!(
        branch.contains("source question")
            && branch.contains("source answer")
            && branch.contains("branch answer")
    );
    assert!(old.contains("source answer") && !old.contains("branch-only"));
    assert!(
        !branch.contains("fixture-fork-private-value")
            && !old.contains("fixture-fork-private-value")
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert!(
        requests.lock().unwrap()[1].1["messages"]
            .to_string()
            .contains("source answer")
    );
    let before = fs::read_dir(&data)
        .unwrap()
        .map(|d| d.unwrap().file_name())
        .collect::<std::collections::BTreeSet<_>>();
    let diagnostic = decoded(launch().args(["--json", "doctor"]).output().unwrap());
    assert_eq!(diagnostic["database"]["integrity"], "ok", "{diagnostic}");
    assert_eq!(diagnostic["database"]["schema"], "current");
    assert_eq!(diagnostic["database"]["interrupted_tasks"], 0);
    assert!(
        !diagnostic
            .to_string()
            .contains("fixture-fork-private-value")
    );
    assert_eq!(
        before,
        fs::read_dir(&data)
            .unwrap()
            .map(|d| d.unwrap().file_name())
            .collect()
    );
    server.abort();
}
