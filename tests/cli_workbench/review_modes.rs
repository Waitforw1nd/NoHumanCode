use super::*;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn staged_worktree_base_and_untracked_diffs_are_distinct() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-q"]);
    let work = root.join("a file.txt");
    std::fs::write(&work, "initial\n").unwrap();
    git(root, &["add", "--", "a file.txt"]);
    assert!(
        coda::git_diff::workbench_patch(root, None, true, None)
            .await
            .unwrap()
            .unwrap()
            .contains("+initial")
    );
    git(
        root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "-qm",
            "initial",
        ],
    );
    git(root, &["branch", "review-base"]);
    std::fs::write(&work, "committed\n").unwrap();
    git(root, &["add", "--", "a file.txt"]);
    git(
        root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "-qm",
            "feature",
        ],
    );
    std::fs::write(&work, "staged\n").unwrap();
    git(root, &["add", "--", "a file.txt"]);
    std::fs::write(&work, "unstaged\n").unwrap();
    std::fs::write(root.join("other.txt"), "untracked\n").unwrap();
    let staged = coda::git_diff::workbench_patch(root, None, true, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        staged.contains("+staged")
            && !staged.contains("+unstaged")
            && !staged.contains("+untracked")
    );
    let selected = coda::git_diff::workbench_patch(root, None, false, Some("a file.txt"))
        .await
        .unwrap()
        .unwrap();
    assert!(selected.contains("+unstaged") && !selected.contains("other.txt"));
    let all = coda::git_diff::workbench_patch(root, None, false, None)
        .await
        .unwrap()
        .unwrap();
    assert!(all.contains("+unstaged") && all.contains("+untracked"));
    let base = coda::git_diff::workbench_patch(root, Some("review-base"), false, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        base.contains("-initial") && base.contains("+committed") && !base.contains("+unstaged")
    );
    assert!(
        coda::git_diff::workbench_patch(root, Some("--help"), false, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn review_respects_workspace_scope_and_keeps_large_patch_prefix() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let nested = root.join("sub");
    std::fs::create_dir(&nested).unwrap();
    git(root, &["init", "-q"]);
    std::fs::write(root.join("outside.txt"), "outside-workspace-content\n").unwrap();
    std::fs::write(nested.join(".env"), "protected-content\n").unwrap();
    std::fs::write(nested.join("large.txt"), "large-row\n".repeat(65_000)).unwrap();
    git(
        root,
        &["add", "--", "outside.txt", "sub/.env", "sub/large.txt"],
    );
    let diff = coda::git_diff::workbench_patch(&nested, None, true, None)
        .await
        .unwrap()
        .unwrap();
    assert!(!diff.contains("outside-workspace-content") && !diff.contains("protected-content"));
    assert!(diff.contains("+large-row") && diff.contains("patch truncated"));
}

#[test]
fn clean_review_does_not_open_data_directory_or_contact_provider() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("work");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    let data = temp.path().join("data");
    let output = Command::new(env!("CARGO_BIN_EXE_coda"))
        .args(["--json", "review", "--dir"])
        .arg(&root)
        .arg("--data-dir")
        .arg(&data)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["status"],
        "clean"
    );
    assert!(!data.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_review_and_act_preserve_session_and_expose_actual_context() {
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
    let root = temp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("notes.md"), "working content\n").unwrap();
    std::fs::write(root.join("AGENTS.md"), "Project convention\n").unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_coda"));
    c.env("OPENAI_API_KEY", "fake-review-test")
        .env("OPENAI_BASE_URL", format!("http://{addr}/v1"))
        .env("CODA_MODEL", "local-test")
        .arg("--workspace")
        .arg(&root)
        .arg("--data-dir")
        .arg(temp.path().join("data"))
        .args(["--json", "chat"]);
    let mut proc = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    proc.stdin.take().unwrap().write_all(b"/plan examine notes\n/permissions\n/context\n/review reliability\n/plan off\nimplement\n/diff notes.md\n/exit\n").unwrap();
    let result = proc.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stdout}\n{stderr}");
    let answers: Vec<Value> = stdout
        .lines()
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();
    assert!(
        answers.iter().any(|v| v["mode"] == "Plan"
            && v["allow_commands"] == false
            && v["write_scopes"] == json!([])),
        "{stdout} {stderr}"
    );
    let context = answers
        .iter()
        .find(|v| v["components_est"].is_object())
        .unwrap();
    assert_eq!(context["last_measured_prompt_tokens"], 20);
    assert!(
        context["components_est"]["project_instructions"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(answers.iter().any(|v| {
        v["patch"]
            .as_str()
            .is_some_and(|p| p.contains("+working content"))
    }));
    let guard = requests.lock().unwrap();
    assert_eq!(guard.len(), 3, "{stdout}\n{stderr}");
    for (_, r) in &guard[..2] {
        let tools = r["tools"].to_string();
        assert!(tools.contains("\"name\":\"read\"") && tools.contains("\"name\":\"todoPlan\""));
        for name in ["write", "edit", "bash", "mcp__"] {
            assert!(!tools.contains(&format!("\"name\":\"{name}")));
        }
    }
    let review_messages = guard[1].1["messages"].to_string();
    assert!(
        review_messages.contains("examine notes")
            && review_messages.contains("+working content")
            && review_messages.contains("reliability")
    );
    let normal = &guard[2].1;
    assert!(normal["messages"].to_string().contains("examine notes"));
    assert!(
        normal["tools"].to_string().contains("\"name\":\"write\"")
            && normal["tools"].to_string().contains("\"name\":\"bash\"")
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_review_never_expands_project_authority() {
    use coda::{project_config::ConfigureProject, store::Store};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/chat/completions", post(recording_completions))
        .with_state(RecordingMockLlm {
            requests: requests.clone(),
            replies: Arc::new(vec![]),
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    let data = temp.path().join("state");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("file.txt"), "new\n").unwrap();
    let review = |flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_coda"))
            .env("OPENAI_API_KEY", "fake-p1-review")
            .env("OPENAI_BASE_URL", format!("http://{addr}/v1"))
            .env("CODA_MODEL", "local-review")
            .arg("--workspace")
            .arg(&root)
            .arg("--data-dir")
            .arg(&data)
            .args(["--json", "review"])
            .args(flags)
            .output()
            .unwrap()
    };
    let first = review(&[]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_result: Value = serde_json::from_slice(&first.stdout).unwrap();
    let session_id = first_result["session_id"].as_str().unwrap();
    let reopened = |flags: &[&str], input: &str| {
        let mut process = Command::new(env!("CARGO_BIN_EXE_coda"))
            .env("OPENAI_API_KEY", "fake-p1-review")
            .env("OPENAI_BASE_URL", format!("http://{addr}/v1"))
            .env("CODA_MODEL", "local-review")
            .arg("--workspace")
            .arg(&root)
            .arg("--data-dir")
            .arg(&data)
            .arg("--json")
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        process
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        process.wait_with_output().unwrap()
    };
    let reject_reopened_reviews = |route_id: &str| {
        for flags in [vec!["chat", "--resume", session_id], vec!["-c"]] {
            let result = reopened(
                &flags,
                &format!("/route {route_id}\n/model after-blocked-model\n/review\n/exit\n"),
            );
            let output = String::from_utf8_lossy(&result.stderr);
            assert!(
                result.status.success() && output.contains("network_authorization_required"),
                "{output}"
            );
        }
        assert!(
            !reopened(&["-c", "-p", "continue once"], "")
                .status
                .success()
        );
    };
    let db = data.join("coda.sqlite3");
    let (id, ceiling) = {
        let store = Store::open(&db).unwrap();
        let id = store
            .projects()
            .unwrap()
            .into_iter()
            .find(|p| {
                Path::new(&p.root_path).canonicalize().unwrap() == root.canonicalize().unwrap()
            })
            .unwrap()
            .id;
        let mut existing = store.project_config(&id).unwrap();
        assert!(
            existing.config.tools
                && !existing.config.allow_commands
                && existing.config.write_scopes.is_empty()
        );
        // Use the same persisted fixture credentials in the CLI child and test process.
        let mut settings = store.settings().unwrap().unwrap();
        settings.routes[0].key_env = None;
        let mut other = settings.routes[0].clone();
        other.id = "review-alt".into();
        other.model = "alternate-model".into();
        store
            .put_secret("route::review-alt", "fake-alt-route-key")
            .unwrap();
        settings.routes.push(other);
        store.save_settings(&settings).unwrap();
        existing.config.allowed_route_ids.push("review-alt".into());
        existing.config.write_scopes = vec!["src".into()];
        let updated = store
            .configure_project(ConfigureProject {
                project_id: id.clone(),
                expected_revision: existing.revision,
                config: existing.config,
            })
            .unwrap();
        for route in &updated.config.allowed_route_ids {
            let subject = NetworkSubject {
                kind: NetworkSubjectKind::Route,
                id: route.clone(),
                project_id: Some(id.clone()),
            };
            let preview = store.network_preview(subject.clone()).unwrap();
            store
                .network_confirm(
                    subject,
                    ConfirmRequest {
                        config_revision: preview.config_revision,
                        credential_revision: preview.credential_revision,
                        binding_digest: preview.binding_digest,
                        purposes: preview.purposes,
                    },
                    &format!("explicit-test-confirm-{route}"),
                )
                .unwrap();
        }
        (id, updated)
    };
    use coda::network_authorization::{
        AuthorizationState, ConfirmRequest, NetworkSubject, NetworkSubjectKind,
    };
    let subject = NetworkSubject {
        kind: NetworkSubjectKind::Route,
        id: ceiling.config.default_route_id.clone().unwrap(),
        project_id: Some(id.clone()),
    };
    let selected = review(&["--model", "alternate-model"]);
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    assert_eq!(
        requests.lock().unwrap().last().unwrap().1["model"],
        "alternate-model"
    );
    assert!(
        !review(&["--model", "alternate-model", "--route", &subject.id])
            .status
            .success()
    );
    let second = review(&[]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    {
        let store = Store::open(&db).unwrap();
        let old = store.review_network_grant(&subject).unwrap();
        // Simulate a provider change and explicitly observe its invalidated grant.
        let mut settings = store.settings().unwrap().unwrap();
        settings
            .routes
            .iter_mut()
            .find(|r| r.id == subject.id)
            .unwrap()
            .model = "updated-review-model".into();
        store.save_settings(&settings).unwrap();
        let preview = store.network_preview(subject.clone()).unwrap();
        assert!(preview.authorization.is_none());
        assert_eq!(
            store
                .network_authorization(&old.authorization_id)
                .unwrap()
                .state,
            AuthorizationState::Stale
        );
        drop(store);
        let before = requests.lock().unwrap().len();
        assert!(!review(&[]).status.success());
        reject_reopened_reviews(&subject.id);
        assert_eq!(requests.lock().unwrap().len(), before);
        let store = Store::open(&db).unwrap();
        assert!(
            store
                .network_preview(subject.clone())
                .unwrap()
                .authorization
                .is_none()
        );
        assert_eq!(
            store
                .network_authorization(&old.authorization_id)
                .unwrap()
                .state,
            AuthorizationState::Stale
        );
        let confirmed = store
            .network_confirm(
                subject.clone(),
                ConfirmRequest {
                    config_revision: preview.config_revision,
                    credential_revision: preview.credential_revision,
                    binding_digest: preview.binding_digest,
                    purposes: preview.purposes,
                },
                "user-confirmed-review-model",
            )
            .unwrap()
            .authorization;
        let revoked = store.network_revoke(&confirmed.authorization_id).unwrap();
        assert_eq!(revoked.state, AuthorizationState::Revoked);
        drop(store);
        reject_reopened_reviews(&subject.id);
        let denied = review(&[]);
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("network_authorization_required"));
        assert_eq!(
            requests.lock().unwrap().len(),
            before,
            "revoked review sent data to the provider"
        );
        let store = Store::open(&db).unwrap();
        assert_eq!(
            store
                .network_authorization(&revoked.authorization_id)
                .unwrap(),
            revoked
        );
        assert!(
            store
                .network_preview(subject.clone())
                .unwrap()
                .authorization
                .is_none()
        );
        let mut after = store.project_config(&id).unwrap();
        assert_eq!(after.revision, ceiling.revision);
        assert_eq!(after.config, ceiling.config);
        after.config.tools = false;
        after.config.write_scopes.clear();
        store
            .configure_project(ConfigureProject {
                project_id: id.clone(),
                expected_revision: after.revision,
                config: after.config,
            })
            .unwrap();
    }
    assert!(!review(&[]).status.success());
    assert_eq!(requests.lock().unwrap().len(), 3);
    server.abort();
}

#[tokio::test]
async fn system_prompt_git_snapshot_skips_project_fsmonitor() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let hook = root.join(".git/hooks/probe-fsmonitor");
    std::fs::write(&hook, "#!/bin/sh\nprintf 'executed' > fsmonitor-observed\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(root, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    std::fs::write(root.join("notes.txt"), "test").unwrap();
    let task = coda::domain::TaskSpec {
        name: "coder".into(),
        role: "planner".into(),
        route_id: "default".into(),
        prompt: String::new(),
        depends_on: vec![],
        write_scopes: vec![],
        tools: true,
        allow_commands: false,
        max_rounds: 2,
    };
    let prompt = coda::engine::build_system_prompt_async(&task, root.to_str().unwrap())
        .await
        .unwrap();
    assert!(
        prompt.contains("Git Status Snapshot") && prompt.contains("notes.txt"),
        "{prompt}"
    );
    assert!(!root.join("fsmonitor-observed").exists());
}
