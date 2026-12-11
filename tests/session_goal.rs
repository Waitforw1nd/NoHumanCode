//! Session goals end to end through the `coda chat` REPL (Sprint 07 S7-T2): completion,
//! blocking, the round, request and no-progress limits, Ctrl+C, restart and fork.
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use coda::domain::{Route, Settings};
use coda::store::Store;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[path = "support/network_fixture.rs"]
mod network_fixture;

/// Set by cargo for the test and inherited by the `coda` child, so both see the same key
/// without touching the system keyring.
const KEY_ENV: &str = "CARGO_PKG_NAME";

#[derive(Clone)]
struct Model {
    /// What the fake model found wrong in the requests it received.
    problems: Arc<Mutex<Vec<String>>>,
    /// Continuation rounds of the `hold` scenario seen so far.
    held: Arc<Mutex<usize>>,
    /// Told when a held round is waiting, so the test can interrupt it.
    waiting: Arc<Mutex<mpsc::Sender<()>>>,
}

fn text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

fn call(name: &str, args: Value) -> (Value, &'static str) {
    let id = uuid::Uuid::new_v4().to_string();
    (
        json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}),
        "tool_calls",
    )
}

async fn reply(State(state): State<Model>, Json(body): Json<Value>) -> impl IntoResponse {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let at = messages.iter().rposition(|m| m["role"] == "user").unwrap();
    let user = text(&messages[at]);
    let steps = messages.len() - at - 1;
    let offered = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|tool| tool["function"]["name"] == "updateGoal");
    let goal_round = user.contains("[Session goal ");
    // Once the goal has ended in this round the tool is no longer declared.
    let ended = messages[at..].iter().any(|m| {
        m["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|call| call["function"]["name"] == "updateGoal")
    });
    if offered != (goal_round && !ended) {
        state.problems.lock().unwrap().push(format!(
            "updateGoal offered={offered} in goal round={goal_round}: {user}"
        ));
    }
    if user.contains("<system-reminder>") && !goal_round {
        state
            .problems
            .lock()
            .unwrap()
            .push(format!("stray reminder: {user}"));
    }
    let goal_id = user
        .lines()
        .find_map(|line| line.strip_prefix("goalId: "))
        .unwrap_or_default();
    let continuation = user.contains(" · automatic continuation · round ");
    let scenario = ["finish", "blocked", "idle", "busy", "budget", "hold"]
        .into_iter()
        .find(|name| user.contains(&format!("{name}-scenario")));
    let finish = |summary: &str| {
        call(
            "updateGoal",
            json!({"goalId": goal_id, "action": "complete", "summary": summary}),
        )
    };
    let (delta, reason) = match (scenario, continuation, steps) {
        (Some("finish"), false, 0) => call("write", json!({"path":"zero.txt","content":"zero"})),
        (Some("finish"), true, 0) => finish("zero.txt written and read back"),
        (Some("blocked"), true, 0) => call(
            "updateGoal",
            json!({"goalId": goal_id, "action": "blocked", "summary": "needs a production credential"}),
        ),
        (Some("busy"), true, 0) => call(
            "write",
            json!({"path":"busy.txt","content":user.len().to_string()}),
        ),
        (Some("budget"), true, _) => call("read", json!({"path":"seed.txt"})),
        (Some("hold"), true, 0) => {
            let seen = {
                let mut held = state.held.lock().unwrap();
                *held += 1;
                *held
            };
            if seen == 1 {
                let _ = state.waiting.lock().unwrap().send(());
                tokio::time::sleep(Duration::from_secs(300)).await;
            }
            finish("finished after the interruption")
        }
        _ => (json!({"content":"ok"}), "stop"),
    };
    let chunk = json!({"choices":[{"delta":delta,"finish_reason":reason}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}});
    (
        [("content-type", "text/event-stream")],
        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
    )
}

