use super::*;
use std::{
    io::Write,
    process::{Output, Stdio},
};

fn with_stdin(command: &mut Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn empty_pipe_and_conflicting_aliases_fail_before_opening_store() {
    let temp = tempfile::tempdir().unwrap();
    for flags in [
        &["--json", "ask"][..],
        &["--json", "-p", "-"],
        &["-c", "--check"],
        &["-p", "q", "chat"],
        &["-c", "--legacy-data", "unused"],
    ] {
        let out = with_stdin(
            Command::new(env!("CARGO_BIN_EXE_coda"))
                .arg("--data-dir")
                .arg(temp.path())
                .args(flags),
            b"",
        );
        assert!(!out.status.success(), "{flags:?}");
        if flags.contains(&"--json") {
            let diagnostic = [out.stderr.as_slice(), out.stdout.as_slice()].concat();
            assert!(String::from_utf8_lossy(&diagnostic).contains("invalid_input"));
        }
    }
    assert!(!temp.path().join("coda.sqlite3").exists());
}

#[test]
fn startup_without_command_reaches_the_http_host() {
    let temp = tempfile::tempdir().unwrap();
    let held_port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = held_port.local_addr().unwrap().port().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_coda"))
        .arg("--data-dir")
        .arg(temp.path().join("data"))
        .arg("--workspace")
        .arg(temp.path().join("workspace"))
        .args(["--port", &port])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("无法监听端口"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_pipe_continue_and_resolve_session_names() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/chat/completions", post(recording_completions))
        .with_state(RecordingMockLlm {
            requests: requests.clone(),
            replies: Arc::new(vec![]),
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    let data = temp.path().join("data");
    std::fs::create_dir(&root).unwrap();
    let cli = |args: &[&str], stdin: &[u8]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_coda"));
        c.env("OPENAI_API_KEY", "sk-workbench-test")
            .env("OPENAI_BASE_URL", format!("http://{addr}/v1"))
            .env("CODA_MODEL", "local-test")
            .arg("--workspace")
            .arg(&root)
            .arg("--data-dir")
            .arg(&data)
            .args(args);
        let output = with_stdin(&mut c, stdin);
        assert!(
            output.status.success(),
            "stdout {}, stderr {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if args.contains(&"--json") {
            String::from_utf8(output.stdout).unwrap()
        } else {
            String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
        }
    };
    let first: Value =
        serde_json::from_str(&cli(&["--json", "-p", "检查日志"], b"line A\nline B\n")).unwrap();
    let id = first["session_id"].as_str().unwrap();
    {
        let db = rusqlite::Connection::open(data.join("coda.sqlite3")).unwrap();
        db.execute_batch("WITH RECURSIVE newer(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM newer WHERE n<101)
            INSERT INTO runs(id,title,kind,created_at) SELECT 'other-'||n,'other','chat',4102444800 FROM newer;").unwrap();
    }
    let status: Value =
        serde_json::from_str(&cli(&["--json", "-c", "-p", "what changed?"], b"")).unwrap();
    assert_eq!(status["session_id"], id);
    let transcript = cli(
        &["-c"],
        "/sessions\n/rename 新日志 Session\n/new\n/resume 新日志 session\n/new\n".as_bytes(),
    );
    assert!(transcript.contains("检查日志"));
    assert!(transcript.contains("已切换到会话"));
    let prefix = cli(
        &["chat"],
        format!("/resume {}\n/exit\n", &id[..2]).as_bytes(),
    );
    assert!(prefix.contains(id));
    let content = requests.lock().unwrap()[0].1["messages"].to_string();
    assert!(
        content.contains("<stdin>\\nline A\\nline B\\n</stdin>\\n\\n检查日志"),
        "{content}"
    );
    let result: Value = serde_json::from_str(&cli(
        &["--json", "ask", "-", "--resume", "session"],
        b"pipe only",
    ))
    .unwrap();
    assert_eq!(result["session_id"], id);
    let second: Value =
        serde_json::from_str(&cli(&["--json", "ask", "another session"], b"")).unwrap();
    let other_id = second["session_id"].as_str().unwrap();
    let ambiguous = cli(&["chat"], b"/resume session\n/exit\n");
    assert!(ambiguous.contains(&id[..8]));
    assert!(ambiguous.contains(&other_id[..8]));
    assert!(ambiguous.contains("another session"));
    assert!(!ambiguous.contains("已切换到会话"));
    assert_ne!(other_id, id);
    let piped = "长".repeat(60_000);
    let output: Value = serde_json::from_str(&cli(
        &["ask", "-", "--json", "--resume", id],
        piped.as_bytes(),
    ))
    .unwrap();
    assert_eq!(output["session_id"], id);
    let recorded = requests.lock().unwrap();
    assert!(
        recorded.last().unwrap().1["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["content"].as_str().is_some_and(|s| s.contains(&piped)))
    );
    drop(recorded);
    server.abort();
}