struct Fixture {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    workspace: PathBuf,
    model: Model,
    waiting: mpsc::Receiver<()>,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Self {
        let (sender, waiting) = mpsc::channel();
        let model = Model {
            problems: Arc::default(),
            held: Arc::default(),
            waiting: Arc::new(Mutex::new(sender)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/v1/chat/completions", post(reply))
            .with_state(model.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        std::fs::write(workspace.join("seed.txt"), "seed").unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let store = Store::open(&data.join("coda.sqlite3")).unwrap();
        store
            .save_settings(&Settings {
                workspace: workspace.to_string_lossy().into_owned(),
                max_concurrency: 1,
                routes: vec![Route {
                    id: "local".into(),
                    name: "local".into(),
                    base_url,
                    model: "goal-model".into(),
                    protocol: None,
                    key_env: Some(KEY_ENV.into()),
                    max_tokens: 256,
                    parallel_limit: 1,
                }],
                newapi: None,
            })
            .unwrap();
        network_fixture::authorize_routes(&store);
        drop(store);
        Self {
            _tmp: tmp,
            data,
            workspace,
            model,
            waiting,
            server,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coda"));
        command
            .arg("--data-dir")
            .arg(&self.data)
            .arg("--workspace")
            .arg(&self.workspace)
            .args(["chat", "--route", "local", "-y"])
            .args(args)
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENAI_BASE_URL")
            .env_remove("CODA_MODEL")
            .env_remove("CODA_MCP_HTTP_SERVERS")
            .env_remove("CODA_KEY_POOLS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Runs the REPL on `input`; `during` gets the child's pid while it runs.
    fn chat(&self, args: &[&str], input: &str, during: impl FnOnce(u32)) -> (bool, String) {
        let mut child = self.command(args).spawn().unwrap();
        let drain = |mut pipe: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut out = String::new();
                let _ = pipe.read_to_string(&mut out);
                out
            })
        };
        let stdout = drain(Box::new(child.stdout.take().unwrap()));
        let stderr = drain(Box::new(child.stderr.take().unwrap()));
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        during(child.id());
        let deadline = Instant::now() + Duration::from_secs(180);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("coda chat did not finish");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let output = format!("{}\n{}", stdout.join().unwrap(), stderr.join().unwrap());
        (status.success(), output)
    }

    fn goals(&self) -> Vec<Value> {
        let db = rusqlite::Connection::open(self.data.join("coda.sqlite3")).unwrap();
        let mut stmt = db
            .prepare("SELECT session_id,status,pause_reason,summary,max_rounds,segment_rounds,segment_requests,total_rounds FROM session_goals ORDER BY created_at, rowid")
            .unwrap();
        stmt.query_map([], |row| {
            Ok(json!({
                "session": row.get::<_, String>(0)?,
                "status": row.get::<_, String>(1)?,
                "reason": row.get::<_, Option<String>>(2)?,
                "summary": row.get::<_, Option<String>>(3)?,
                "maxRounds": row.get::<_, i64>(4)?,
                "rounds": row.get::<_, i64>(5)?,
                "requests": row.get::<_, i64>(6)?,
                "totalRounds": row.get::<_, i64>(7)?,
            }))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn goal_events(&self) -> Vec<String> {
        let db = rusqlite::Connection::open(self.data.join("coda.sqlite3")).unwrap();
        let mut stmt = db
            .prepare("SELECT data FROM events WHERE kind='unknown:goal' ORDER BY seq")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|data| {
                serde_json::from_str::<Value>(&data.unwrap()).unwrap()["event"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    fn finish(self) {
        assert_eq!(*self.model.problems.lock().unwrap(), Vec::<String>::new());
        self.server.abort();
    }
}

fn signal(pid: u32, name: &str) {
    let status = Command::new("kill")
        .args([name, &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goals_complete_block_and_stay_out_of_forks() {
    let fixture = Fixture::new().await;
    let (ok, out) = fixture.chat(
        &[],
        "/goal finish-scenario --rounds 3\n/goal\nplain follow up\n/goal blocked-scenario\n/goal continue\n/goal idle-scenario --rounds 3\n/goal idle-scenario again\n/export goal.md\n/fork branch\n/goal\n/exit\n",
        |_| {},
    );
    assert!(ok, "{out}");
    assert!(fixture.workspace.join("zero.txt").is_file(), "{out}");
    let goals = fixture.goals();
    assert_eq!(goals.len(), 3, "{goals:?}\n{out}");
    assert_eq!(goals[0]["status"], "completed", "{out}");
    assert_eq!(goals[0]["summary"], "zero.txt written and read back");
    assert_eq!(goals[0]["rounds"], 1);
    // Round 1 made two requests: the `updateGoal` call and the closing reply.
    assert_eq!(goals[0]["requests"], 2);
    assert_eq!(goals[1]["status"], "blocked");
    assert_eq!(goals[1]["summary"], "needs a production credential");
    assert_eq!(goals[2]["status"], "paused");
    assert_eq!(goals[2]["reason"], "noProgress");
    assert_eq!(goals[2]["rounds"], 3);
    assert!(
        goals
            .iter()
            .all(|goal| goal["session"] == goals[0]["session"])
    );
    assert!(out.contains("✓ 目标已完成"), "{out}");
    assert!(out.contains("✗ 目标受阻"), "{out}");
    assert!(out.contains("连续 3 轮没有实际进展"), "{out}");
    assert!(out.contains("目标推进中 · 第 3/3 轮"), "{out}");
    assert!(out.contains("目标已结束，不能继续"), "{out}");
    assert!(out.contains("当前会话已有未结束的目标"), "{out}");
    assert!(
        out.contains("当前会话没有目标"),
        "the fork must not inherit: {out}"
    );
    let transcript = std::fs::read_to_string(fixture.workspace.join("goal.md")).unwrap();
    assert!(
        transcript.contains("### 自动续跑 · 第 1/3 轮"),
        "{transcript}"
    );
    assert!(
        transcript.contains("### 用户\n\nfinish-scenario\n"),
        "{transcript}"
    );
    assert!(!transcript.contains("system-reminder"), "{transcript}");
    assert_eq!(
        fixture.goal_events(),
        [
            "created",
            "completed",
            "created",
            "blocked",
            "created",
            "paused"
        ]
    );
    fixture.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goals_pause_on_round_and_request_budgets() {
    let fixture = Fixture::new().await;
    let (ok, out) = fixture.chat(
        &[],
        "/goal busy-scenario --rounds 2\n/goal cancel\n/goal budget-scenario --rounds 30\n/exit\n",
        |_| {},
    );
    assert!(ok, "{out}");
    let goals = fixture.goals();
    assert_eq!(goals.len(), 2, "{goals:?}\n{out}");
    assert_eq!(goals[0]["status"], "cancelled");
    assert_eq!(goals[0]["rounds"], 2);
    assert_eq!(goals[1]["status"], "paused", "{out}");
    assert_eq!(goals[1]["reason"], "requestBudgetReached");
    assert_eq!(goals[1]["rounds"], 2);
    assert_eq!(goals[1]["requests"], 128);
    assert!(out.contains("已达本段轮数上限"), "{out}");
    assert!(out.contains("本段模型请求预算已用完"), "{out}");
    fixture.finish();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_pauses_and_restart_shows_interrupted() {
    let fixture = Fixture::new().await;
    let (ok, out) = fixture.chat(
        &[],
        "/goal hold-scenario --rounds 3\n/goal\n/goal continue\n/exit\n",
        |pid| {
            fixture
                .waiting
                .recv_timeout(Duration::from_secs(120))
                .unwrap();
            signal(pid, "-INT");
        },
    );
    assert!(ok, "{out}");
    assert!(out.contains("已暂停 · 已手动停止"), "{out}");
    let goals = fixture.goals();
    assert_eq!(goals[0]["status"], "completed", "{out}");
    assert_eq!(goals[0]["totalRounds"], 2, "{goals:?}\n{out}");
    assert_eq!(
        fixture.goal_events(),
        ["created", "paused", "resumed", "completed"]
    );

    // A process that dies mid-segment leaves the goal active; the next one shows it as
    // interrupted and never continues it by itself.
    *fixture.model.held.lock().unwrap() = 0;
    let (_, out) = fixture.chat(&[], "/goal hold-scenario two\n", |pid| {
        fixture
            .waiting
            .recv_timeout(Duration::from_secs(120))
            .unwrap();
        signal(pid, "-KILL");
    });
    assert_eq!(fixture.goals()[1]["status"], "active", "{out}");
    let (ok, out) = fixture.chat(
        &["--resume", "hold-scenario two"],
        "/goal\n/goal continue\n/exit\n",
        |_| {},
    );
    assert!(ok, "{out}");
    assert!(out.contains("已暂停 · 上次运行已中断"), "{out}");
    assert_eq!(fixture.goals()[1]["status"], "completed", "{out}");
    fixture.finish();
}
