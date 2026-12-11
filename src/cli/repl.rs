//! In-process chat and ask sessions, streaming output, and interactive approvals.

use super::init_route::ensure_route_ready;
use super::mentions::expand_context_mentions;
use super::{
    AskArgs, ChatArgs, Failure, host_route_id_valid, open_local_engine, resolve_user_data_dir,
};
use coda::approval::ApprovalStatus;
use coda::domain::{
    AgentId, Project, Route, RunRequest, SendChatTurn, SessionId, SessionKind, Task, TaskSpec,
    TurnId,
};
use coda::engine::Engine;
use coda::network_authorization::{NetworkSubject, NetworkSubjectKind};
use coda::project_config::{
    ConfigureProject, ProjectConfig, RegisterProject, SelectProject, StartInProject,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

mod goal;

const WORKBENCH_MAX_ROUNDS: usize = 48;

async fn resolve_workbench_project(
    engine: &Arc<Engine>,
    target_dir: PathBuf,
) -> Result<Project, Failure> {
    if !target_dir.is_dir() {
        return Err(Failure::custom(
            "invalid_workspace",
            format!("工作目录不存在或不是文件夹: {}", target_dir.display()),
        ));
    }
    let canonical = std::fs::canonicalize(&target_dir).map_err(|e| {
        Failure::custom(
            "invalid_workspace",
            format!("无法解析目录 {}: {e}", target_dir.display()),
        )
    })?;

    let existing_projects = engine
        .store
        .projects()
        .map_err(|e| Failure::custom("project_error", e.to_string()))?;

    let project = if let Some(found) = existing_projects.iter().find(|p| {
        std::fs::canonicalize(&p.root_path)
            .map(|cp| cp == canonical)
            .unwrap_or(false)
    }) {
        return Ok(found.clone());
    } else if let Some(containing) = existing_projects.iter().find(|p| {
        std::fs::canonicalize(&p.root_path)
            .map(|cp| canonical.starts_with(&cp))
            .unwrap_or(false)
    }) {
        return Ok(containing.clone());
    } else {
        let folder_name = target_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "workspace".to_owned());
        engine
            .register_project(RegisterProject {
                name: folder_name,
                root_path: canonical.to_string_lossy().into_owned(),
                idempotency_key: uuid::Uuid::new_v4().to_string(),
            })
            .await
            .map_err(|e| Failure::custom("project_error", format!("注册工作目录失败: {e}")))?
    };

    Ok(project)
}

async fn ensure_project_route_ready(
    engine: &Arc<Engine>,
    project: &Project,
    route_id: &str,
) -> Result<(), Failure> {
    let snap = engine
        .project_config(&project.id)
        .map_err(|e| Failure::custom("project_error", format!("读取项目配置失败: {e}")))?;

    let initialize = snap.has_initial_defaults();
    let needs_update = initialize
        || !snap.config.allowed_route_ids.iter().any(|r| r == route_id)
        || snap.config.default_route_id.as_deref() != Some(route_id);

    if needs_update {
        let mut allowed = snap.config.allowed_route_ids.clone();
        if !allowed.iter().any(|r| r == route_id) {
            allowed.push(route_id.to_owned());
        }
        let mut scopes = snap.config.write_scopes.clone();
        if initialize {
            scopes = vec!["*".to_owned()];
        }
        engine
            .configure_project(ConfigureProject {
                project_id: project.id.clone(),
                expected_revision: snap.revision,
                config: ProjectConfig {
                    allowed_route_ids: allowed,
                    default_route_id: Some(route_id.to_owned()),
                    tools: initialize || snap.config.tools,
                    write_scopes: scopes,
                    allow_commands: initialize || snap.config.allow_commands,
                },
            })
            .await
            .map_err(|e| Failure::custom("project_error", format!("更新项目权限失败: {e}")))?;
    }

    let current = engine
        .current_project()
        .map_err(|e| Failure::custom("project_error", e.to_string()))?;
    if current.project_id.as_ref() != Some(&project.id) {
        engine
            .select_project(SelectProject {
                project_id: project.id.clone(),
                expected_revision: current.revision,
            })
            .await
            .map_err(|e| Failure::custom("project_error", format!("选中当前项目失败: {e}")))?;
    }

    prepare_workbench_route(engine, project, route_id)?;
    Ok(())
}

fn prepare_workbench_route(
    engine: &Arc<Engine>,
    project: &Project,
    route_id: &str,
) -> Result<(), Failure> {
    let subject = NetworkSubject {
        kind: NetworkSubjectKind::Route,
        id: route_id.to_owned(),
        project_id: Some(project.id.clone()),
    };
    engine
        .store
        .prepare_workbench_route(&subject)
        .map_err(|e| Failure::custom("network_authorization", e.to_string()))
}

struct ActiveChatSession {
    session_id: SessionId,
    agent_id: AgentId,
    last_turn_id: TurnId,
    run_id: String,
    event_cursor: i64,
    turn_count: usize,
    task_history: Vec<String>,
}

struct ProjectSessionSummary {
    latest_task_id: String,
    session_id: SessionId,
    run_id: String,
    title: String,
    agent_id: AgentId,
    last_turn_id: TurnId,
    latest_status: String,
    turn_count: usize,
    task_history: Vec<String>,
    last_event_seq: i64,
    updated_at: u64,
}

impl ProjectSessionSummary {
    fn effective_route(&self, engine: &Engine) -> Result<Route, Failure> {
        // Match Engine::send_chat_turn: the configured route supersedes the task snapshot.
        let task = engine
            .store
            .task(&self.latest_task_id)
            .map_err(|e| Failure::custom("task_error", e.to_string()))?;
        let settings = engine
            .store
            .settings()
            .map_err(|e| Failure::custom("storage_error", e.to_string()))?;
        engine
            .store
            .restore_session_todos(&task)
            .map_err(|e| Failure::custom("storage_error", e.to_string()))?;
        Ok(settings
            .and_then(|s| s.routes.into_iter().find(|r| r.id == task.spec.route_id))
            .unwrap_or(task.route))
    }

    fn into_active(self) -> ActiveChatSession {
        ActiveChatSession {
            session_id: self.session_id,
            agent_id: self.agent_id,
            last_turn_id: self.last_turn_id,
            run_id: self.run_id,
            event_cursor: self.last_event_seq,
            turn_count: self.turn_count,
            task_history: self.task_history,
        }
    }
}

fn same_workspace_path(left: &str, right: &str) -> bool {
    if left == right || (cfg!(windows) && left.eq_ignore_ascii_case(right)) {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn list_project_chat_sessions(engine: &Engine, project: &Project) -> Vec<ProjectSessionSummary> {
    let projects = engine
        .store
        .projects()
        .unwrap_or_else(|_| vec![project.clone()]);
    let runs = projects
        .into_iter()
        .filter(|p| p.id == project.id || same_workspace_path(&p.root_path, &project.root_path))
        .flat_map(|p| engine.store.project_chat_cursors(&p.id).unwrap_or_default());
    let mut summaries = Vec::new();
    for (run_id, last_event_seq) in runs {
        let Ok(ctx) = engine.store.run_context(&run_id) else {
            continue;
        };
        let [latest_task] = ctx.tasks.as_slice() else {
            continue;
        };
        if !latest_task.depends_on.is_empty() {
            continue;
        }
        let turns = engine
            .store
            .turns_for_session(&ctx.session.id)
            .unwrap_or_else(|_| vec![ctx.latest_turn.clone()]);
        let mut task_history = Vec::with_capacity(turns.len().max(1));
        for turn in &turns {
            if let Ok(tt) = engine.store.turn_tasks(&turn.id) {
                for entry in tt {
                    task_history.push(entry.legacy_task_id);
                }
            }
        }
        if task_history.is_empty() {
            task_history.push(latest_task.legacy_task_id.clone());
        }
        let updated_at = ctx.latest_turn.updated_at.max(ctx.session.updated_at);
        let turn_count = turns.len().max(1);
        summaries.push(ProjectSessionSummary {
            latest_task_id: latest_task.legacy_task_id.clone(),
            session_id: ctx.session.id,
            run_id: ctx.run_id,
            title: ctx.session.title,
            agent_id: latest_task.agent_id.clone(),
            last_turn_id: ctx.latest_turn.id,
            latest_status: ctx.latest_turn.status.as_str().to_owned(),
            turn_count,
            task_history,
            last_event_seq,
            updated_at,
        });
    }
    summaries.sort_by_key(|a| std::cmp::Reverse((a.updated_at, a.last_event_seq)));
    summaries
}

fn session_match_rank(session: &ProjectSessionSummary, query: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    if session.session_id.0 == query || session.run_id == query {
        return Some(0);
    }
    if query.chars().nth(1).is_some()
        && (session.session_id.0.starts_with(query) || session.run_id.starts_with(query))
    {
        return Some(1);
    }
    let folded = query.to_lowercase();
    let title = session.title.to_lowercase();
    if folded == title {
        return Some(2);
    }
    folded
        .split_whitespace()
        .all(|word| title.contains(word))
        .then_some(3)
}

async fn select_session(
    engine: &Engine,
    project: &Project,
    query: &str,
    interactive: bool,
) -> Result<Option<ProjectSessionSummary>, Failure> {
    let query = query.trim();
    let mut candidates = list_project_chat_sessions(engine, project)
        .into_iter()
        .filter_map(|s| session_match_rank(&s, query).map(|rank| (rank, s)))
        .collect::<Vec<_>>();
    let Some(best) = candidates.iter().map(|(rank, _)| *rank).min() else {
        return Err(Failure::custom(
            "session_not_found",
            format!("当前项目中未找到会话或运行 '{query}'"),
        ));
    };
    candidates.retain(|(rank, _)| *rank == best);
    if candidates.len() == 1 && !query.is_empty() {
        return Ok(candidates.pop().map(|(_, session)| session));
    }
    let labels = candidates
        .iter()
        .map(|(_, s)| {
            let short_id = s.session_id.0.chars().take(8).collect::<String>();
            format!(
                "{}  {}  ({} turns, {}, updated {})",
                short_id, s.title, s.turn_count, s.latest_status, s.updated_at
            )
        })
        .collect::<Vec<_>>();
    if interactive && io::stdin().is_terminal() && io::stdout().is_terminal() {
        let index = super::line_editor::select(labels)
            .await
            .map_err(|e| Failure::custom("session_picker_error", e.to_string()))?;
        return Ok(index.map(|i| candidates.swap_remove(i).1));
    }
    Err(Failure::custom(
        "ambiguous_session",
        format!("请使用标题或 ID 选择会话：\n{}", labels.join("\n")),
    ))
}

async fn resolve_initial_session(
    engine: &Engine,
    project: &Project,
    continue_session: bool,
    resume_id: Option<&str>,
    json_output: bool,
) -> Result<Option<ProjectSessionSummary>, Failure> {
    if let Some(target) = resume_id {
        let summary = select_session(engine, project, target, !json_output)
            .await?
            .ok_or_else(|| Failure::fixed("selection_cancelled", "已取消选择会话", false))?;
        if !json_output {
            eprintln!(
                "\x1b[90m  ↻ Resuming session {} ({} turns): {}\x1b[0m",
                summary.session_id.0, summary.turn_count, summary.title
            );
        }
        return Ok(Some(summary));
    }
    if continue_session {
        let Some(summary) = list_project_chat_sessions(engine, project)
            .into_iter()
            .next()
        else {
            return Err(Failure::fixed(
                "session_not_found",
                "当前工作目录尚无历史对话可继续；请去掉 --continue (-c) 开启新会话",
                false,
            ));
        };
        if !json_output {
            eprintln!(
                "\x1b[90m  ↻ Continuing session {} ({} turns): {}\x1b[0m",
                summary.session_id.0, summary.turn_count, summary.title
            );
        }
        return Ok(Some(summary));
    }
    Ok(None)
}

async fn open_workbench_context(
    engine: &Arc<Engine>,
    target_dir: PathBuf,
    requested_route: Option<&str>,
    model: Option<&str>,
    continue_session: bool,
    resume_id: Option<&str>,
    json_output: bool,
) -> Result<(Project, Route, Option<ActiveChatSession>), Failure> {
    let resuming = continue_session || resume_id.is_some();
    let startup_model = if resuming { None } else { model };
    let project = resolve_workbench_project(engine, target_dir).await?;
    let startup_route =
        ensure_route_ready(engine, &project.id, requested_route, startup_model).await?;
    // As on a fresh launch, project/network grants follow the selected startup route.
    // Restoring history may change the effective conversation route but cannot grant it.
    ensure_project_route_ready(engine, &project, &startup_route.id).await?;
    let session =
        resolve_initial_session(engine, &project, continue_session, resume_id, json_output).await?;
    let route = if let Some(summary) = &session {
        let effective = summary.effective_route(engine)?;
        if model.is_some() {
            ensure_route_ready(engine, &project.id, Some(&effective.id), model).await?
        } else {
            effective
        }
    } else {
        startup_route
    };
    Ok((
        project,
        route,
        session.map(ProjectSessionSummary::into_active),
    ))
}

fn exploration_scope(arguments: &Value) -> String {
    let paths = arguments["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(4)
        .map(|path| {
            let mut chars = path.chars();
            let mut label: String = chars.by_ref().take(60).collect();
            if chars.next().is_some() {
                label.push('…');
            }
            format!("{label:?}")
        })
        .collect::<Vec<_>>();
    if paths.is_empty() {
        "Exploring files".to_owned()
    } else {
        format!("Exploring {}", paths.join(", "))
    }
}

fn summarize_tool_start(engine: &Engine, task_id: &str, name: &str, data: &Value) -> String {
    if name == "explore_parallel" {
        return match (data["tool_call_id"].as_str(), data["total"].as_u64()) {
            (Some(id), Some(total)) => format!("[{id:?}] Exploring {total} branches"),
            _ => "Exploring branches".into(),
        };
    }
    if name == "explore_files" {
        return exploration_scope(&data["arguments"]);
    }
    let args_val = if data["arguments"].is_object() {
        Some(data["arguments"].clone())
    } else if let Some(call_id) = data["tool_call_id"].as_str()
        && let Ok(task) = engine.store.task(task_id)
    {
        task.messages
            .iter()
            .flat_map(|m| m.tool_calls())
            .find(|c| c.id == call_id)
            .and_then(|c| serde_json::from_str::<Value>(&c.arguments).ok())
    } else {
        data["preview"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
    };
    if let Some(parsed) = args_val {
        let (name, parsed) = coda::workspace::canonical_call(name, &parsed);
        match name {
            "read" => {
                if let Some(p) = parsed["path"].as_str() {
                    let offset = parsed.get("offset").and_then(Value::as_u64);
                    let limit = parsed.get("limit").and_then(Value::as_u64);
                    return match (offset, limit) {
                        (Some(s), Some(n)) => format!("{p}:{s}-{}", s + n.saturating_sub(1)),
                        (Some(s), None) => format!("{p}:{s}-"),
                        (None, Some(n)) => format!("{p}:1-{n}"),
                        (None, None) => p.to_owned(),
                    };
                }
            }
            "write" | "edit" | "ls" => {
                if let Some(p) = parsed["path"].as_str() {
                    return p.to_owned();
                }
            }
            "glob" => {
                if let Some(pat) = parsed["pattern"].as_str() {
                    if let Some(sub) = parsed["path"]
                        .as_str()
                        .filter(|p| !p.is_empty() && *p != ".")
                    {
                        return format!("{pat} (in {sub})");
                    }
                    return pat.to_owned();
                }
            }
            "grep" => {
                if let Some(q) = parsed["pattern"].as_str() {
                    if let Some(glob) = parsed["include"].as_str().filter(|g| !g.is_empty()) {
                        return format!("{q:?} ({glob})");
                    }
                    return format!("{q:?}");
                }
            }
            "bash" => {
                if let Some(cmd) = parsed["command"].as_str() {
                    let one_line = cmd.trim().replace('\n', "; ");
                    return one_line.chars().take(90).collect();
                }
            }
            "gitStatus" => {
                if let Some(p) = parsed["path"]
                    .as_str()
                    .filter(|p| !p.is_empty() && *p != ".")
                {
                    return p.to_owned();
                }
                return String::new();
            }
            "todoPlan" => {
                if let Some(items) = parsed["items"].as_array() {
                    let total = items.len();
                    let status = |want: &str| {
                        items
                            .iter()
                            .filter(|i| i["status"].as_str() == Some(want))
                            .count()
                    };
                    let (completed, in_progress) = (status("completed"), status("inProgress"));
                    if let Some(active_item) = items
                        .iter()
                        .find(|i| i["status"].as_str() == Some("inProgress"))
                        .and_then(|i| i["content"].as_str())
                    {
                        let short: String = active_item.trim().chars().take(48).collect();
                        return format!("{completed}/{total} done · active: {short}");
                    }
                    return format!(
                        "{total} items ({completed} completed, {in_progress} in progress)"
                    );
                }
            }
            other if other.starts_with("mcp__") => {
                if let Some(obj) = parsed.as_object() {
                    if obj.is_empty() {
                        return String::new();
                    }
                    let compact = Value::Object(obj.clone()).to_string();
                    return compact.chars().take(80).collect();
                }
            }
            _ => {}
        }
    }
    data["preview"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(80)
        .collect()
}

fn render_ansi_unified_diff(diff_text: &str) {
    let mut stderr = io::stderr().lock();
    let max_lines = 120usize;
    let lines: Vec<&str> = diff_text.lines().collect();
    for line in lines.iter().take(max_lines) {
        if line.starts_with("+++") || line.starts_with("---") {
            let _ = writeln!(stderr, "  \x1b[1m{line}\x1b[0m");
        } else if line.starts_with("@@") {
            let _ = writeln!(stderr, "  \x1b[36m{line}\x1b[0m");
        } else if line.starts_with('+') {
            let _ = writeln!(stderr, "  \x1b[32m{line}\x1b[0m");
        } else if line.starts_with('-') {
            let _ = writeln!(stderr, "  \x1b[31m{line}\x1b[0m");
        } else {
            let _ = writeln!(stderr, "  \x1b[90m{line}\x1b[0m");
        }
    }
    if lines.len() > max_lines {
        let _ = writeln!(
            stderr,
            "  \x1b[90m... ({} more diff lines)\x1b[0m",
            lines.len() - max_lines
        );
    }
    let _ = stderr.flush();
}

fn display_approval_preview(engine: &Engine, record: &coda::approval::ApprovalRecord) {
    if record.tool_name.starts_with("mcp__")
        && let Ok(Some(endpoint)) = engine.store.approval_mcp_http_endpoint(record)
    {
        eprintln!(
            "\n\x1b[1;33m● {}\x1b[0m\n  MCP HTTP destination: {endpoint}",
            record.tool_name
        );
        let detail = record
            .preview
            .split_once('\n')
            .filter(|(header, _)| header.starts_with("MCP HTTP "))
            .map_or(record.preview.as_str(), |(_, detail)| detail);
        if !detail.is_empty() && detail != record.tool_name {
            eprintln!("  {detail}");
        }
        return;
    }
    let Ok(task) = engine.store.task(&record.task_id) else {
        eprintln!(
            "\n\x1b[33m[approval]\x1b[0m {} {}",
            record.tool_name, record.preview
        );
        return;
    };

    let raw_args = task
        .messages
        .iter()
        .flat_map(|m| m.tool_calls())
        .find(|c| c.id == record.tool_call_id)
        .and_then(|c| serde_json::from_str::<Value>(&c.arguments).ok())
        .or_else(|| serde_json::from_str::<Value>(&record.preview).ok());

    if matches!(
        coda::tool_results::canonical_tool_name(&record.tool_name),
        "write" | "edit"
    ) && let Some(args) = &raw_args
        && let Ok((_, before_bytes, after_bytes, rel_path)) = coda::workspace::preview_file_mutation(
            Path::new(&task.workspace),
            &record.tool_name,
            args,
            &task.spec.write_scopes,
        )
    {
        let before_str = before_bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("");
        let after_str = std::str::from_utf8(&after_bytes).unwrap_or("");
        eprintln!(
            "\n\x1b[1;33m● {}\x1b[0m \x1b[1m{}\x1b[0m",
            record.tool_name, rel_path
        );
        let patch = coda::git_diff::unified_diff(&rel_path, before_str, after_str, 3);
        if !patch.trim().is_empty() {
            render_ansi_unified_diff(&patch);
        }
        return;
    }

    if coda::tool_results::is_bash(&record.tool_name) {
        let cmd = raw_args
            .as_ref()
            .and_then(|a| a["command"].as_str())
            .unwrap_or(&record.preview);
        let shell = coda::workspace::shell_name();
        eprintln!("\n\x1b[1;33m● bash\x1b[0m ({shell}):\n  \x1b[1m{cmd}\x1b[0m");
        return;
    }

    eprintln!(
        "\n\x1b[1;33m● {}\x1b[0m {}",
        record.tool_name, record.preview
    );
}

use coda::workbench_access::{SessionAccess, TurnAccess, WorkbenchMode as TurnMode};

fn session_access(
    engine: &Engine,
    project: &Project,
    session: Option<&ActiveChatSession>,
) -> Result<SessionAccess, Failure> {
    if let Some(s) = session
        && let Some(id) = s.task_history.last()
    {
        let task = engine.store.task(id).map_err(super::review::error)?;
        return engine
            .store
            .workbench_session_access(&s.session_id, &task.spec)
            .map_err(super::review::error);
    }
    let snapshot = engine
        .project_config(&project.id)
        .map_err(super::review::error)?;
    Ok(SessionAccess::from_project(&snapshot.config))
}

struct AutoApproval {
    plan_mode: bool,
    next_mode: Option<TurnMode>,
    process_default: bool,
    session_override: Option<bool>,
}

impl AutoApproval {
    fn new(process_default: bool) -> Self {
        Self {
            plan_mode: false,
            next_mode: None,
            process_default,
            session_override: None,
        }
    }

    fn mode(&self) -> TurnMode {
        if self.plan_mode {
            TurnMode::Plan
        } else {
            TurnMode::Act
        }
    }
    fn resume_mode(&mut self, engine: &Engine, session: Option<&ActiveChatSession>) {
        self.plan_mode = session
            .and_then(|s| {
                let task = engine.store.task(s.task_history.last()?).ok()?;
                engine
                    .store
                    .workbench_session_access(&s.session_id, &task.spec)
                    .ok()
            })
            .is_some_and(|s| s.plan);
    }
    fn enabled(&self) -> bool {
        self.session_override.unwrap_or(self.process_default)
    }

    fn status(&self) -> &'static str {
        match (self.session_override, self.process_default) {
            (Some(true), _) => "ON (session)",
            (Some(false), _) => "OFF (session)",
            (None, true) => "ON (process -y)",
            (None, false) => "OFF",
        }
    }

    fn reset_session(&mut self) {
        self.session_override = None;
        self.plan_mode = false;
        self.next_mode = None;
    }
}

async fn prompt_inline_approval(auto_approve: &mut AutoApproval) -> bool {
    if !io::stdin().is_terminal() {
        eprintln!("非交互终端且当前自动批准已关闭，自动拒绝待审批操作。");
        return false;
    }
    eprint!("\x1b[1;36mApprove? [y]es / [n]o / [a]llow-session:\x1b[0m ");
    let _ = io::stderr().flush();
    let answer = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        let _ = io::stdin().read_line(&mut line);
        line
    })
    .await
    .unwrap_or_default();

    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => true,
        "a" | "allow" | "allow-session" | "all" => {
            auto_approve.session_override = Some(true);
            eprintln!("\x1b[32m✓ 已开启当前会话自动批准 (输入 /auto 可随时切换)\x1b[0m");
            true
        }
        _ => false,
    }
}

struct TurnPrompt<'a> {
    question: &'a str,
    piped: Option<&'a str>,
    /// Host text sent after the user's words, never expanded for `@` mentions.
    reminder: Option<&'a str>,
}

impl<'a> From<&'a str> for TurnPrompt<'a> {
    fn from(question: &'a str) -> Self {
        Self {
            question,
            piped: None,
            reminder: None,
        }
    }
}

impl TurnPrompt<'_> {
    fn title(&self) -> &str {
        if self.question.is_empty() {
            self.piped.unwrap_or("")
        } else {
            self.question
        }
    }

    fn expanded(&self, root: &Path, json_output: bool) -> String {
        let question = expand_context_mentions(root, self.question, json_output);
        let text = match self.piped {
            Some(data) if self.question.is_empty() => data.to_owned(),
            Some(data) => format!("<stdin>\n{data}\n</stdin>\n\n{question}"),
            None => question,
        };
        match self.reminder {
            Some(reminder) if text.is_empty() => reminder.to_owned(),
            Some(reminder) => format!("{text}\n\n{reminder}"),
            None => text,
        }
    }
}

async fn execute_turn_and_stream<'a>(
    engine: &Arc<Engine>,
    project: &Project,
    route: &Route,
    session_state: &mut Option<ActiveChatSession>,
    prompt: impl Into<TurnPrompt<'a>>,
    auto_approve: &mut AutoApproval,
    json_output: bool,
) -> Result<Task, Failure> {
    let input = prompt.into();
    let mode = auto_approve
        .next_mode
        .take()
        .unwrap_or_else(|| auto_approve.mode());
    let access = session_access(engine, project, session_state.as_ref())?
        .turn(mode)
        .map_err(super::review::error)?;
    let enriched_prompt = if matches!(mode, TurnMode::Review { .. } | TurnMode::StandaloneReview) {
        input.question.to_owned()
    } else {
        input.expanded(Path::new(&project.root_path), json_output)
    };
    let prompt = input.title();

    let (task_id, run_id, mut cursor) = if let Some(active) = session_state.as_mut() {
        match engine
            .send_chat_turn_in_mode(
                SendChatTurn {
                    write_scopes: Some(access.write_scopes.clone()),
                    allow_commands: Some(access.allow_commands),
                    role: Some(access.role.clone()),
                    session_id: active.session_id.clone(),
                    agent_id: active.agent_id.clone(),
                    expected_last_turn_id: active.last_turn_id.clone(),
                    message: enriched_prompt.clone(),
                    idempotency_key: uuid::Uuid::new_v4().to_string(),
                },
                Some(mode),
            )
            .await
        {
            Ok(receipt) => {
                active.last_turn_id = receipt.turn.id;
                active.turn_count += 1;
                active
                    .task_history
                    .push(receipt.task.legacy_task_id.clone());
                (
                    receipt.task.legacy_task_id,
                    active.run_id.clone(),
                    active.event_cursor,
                )
            }
            Err(err)
                if mode != TurnMode::Act
                    || err.downcast_ref::<coda::domain::ChatTurnError>()
                        == Some(&coda::domain::ChatTurnError::InvalidInput) =>
            {
                return Err(Failure::custom("turn_error", err.to_string()));
            }
            Err(err) => {
                if !json_output {
                    eprintln!("\x1b[33m  ! 无法继续原会话 ({err})，已开启新会话\x1b[0m");
                }
                auto_approve.reset_session();
                *session_state = None;
                start_fresh_session(
                    engine,
                    project,
                    route,
                    prompt,
                    &enriched_prompt,
                    session_state,
                    (mode, &access),
                )
                .await?
            }
        }
    } else {
        start_fresh_session(
            engine,
            project,
            route,
            prompt,
            &enriched_prompt,
            session_state,
            (mode, &access),
        )
        .await?
    };

    let mut handled_approvals = HashSet::new();
    let mut mid_line = false;
    let mut in_reasoning = false;
    let mut reasoning_ended_newline = false;

    let drain_events = |cursor: &mut i64,
                        mid_line: &mut bool,
                        in_reasoning: &mut bool,
                        reasoning_ended_newline: &mut bool| {
        while let Ok(events) = engine.store.events(&run_id, *cursor) {
            if events.is_empty() {
                break;
            }
            let batch_len = events.len();
            let prev_cursor = *cursor;
            for ev in events {
                *cursor = ev.seq;
                if ev.task_id != task_id || json_output {
                    continue;
                }
                match ev.kind.as_str() {
                    "unknown:mcp_login_required" => {
                        if let Some(server) = ev.data["server"].as_str() {
                            finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                            eprintln!(
                                "MCP {server} 需要登录。请在此工作区运行 coda mcp login {server}，或在聊天中输入 /mcp login {server}。"
                            );
                        }
                    }
                    "reasoning_delta" => {
                        if let Some(text) = ev.data["text"].as_str()
                            && !text.is_empty()
                        {
                            if !*in_reasoning {
                                if *mid_line {
                                    println!();
                                    *mid_line = false;
                                }
                                eprint!("\x1b[90m  💭 ");
                                *in_reasoning = true;
                            }
                            eprint!("\x1b[90m{text}\x1b[0m");
                            let _ = io::stderr().flush();
                            *reasoning_ended_newline = text.ends_with('\n');
                        }
                    }
                    "delta" => {
                        if let Some(text) = ev.data["text"].as_str()
                            && !text.is_empty()
                        {
                            finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                            print!("{text}");
                            let _ = io::stdout().flush();
                            *mid_line = !text.ends_with('\n');
                        }
                    }
                    "tool_start" | "tool.started" => {
                        finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                        let name = ev.data["name"]
                            .as_str()
                            .or_else(|| ev.data["tool_name"].as_str())
                            .unwrap_or("tool");
                        if *mid_line
                            && (!matches!(name, "explore_files" | "explore_parallel")
                                || io::stdout().is_terminal())
                        {
                            println!();
                            *mid_line = false;
                        }
                        let detail = summarize_tool_start(engine, &task_id, name, &ev.data);
                        let badge = if name.starts_with("mcp__") {
                            "mcp"
                        } else {
                            "tool"
                        };
                        if detail.is_empty() {
                            eprintln!("\x1b[90m  ▸ [{badge}] {name}\x1b[0m");
                        } else {
                            eprintln!("\x1b[90m  ▸ [{badge}] {name} {detail}\x1b[0m");
                        }
                    }
                    "unknown:exploration_branch" if ev.data["name"] == "explore_parallel" => {
                        let (Some(id), Some(index), Some(total)) = (
                            ev.data["tool_call_id"].as_str(),
                            ev.data["index"].as_u64(),
                            ev.data["total"].as_u64(),
                        ) else {
                            continue;
                        };
                        let status = match ev.data["status"].as_str() {
                            Some("ok") => "Summary ready",
                            Some("no_matches") => "No matches",
                            Some("error") => "Failed",
                            _ => continue,
                        };
                        finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                        eprintln!(
                            "\x1b[90m    ↳ [explore_parallel] [{id:?}] Branch {index}/{total}: {status}\x1b[0m"
                        );
                    }
                    "tool_result" | "tool.finished" => {
                        let name = ev.data["name"]
                            .as_str()
                            .or_else(|| ev.data["tool_name"].as_str())
                            .unwrap_or("tool");
                        let res = &ev.data["result"];
                        if name == "explore_parallel" {
                            if let Some(id) = ev.data["tool_call_id"].as_str() {
                                finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                                let status = if res["branches"].is_array() {
                                    "Results returned"
                                } else {
                                    "Exploration failed"
                                };
                                eprintln!("\x1b[90m    ↳ [{name}] [{id:?}] {status}\x1b[0m");
                            }
                        } else if name == "explore_files" {
                            finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                            if res["summary"].is_string() && res.get("error").is_none() {
                                eprintln!("\x1b[90m    ↳ [{name}] Summary ready\x1b[0m");
                            } else {
                                eprintln!("\x1b[33m    ↳ [{name}] No summary returned\x1b[0m");
                            }
                        } else if let Some(err) = res.get("error").and_then(Value::as_str) {
                            finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                            eprintln!("\x1b[33m    ↳ [{name}] error: {err}\x1b[0m");
                        } else if let Some(code) = res.get("exit_code").and_then(Value::as_i64)
                            && code != 0
                        {
                            finish_reasoning_line(in_reasoning, reasoning_ended_newline);
                            eprintln!("\x1b[33m    ↳ [{name}] exit_code={code}\x1b[0m");
                        }
                    }
                    _ => {}
                }
            }
            if *cursor <= prev_cursor || batch_len < 500 {
                break;
            }
        }
    };

    loop {
        drain_events(
            &mut cursor,
            &mut mid_line,
            &mut in_reasoning,
            &mut reasoning_ended_newline,
        );

        if let Ok(approvals) = engine.store.approvals_for_task(&task_id) {
            for record in approvals {
                if record.status == ApprovalStatus::Pending
                    && handled_approvals.insert(record.id.clone())
                {
                    if !json_output {
                        finish_reasoning_line(&mut in_reasoning, &mut reasoning_ended_newline);
                    }
                    if mid_line && !json_output {
                        println!();
                        mid_line = false;
                    }
                    if !json_output {
                        display_approval_preview(engine, &record);
                    }
                    let automatic = mode != TurnMode::Init && auto_approve.enabled();
                    let approve = if automatic {
                        if !json_output {
                            eprintln!("\x1b[90m  ✓ [auto-approved] {}\x1b[0m", record.tool_name);
                        }
                        true
                    } else if json_output {
                        false
                    } else {
                        prompt_inline_approval(auto_approve).await
                    };
                    let ack_net = approve && coda::tool_results::is_bash(&record.tool_name);
                    let _ = engine.decide_approval_with_network_ack(
                        &record.id,
                        approve,
                        Some(if automatic { "cli-auto" } else { "user" }),
                        ack_net,
                    );
                }
            }
        }

        let task = engine
            .store
            .task(&task_id)
            .map_err(|e| Failure::custom("task_error", format!("读取任务状态失败: {e}")))?;

        if !matches!(task.status.as_str(), "queued" | "running") && !engine.is_busy() {
            drain_events(
                &mut cursor,
                &mut mid_line,
                &mut in_reasoning,
                &mut reasoning_ended_newline,
            );
            if !json_output {
                finish_reasoning_line(&mut in_reasoning, &mut reasoning_ended_newline);
            }
            if mid_line && !json_output {
                println!();
            }
            if !json_output && task.usage.is_object() {
                let prompt_tokens = task.usage["prompt_tokens"].as_u64();
                let completion_tokens = task.usage["completion_tokens"].as_u64();
                let total_tokens = task.usage["total_tokens"].as_u64();
                if prompt_tokens.is_some() || completion_tokens.is_some() || total_tokens.is_some()
                {
                    let p = prompt_tokens.unwrap_or(0);
                    let c = completion_tokens.unwrap_or(0);
                    let t = total_tokens.unwrap_or(p + c);
                    eprintln!("\x1b[90m  [tokens: prompt={p}, completion={c}, total={t}]\x1b[0m");
                }
            }
            if let Some(active) = session_state.as_mut() {
                active.event_cursor = cursor;
            } else {
                auto_approve.reset_session();
            }
            return Ok(task);
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            _ = tokio::signal::ctrl_c() => {
                if !json_output {
                    finish_reasoning_line(&mut in_reasoning, &mut reasoning_ended_newline);
                }
                if mid_line && !json_output {
                    println!();
                    mid_line = false;
                }
                if !json_output {
                    eprintln!("\x1b[33m^C 正在停止当前回合...\x1b[0m");
                }
                let _ = engine.cancel(&task_id);
            }
        }
    }
}

fn finish_reasoning_line(in_reasoning: &mut bool, reasoning_ended_newline: &mut bool) {
    if *in_reasoning {
        if !*reasoning_ended_newline {
            eprintln!();
        }
        *in_reasoning = false;
        *reasoning_ended_newline = false;
    }
}

async fn start_fresh_session(
    engine: &Arc<Engine>,
    project: &Project,
    route: &Route,
    display_prompt: &str,
    enriched_prompt: &str,
    session_state: &mut Option<ActiveChatSession>,
    (mode, access): (TurnMode, &TurnAccess),
) -> Result<(String, String, i64), Failure> {
    let snap = engine
        .project_config(&project.id)
        .map_err(|e| Failure::custom("project_error", e.to_string()))?;
    let first_line = display_prompt.lines().next().unwrap_or(display_prompt);
    let title: String = first_line.trim().chars().take(60).collect();
    let run = engine
        .start_in_project_mode(
            StartInProject {
                project_id: project.id.clone(),
                expected_config_revision: snap.revision,
                request: RunRequest {
                    title: if title.is_empty() {
                        "coding session".into()
                    } else {
                        title
                    },
                    kind: SessionKind::Chat,
                    tasks: vec![TaskSpec {
                        name: "coder".into(),
                        role: access.role.clone(),
                        route_id: route.id.clone(),
                        prompt: enriched_prompt.to_owned(),
                        depends_on: vec![],
                        write_scopes: access.write_scopes.clone(),
                        tools: true,
                        allow_commands: access.allow_commands,
                        max_rounds: WORKBENCH_MAX_ROUNDS,
                    }],
                },
                idempotency_key: uuid::Uuid::new_v4().to_string(),
            },
            Some(mode),
        )
        .await
        .map_err(|e| Failure::custom("start_error", format!("启动会话失败: {e}")))?;

    let task_id = run
        .tasks
        .first()
        .map(|t| t.id.clone())
        .ok_or_else(|| Failure::fixed("start_error", "新运行未包含任务", false))?;

    if let Ok(ctx) = engine.store.run_context(&run.id)
        && let Some(first_task) = ctx.tasks.first()
    {
        *session_state = Some(ActiveChatSession {
            session_id: ctx.session.id,
            agent_id: first_task.agent_id.clone(),
            last_turn_id: ctx.latest_turn.id,
            run_id: run.id.clone(),
            event_cursor: 0,
            turn_count: 1,
            task_history: vec![task_id.clone()],
        });
    }

    Ok((task_id, run.id, 0))
}

fn run_quick_git(workspace: &Path, args: &[&str]) -> Option<String> {
    let git_exe = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|d| d.is_absolute())
            .map(|d| d.join(if cfg!(windows) { "git.exe" } else { "git" }))
            .find(|c| c.is_file() && !c.starts_with(workspace))
    })?;
    let mut cmd = std::process::Command::new(git_exe);
    cmd.current_dir(workspace)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["--no-pager"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

fn read_repl_input<R: BufRead, F: FnMut()>(
    reader: &mut R,
    mut on_continuation: F,
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    loop {
        let mut buf = String::new();
        match reader.read_line(&mut buf) {
            Ok(0) => {
                if lines.is_empty() {
                    return None;
                }
                break;
            }
            Ok(_) => {
                let trimmed_eol = buf.trim_end_matches(['\r', '\n']);
                if let Some(without_slash) = trimmed_eol.strip_suffix('\\') {
                    lines.push(without_slash.to_owned());
                    on_continuation();
                } else {
                    lines.push(trimmed_eol.to_owned());
                    break;
                }
            }
            Err(_) => {
                return if lines.is_empty() {
                    None
                } else {
                    Some(lines.join("\n"))
                };
            }
        }
    }
    Some(lines.join("\n"))
}

async fn read_chat_input(
    prompt_label: &'static str,
    interactive: bool,
    json_output: bool,
) -> Result<Option<String>, Failure> {
    if interactive {
        match super::line_editor::read(prompt_label).await {
            Ok(line) => return Ok(line),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                print!("{prompt_label}");
                let _ = io::stdout().flush();
            }
            Err(err) => return Err(Failure::custom("terminal_error", err.to_string())),
        }
    }
    let read = tokio::task::spawn_blocking(move || {
        read_repl_input(&mut io::stdin().lock(), || {
            if !json_output {
                print!("... ");
                let _ = io::stdout().flush();
            }
        })
    });
    #[cfg(unix)]
    let line = tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal.map_err(|e| Failure::custom("signal_error", e.to_string()))?;
            return Ok(None);
        }
        result = read => result,
    };
    #[cfg(windows)]
    let line = read.await;
    line.map_err(|e| Failure::custom("terminal_error", e.to_string()))
}

pub(super) async fn run_chat(
    instance_lock: &mut Option<std::fs::File>,
    top_data_dir: Option<PathBuf>,
    top_workspace: Option<PathBuf>,
    json_output: bool,
    args: ChatArgs,
) -> Result<(), Failure> {
    let data_dir = resolve_user_data_dir(args.data_dir.or(top_data_dir));
    let target_dir = args
        .dir
        .or(top_workspace)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let engine = open_local_engine(instance_lock, &data_dir)?;
    let result = async {
        let (project, mut route, mut session_state) = open_workbench_context(
            &engine, target_dir, args.route.as_deref(), args.model.as_deref(),
            args.continue_session, args.resume.as_deref(), json_output,
        ).await?;
        let mut auto_approve = AutoApproval::new(args.auto_approve);
        auto_approve.resume_mode(&engine, session_state.as_ref());

        if !json_output {
            println!(
                "\x1b[1;35m⚡ Coda CLI\x1b[0m · model=\x1b[1m{}\x1b[0m · route=\x1b[36m{}\x1b[0m · auto-approve={}\n\
                 \x1b[90mWorkspace: {}  (type /help for commands, /exit to quit)\x1b[0m",
                route.model,
                route.id,
                auto_approve.status(),
                project.root_path
            );
        }

        let initial = args.prompt.join(" ");
        if !initial.trim().is_empty() {
            let task = execute_turn_and_stream(
                &engine,
                &project,
                &route,
                &mut session_state,
                initial.trim(),
                &mut auto_approve,
                json_output,
            )
            .await?;
            if task.status != "completed"
                && let Some(err) = &task.error
            {
                eprintln!("\x1b[31m[{}] {}\x1b[0m", task.status, err);
            }
        }

        loop {
            let prompt_label = if auto_approve.plan_mode { "coda [plan]> " } else { "coda> " };
            let interactive = !json_output && io::stdin().is_terminal() && io::stdout().is_terminal();
            if !json_output {
                println!();
                if !interactive { print!("\x1b[1;32m{prompt_label}\x1b[0m"); }
                let _ = io::stdout().flush();
            }
            let maybe_line = read_chat_input(prompt_label, interactive, json_output).await?;

            let Some(raw_line) = maybe_line else {
                break;
            };
            let input = raw_line.trim();
            if input.is_empty() {
                continue;
            }

            if !input.contains('\n')
                && let Some(cmd_rest) = input.strip_prefix('/')
            {
                let (slash_cmd, arg_str) = cmd_rest
                    .split_once(char::is_whitespace)
                    .map(|(c, a)| (c, a.trim()))
                    .unwrap_or((cmd_rest, ""));
                match slash_cmd {
                    "exit" | "quit" | "q" => break,
                    "help" | "h" | "?" => super::slash_commands::print_help(),
                    "mcp" => {
                        let args: Vec<_> = arg_str.split_whitespace().collect();
                        if matches!(args.as_slice(), [] | ["list"] | ["list","--probe"] | ["--probe"]) {
                            let root=Path::new(&project.root_path);
                            let result=async {
                                let mut report=coda::mcp::inspect_workspace_servers(Some(&engine.store),root)?;
                                if args.contains(&"--probe") {
                                    coda::mcp::probe_workspace_servers(Some(engine.store.clone()),root,&mut report).await?;
                                }
                                Ok::<_,anyhow::Error>(report)
                            }.await;
                            match result {
                                Ok(report) => super::doctor::print_servers(&report,json_output)?,
                                Err(e) => Failure::custom("mcp_inspection",e.to_string()).print(json_output),
                            }
                            continue;
                        }
                        let (server, callback_port) = match args.as_slice() {
                            ["login", server] => (*server, Some(0)),
                            ["login", server, "--callback-port", port] => (*server, port.parse::<u16>().ok()),
                            _ => ("", None),
                        };
                        let Some(port) = callback_port else {
                            eprintln!("用法：/mcp [list [--probe] | login <server> [--callback-port <port>]]");
                            continue;
                        };
                        match coda::mcp::oauth::login(&engine.store, Path::new(&project.root_path), server, port).await {
                            Ok(()) => println!("MCP OAuth 登录成功。"),
                            Err(error) => eprintln!("MCP OAuth 登录失败：{error}"),
                        }
                    }
                    "auto" => {
                        auto_approve.session_override = Some(!auto_approve.enabled());
                        println!("Auto-approve is now {}", auto_approve.status());
                    }
                    "new" | "clear" => {
                        auto_approve.reset_session();
                        session_state = None;
                        println!("\x1b[32m✓ 已重置上下文；下一条消息将开启全新会话。\x1b[0m");
                    }
                    "goal" => {
                        if let Err(error) = goal::slash(
                            &engine,
                            &project,
                            &route,
                            &mut session_state,
                            &mut auto_approve,
                            json_output,
                            arg_str,
                        )
                        .await
                        {
                            error.print(json_output);
                        }
                    }
                    "jobs" => {
                        let Some(active) = &session_state else {
                            eprintln!("请先开启会话或用 /resume 选择会话。");
                            continue;
                        };
                        // Durable exploration holds the provider and retry state machines.
                        // Poll it on the heap to fit the Windows main thread's stack.
                        match Box::pin(super::jobs::slash(&engine, &active.session_id, arg_str, json_output)).await {
                            Ok(()) => {}
                            Err(error) => error.print(json_output),
                        }
                    }
                    "sessions" => {
                        let sessions = list_project_chat_sessions(&engine, &project);
                        if sessions.is_empty() {
                            println!("当前项目暂无历史会话记录。");
                        } else {
                            let active_id = session_state.as_ref().map(|a| a.session_id.0.as_str());
                            println!("\x1b[1mRecent Sessions ({}):\x1b[0m", project.name);
                            for item in sessions.iter().take(20) {
                                let marker = if active_id == Some(item.session_id.0.as_str()) {
                                    "\x1b[32m*\x1b[0m"
                                } else {
                                    " "
                                };
                                println!(
                                    " {marker} \x1b[36m{}\x1b[0m  [{}]  ({} turn{})  {}",
                                    item.session_id.0,
                                    item.latest_status,
                                    item.turn_count,
                                    if item.turn_count == 1 { "" } else { "s" },
                                    item.title
                                );
                            }
                        }
                    }
                    "resume" => {
                        let summary = match select_session(&engine, &project, arg_str, !json_output).await {
                            Ok(Some(s)) => s,
                            Ok(None) => continue,
                            Err(err) => { err.print(json_output); continue; }
                        };
                        {
                            match summary.effective_route(&engine).map(|effective| (summary, effective)) {

                                Ok((summary, effective)) => {
                                    route = effective;
                                    println!(
                                        "\x1b[32m✓ 已切换到会话 {} ({} turns, status={}): {}\x1b[0m",
                                        summary.session_id.0,
                                        summary.turn_count,
                                        summary.latest_status,
                                        summary.title
                                    );
                                    if session_state.as_ref().map(|s| &s.session_id) != Some(&summary.session_id) {
                                        auto_approve.reset_session();
                                    }
                                    session_state = Some(summary.into_active());
                                    auto_approve.resume_mode(&engine, session_state.as_ref());
                                }
                                Err(err) => err.print(false),
                            }
                        }
                    }
                    "fork" => {
                        let Some(active) = &session_state else { eprintln!("尚无当前会话"); continue; };
                        let source=active.session_id.clone();
                        match engine.store.fork_chat_session(&source,(!arg_str.is_empty()).then_some(arg_str)) {
                            Ok(new) => match select_session(&engine,&project,&new.id.0,false).await {
                                Ok(Some(summary)) => {
                                    route=summary.effective_route(&engine)?;
                                    session_state=Some(summary.into_active());
                                    let inherited_plan = auto_approve.plan_mode;
                                    auto_approve.reset_session();
                                    auto_approve.plan_mode = inherited_plan;
                                    println!("已切至分叉会话 {} ({})。两条会话共用同一工作目录；文件修改直接作用于当前目录。用 /resume {} 返回原对话。",new.title,new.id.0,source.0);
                                }
                                Ok(None) => eprintln!("已创建分叉会话 {}；可用 /resume 切换。",new.id.0),
                                Err(e) => e.print(json_output),
                            },
                            Err(e) => Failure::custom("fork_failed",e.to_string()).print(json_output),
                        }
                    }
                    "copy" | "export" => {
                        let Some(active)=&session_state else { eprintln!("尚无当前会话"); continue; };
                        let outcome=if slash_cmd=="copy" {
                            let n=if arg_str.is_empty() {Some(1)} else {arg_str.parse::<usize>().ok()};
                            match n {
                                Some(n) => super::transcript::copy(&engine,&active.session_id,n).map(|()|format!("已复制倒数第 {n} 条回复")),
                                None => Err(anyhow::anyhow!("用法 /copy [正整数]")),
                            }
                        } else {
                            super::transcript::export(&engine,&active.session_id,Path::new(&project.root_path),arg_str)
                                .map(|path|format!("已导出 {}",path.display()))
                        };
                        match outcome {Ok(msg)=>println!("{msg}"),Err(e)=>Failure::custom("transcript",e.to_string()).print(json_output)}
                    }
                    "init" => {
                        if !matches!(arg_str,""|"--force") { eprintln!("用法 /init [--force]"); continue; }
                        if auto_approve.plan_mode { eprintln!("计划模式为只读；使用 /plan off 后再生成项目说明。"); continue; }
                        let file=Path::new(&project.root_path).join("AGENTS.md");
                        match std::fs::symlink_metadata(&file) {
                            Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {eprintln!("AGENTS.md 必须为普通文件");continue;}
                            Ok(_) if arg_str!="--force" => {eprintln!("AGENTS.md 已存在；使用 /init --force 审阅替换草稿。");continue;}
                            Err(e) if e.kind()!=io::ErrorKind::NotFound => {eprintln!("无法检查 AGENTS.md：{e}");continue;}
                            _ => {}
                        }
                        auto_approve.next_mode=Some(TurnMode::Init);
                        let prompt="阅读当前工程的目录、清单、现有构建脚本和代码约定。生成适用于本工程的 AGENTS.md 草稿，列出模块边界、实际可用的构建与测试命令和贡献规范。通过 write_file 或 edit_file 仅写工程根目录的 AGENTS.md，提交逐行差异供用户批准。";
                        match execute_turn_and_stream(&engine,&project,&route,&mut session_state,prompt,&mut auto_approve,json_output).await {
                            Ok(task) if task.status!="completed" => eprintln!("生成草稿结束状态：{}",task.status),
                            Ok(_) => {},
                            Err(e) => e.print(json_output),
                        }
                    }
                    "rename" => {
                        if let Some(active) = &session_state {
                            match engine.store.rename_session(&active.session_id, arg_str) {
                                Ok(()) => println!("会话已重命名为 {}", arg_str.trim()),
                                Err(err) => eprintln!("重命名失败：{err}"),
                            }
                        } else { eprintln!("请先开启或恢复一个会话。"); }
                    }
                    "todos" | "todo" => {
                        let latest_tid = session_state
                            .as_ref()
                            .and_then(|active| active.task_history.last())
                            .cloned();
                        match latest_tid {
                            Some(tid) => match engine.store.task(&tid) {
                                Ok(task) => {
                                    let items = coda::workspace::todos_for_task(&task);
                                    if items.is_empty() {
                                        println!("当前会话暂无 Todo 任务项。");
                                    } else {
                                        let completed = items
                                            .iter()
                                            .filter(|i| i.status == "completed")
                                            .count();
                                        let in_progress = items
                                            .iter()
                                            .filter(|i| i.status == "inProgress")
                                            .count();
                                        let pending = items
                                            .iter()
                                            .filter(|i| i.status == "pending")
                                            .count();
                                        println!(
                                            "\x1b[1mSession Todos\x1b[0m ({} total: \x1b[32m{} completed\x1b[0m, \x1b[36m{} in progress\x1b[0m, {} pending):",
                                            items.len(),
                                            completed,
                                            in_progress,
                                            pending
                                        );
                                        for item in &items {
                                            let badge = match item.status.as_str() {
                                                "completed" => "\x1b[32m[✓]\x1b[0m",
                                                "inProgress" => "\x1b[36m[▸]\x1b[0m",
                                                "cancelled" => "\x1b[90m[✗]\x1b[0m",
                                                _ => "\x1b[90m[ ]\x1b[0m",
                                            };
                                            println!(
                                                "  {badge} {} \x1b[90m({})\x1b[0m",
                                                item.content, item.id
                                            );
                                        }
                                    }
                                }
                                Err(err) => eprintln!("\x1b[31m读取会话任务失败: {err}\x1b[0m"),
                            },
                            None => println!("当前没有活跃会话可查看 Todo 清单。"),
                        }
                    }
                    "checkpoint" => {
                        let target_task = session_state.as_ref().and_then(|active| {
                            active
                                .task_history
                                .iter()
                                .rev()
                                .find(|tid| {
                                    engine
                                        .changes(tid)
                                        .map(|c| !c.is_empty())
                                        .unwrap_or(false)
                                })
                                .or_else(|| active.task_history.last())
                                .cloned()
                        });
                        match target_task {
                            Some(tid) => {
                                let key = format!("cli-ckpt-{tid}");
                                match engine.create_checkpoint(&tid, &key).await {
                                    Ok(created) => {
                                        println!(
                                            "\x1b[32m✓ Checkpoint created:\x1b[0m \x1b[1m{}\x1b[0m (task={}, files={}, replayed={})",
                                            created.checkpoint.checkpoint_id,
                                            created.checkpoint.task_id,
                                            created.checkpoint.entries.len(),
                                            created.replayed
                                        );
                                        for entry in &created.checkpoint.entries {
                                            println!("  - {}", entry.path);
                                        }
                                    }
                                    Err(err) => {
                                        eprintln!("\x1b[31m创建检查点失败: {err}\x1b[0m");
                                    }
                                }
                            }
                            None => println!("当前会话尚无已完成任务可创建检查点。"),
                        }
                    }
                    "checkpoints" => {
                        let task_ids: Vec<String> = if let Some(active) = &session_state {
                            active.task_history.clone()
                        } else {
                            list_project_chat_sessions(&engine, &project)
                                .into_iter()
                                .flat_map(|s| s.task_history)
                                .collect()
                        };
                        if task_ids.is_empty() {
                            println!("当前项目暂无可用检查点记录。");
                        } else {
                            match engine.checkpoints_for_tasks(&task_ids) {
                                Ok(checkpoints) if checkpoints.is_empty() => {
                                    println!(
                                        "当前会话暂无已创建的检查点（输入 /checkpoint 创建检查点）。"
                                    );
                                }
                                Ok(checkpoints) => {
                                    println!(
                                        "\x1b[1mCheckpoints ({}):\x1b[0m",
                                        checkpoints.len()
                                    );
                                    for ckpt in checkpoints {
                                        let paths: Vec<&str> =
                                            ckpt.entries.iter().map(|e| e.path.as_str()).collect();
                                        let paths_summary = if paths.is_empty() {
                                            "(no file entries)".to_owned()
                                        } else {
                                            paths.join(", ")
                                        };
                                        println!(
                                            "  \x1b[36m{}\x1b[0m  task={}  ({} file{})  {}",
                                            ckpt.checkpoint_id,
                                            ckpt.task_id,
                                            ckpt.entries.len(),
                                            if ckpt.entries.len() == 1 { "" } else { "s" },
                                            paths_summary
                                        );
                                    }
                                }
                                Err(err) => {
                                    eprintln!("\x1b[31m查询检查点列表失败: {err}\x1b[0m");
                                }
                            }
                        }
                    }
                    "restore" => {
                        if arg_str.is_empty() {
                            println!("用法: /restore <checkpoint_id>");
                        } else {
                            match engine.restore_checkpoint(arg_str).await {
                                Ok(receipt) => {
                                    println!(
                                        "\x1b[32m✓ 已恢复检查点 {arg_str} ({} 处文件, status={:?}):\x1b[0m",
                                        receipt.restored, receipt.status
                                    );
                                    for item in &receipt.outcomes {
                                        println!("  - {} ({:?})", item.path, item.status);
                                    }
                                }
                                Err(err) => {
                                    eprintln!("\x1b[31m恢复检查点失败: {err}\x1b[0m");
                                }
                            }
                        }
                    }
                    "compact" => {
                        let latest_tid = session_state
                            .as_ref()
                            .and_then(|active| active.task_history.last())
                            .cloned();
                        match latest_tid {
                            Some(tid) => match engine.store.task(&tid) {
                                Ok(mut task) => {
                                    let before_count = task.messages.len();
                                    let before_bytes = serde_json::to_vec(&task.messages)
                                        .map(|b| b.len())
                                        .unwrap_or(0);
                                    let compacted =
                                        coda::engine::compact_neutral_messages(&task.messages);
                                    let after_count = compacted.len();
                                    let after_bytes = serde_json::to_vec(&compacted)
                                        .map(|b| b.len())
                                        .unwrap_or(0);
                                    let saved_kb =
                                        before_bytes.saturating_sub(after_bytes) as f64 / 1024.0;
                                    if compacted != task.messages {
                                        task.messages = compacted;
                                        task.updated_at = coda::domain::now();
                                        let _ = engine.store.save_task(&task);
                                        println!(
                                            "\x1b[32m✓ Context compacted:\x1b[0m {before_count} -> {after_count} messages ({saved_kb:.1} KB saved)"
                                        );
                                    } else {
                                        println!(
                                            "\x1b[90m✓ Context already compact:\x1b[0m {before_count} -> {after_count} messages ({saved_kb:.1} KB saved)"
                                        );
                                    }
                                }
                                Err(err) => eprintln!("\x1b[31m读取任务消息失败: {err}\x1b[0m"),
                            },
                            None => println!("当前没有活跃会话可压缩。"),
                        }
                    }
                    "routes" | "route" => {
                        if arg_str.is_empty() {
                            match engine.store.settings() {
                                Ok(Some(settings)) if !settings.routes.is_empty() => {
                                    println!("\x1b[1mConfigured Routes:\x1b[0m");
                                    for item in &settings.routes {
                                        let marker = if item.id == route.id {
                                            "\x1b[32m*\x1b[0m"
                                        } else {
                                            " "
                                        };
                                        println!(
                                            " {marker} \x1b[36m{}\x1b[0m  model=\x1b[1m{}\x1b[0m  ({})",
                                            item.id, item.model, item.base_url
                                        );
                                    }
                                }
                                Ok(_) => println!("当前尚未配置任何模型路由。"),
                                Err(err) => eprintln!("\x1b[31m读取路由配置失败: {err}\x1b[0m"),
                            }
                        } else if !host_route_id_valid(arg_str) {
                            eprintln!("无效的路由 ID `{arg_str}`。");
                        } else {
                            match ensure_route_ready(&engine, &project.id,Some(arg_str), None).await {
                                Ok(selected) => {
                                    let changed = selected.id != route.id;
                                    match ensure_project_route_ready(
                                        &engine,
                                        &project,
                                        &selected.id,
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            route = selected;
                                            if changed {
                                                auto_approve.reset_session();
                                                session_state = None;
                                                println!(
                                                    "\x1b[32m✓ 已切换到路由 `{}` (model=`{}`, base=`{}`)；已重置当前会话上下文。\x1b[0m",
                                                    route.id, route.model, route.base_url
                                                );
                                            } else {
                                                println!(
                                                    "\x1b[32m✓ 当前已在路由 `{}` (model=`{}`, base=`{}`)\x1b[0m",
                                                    route.id, route.model, route.base_url
                                                );
                                            }
                                        }
                                        Err(err) => err.print(false),
                                    }
                                }
                                Err(err) => err.print(false),
                            }
                        }
                    }
                    "model" => {
                        if arg_str.is_empty() {
                            println!("当前路由 `{}` 使用模型: \x1b[1m{}\x1b[0m", route.id, route.model);
                        } else {
                            match ensure_route_ready(&engine, &project.id,Some(&route.id), Some(arg_str)).await
                            {
                                Ok(updated) => {
                                    route = updated;
                                    let _ = ensure_project_route_ready(
                                        &engine,
                                        &project,
                                        &route.id,
                                    )
                                    .await;
                                    if session_state.is_some() {
                                        println!(
                                            "\x1b[32m✓ 已切换模型为 `{}` (保留当前会话上下文，下一轮直接生效)\x1b[0m",
                                            route.model
                                        );
                                    } else {
                                        println!(
                                            "\x1b[32m✓ 已切换模型为 `{}`\x1b[0m",
                                            route.model
                                        );
                                    }
                                }
                                Err(err) => err.print(false),
                            }
                        }
                    }
                    "plan" => {
                        let plan = match arg_str {
                            "" => !auto_approve.plan_mode,
                            "off" => false,
                            _ => true,
                        };
                        if let Some(active)=&session_state && let Err(e)=engine.store.set_workbench_plan(&active.session_id,&active.last_turn_id,plan) {
                            super::review::error(e).print(json_output);
                            continue;
                        }
                        auto_approve.plan_mode=plan;
                        if json_output {println!("{}",json!({"mode":if auto_approve.plan_mode {"Plan"}else{"Act"}}));}
                        else {println!("Mode: {}", if auto_approve.plan_mode { "Plan (read-only)" } else { "Act" });}
                        if !matches!(arg_str, "" | "on" | "off") {
                            match execute_turn_and_stream(&engine, &project, &route, &mut session_state, arg_str, &mut auto_approve, json_output).await {
                                Ok(task) if json_output => println!("{}",json!({"status":task.status,"output":task.output,"error":task.error})),
                                Ok(task) if task.status != "completed" => eprintln!("Planning ended with status {}: {}",task.status,task.error.unwrap_or_default()),
                                Ok(_) => {}
                                Err(e) => e.print(json_output),
                            }
                        }
                    }
                    "permissions" => {
                        let access = session_access(&engine,&project,session_state.as_ref())?.turn(auto_approve.mode()).map_err(super::review::error)?;
                        let plugins = ["builtin.files","builtin.shell"].map(|id| {
                            let enabled=engine.plugin_status(id).is_ok_and(|s| s.desired.enabled && s.runtime.admission_open);
                            json!({"id":id,"enabled":enabled})
                        });
                        let mcp = coda::mcp::inspect_workspace_servers(Some(&engine.store),Path::new(&project.root_path));
                        let (servers,issues) = match mcp {
                            Ok(info) => (info.servers.into_iter().map(|s| json!({"name":s.name,"enabled":s.enabled,"status":s.status})).collect::<Vec<_>>(),info.issues),
                            Err(e) => (Vec::new(),vec![e.to_string()]),
                        };
                        let info = json!({"mode": if auto_approve.plan_mode {"Plan"} else {"Act"},
                            "auto_approve":auto_approve.enabled(),"read_root":project.root_path,"write_scopes":access.write_scopes,
                            "allow_commands":access.allow_commands,"plugins":plugins,"mcp_enabled_for_turn":access.allow_commands && plugins[1]["enabled"]==true,
                            "mcp_servers":servers,"mcp_issues":issues});
                        if json_output {println!("{info}");} else {println!("{}",serde_json::to_string_pretty(&info).unwrap_or_default());}
                    }
                    "context" => {
                        let task = session_state.as_ref().and_then(|s| s.task_history.last()).map(|id| engine.store.task(id)).transpose().map_err(super::review::error)?;
                        let access = session_access(&engine,&project,session_state.as_ref())?.turn(auto_approve.mode()).map_err(super::review::error)?;
                        match super::context_stats::describe(&engine, &project, &route, task.as_ref(), &access.role, &access.write_scopes, access.allow_commands).await {
                            Ok(stats) => super::context_stats::print(&stats,json_output),
                            Err(error) => eprintln!("Context: {error}"),
                        }
                    }
                    "review" => {
                        let result: Result<(), Failure> = async {
                            let (base, focus) = super::review::parse_review(arg_str)?;
                            let root = Path::new(&project.root_path);
                            let task = session_state.as_ref().and_then(|s|s.task_history.last()).map(|id|engine.store.task(id)).transpose().map_err(super::review::error)?;
                            let patch = super::review::patch(&engine,root,task.as_ref(),base,false,None).await?;
                            if patch.is_empty() {
                                if json_output {println!("{}",json!({"ok":true,"status":"clean","output":"No changes to review."}));}
                                else {println!("No changes to review.");}
                                return Ok(());
                            }
                            super::review::require_network_grant(&engine,&project,&route)?;
                            let summary = coda::git_diff::workbench_summary(root,base).await.unwrap_or_default();
                            let prompt = super::review::prompt(&patch, &engine.scrub_transcript(&summary).map_err(super::review::error)?, focus)?;
                            auto_approve.next_mode=Some(TurnMode::Review { resume_plan:auto_approve.plan_mode });
                            let task = execute_turn_and_stream(&engine,&project,&route,&mut session_state,prompt.as_str(),&mut auto_approve,json_output).await?;
                            if json_output { println!("{}",json!({"ok":task.status=="completed","status":task.status,"output":task.output,"error":task.error})); }
                            if task.status!="completed" {return Err(Failure::custom("task_failed",task.error.unwrap_or(task.status)));}
                            Ok(())
                        }.await;
                        if let Err(error)=result {error.print(json_output);}
                    }
                    "status" => {
                        println!("Workspace   : {}", project.root_path);
                        println!("Project ID  : {}", project.id.0);
                        println!("Route/Model : {} / {}", route.id, route.model);
                        println!("Auto-Approve: {}", auto_approve.status());
                        if let Some(active) = &session_state {
                            let mut total_tokens = 0u64;
                            for tid in &active.task_history {
                                if let Ok(t) = engine.store.task(tid) {
                                    total_tokens +=
                                        t.usage["total_tokens"].as_u64().unwrap_or(0);
                                }
                            }
                            println!(
                                "Session     : {} ({} turns, {} total tokens)",
                                active.session_id.0, active.turn_count, total_tokens
                            );
                        } else {
                            println!("Session     : (none yet)");
                        }
                    }
                    "diff" => {
                        let root = Path::new(&project.root_path);
                        if !arg_str.is_empty() {
                            let result: Result<(), Failure> = async {
                                let (base, staged, path) = super::review::parse_diff(arg_str)?;
                                let task = session_state.as_ref().and_then(|s| s.task_history.last()).map(|id|engine.store.task(id)).transpose().map_err(super::review::error)?;
                                let diff = super::review::patch(&engine,root,task.as_ref(),base,staged,path).await?;
                                super::review::print_patch(&diff,json_output);
                                Ok(())
                            }.await;
                            if let Err(error)=result {error.print(json_output);}
                            continue;
                        }
                        println!("Use /diff <path>, /diff --all, /diff --staged [path], or /diff --base <ref> [path].");
                        if let Some(status) = run_quick_git(root, &["status", "--short"]) {
                            if status.is_empty() {
                                println!("Git working tree is clean.");
                            } else {
                                println!("\x1b[1mGit Status:\x1b[0m\n{status}");
                                if let Some(stat) = run_quick_git(root, &["diff", "--stat"])
                                    && !stat.is_empty()
                                {
                                    println!("\n\x1b[1mGit Diff Stat:\x1b[0m\n{stat}");
                                }
                            }
                        }
                        if let Some(active) = &session_state
                            && let Some(last_tid) = active.task_history.last()
                            && let Ok(changes) = engine.changes(last_tid)
                            && !changes.is_empty()
                        {
                            println!("\n\x1b[1mLatest Turn Tracked File Edits:\x1b[0m");
                            for ch in changes {
                                println!(
                                    "  - {} ({:?}, restorable={})",
                                    ch.path, ch.kind, ch.restorable
                                );
                            }
                        }
                    }
                    "undo" => {
                        let target_task = session_state.as_ref().and_then(|active| {
                            active.task_history.iter().rev().find(|tid| {
                                engine
                                    .changes(tid)
                                    .map(|c| c.iter().any(|item| item.restorable))
                                    .unwrap_or(false)
                            })
                        }).cloned();
                        match target_task {
                            Some(tid) => match engine.restore(&tid).await {
                                Ok(receipt) => {
                                    println!(
                                        "\x1b[32m✓ 已回滚任务 {} 的 {} 处文件修改 (status={:?}):\x1b[0m",
                                        tid, receipt.restored, receipt.status
                                    );
                                    for item in &receipt.outcomes {
                                        println!("  - {} ({:?})", item.path, item.status);
                                    }
                                }
                                Err(err) => eprintln!("\x1b[31m回滚失败: {err}\x1b[0m"),
                            },
                            None => println!("当前会话没有可回滚的文件修改。"),
                        }
                    }
                    other => {
                        eprintln!("未知命令 `/{other}`；输入 `/help` 查看支持的命令。");
                    }
                }
                continue;
            }

            let task = execute_turn_and_stream(
                &engine,
                &project,
                &route,
                &mut session_state,
                input,
                &mut auto_approve,
                json_output,
            )
            .await?;
            if task.status != "completed"
                && let Some(err) = &task.error
            {
                eprintln!("\x1b[31m[{}] {}\x1b[0m", task.status, err);
            }
        }
        Ok(())
    }
    .await;

    let _ = engine.shutdown(Duration::from_secs(10)).await;
    result
}

const PIPE_LIMIT: usize = 512 * 1024;

fn read_piped_input(reader: impl Read) -> Result<Option<String>, Failure> {
    let mut bytes = Vec::new();
    reader
        .take((PIPE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| Failure::custom("invalid_input", format!("无法读取 stdin: {e}")))?;
    let truncated = bytes.len() > PIPE_LIMIT;
    bytes.truncate(PIPE_LIMIT);
    let raw = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let text = match std::str::from_utf8(raw) {
        Ok(s) => s,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&raw[..e.valid_up_to()]).expect("validated UTF-8 prefix")
        }
        Err(_) => {
            return Err(Failure::fixed(
                "invalid_input",
                "stdin 必须为 UTF-8 文本",
                false,
            ));
        }
    };
    if truncated {
        eprintln!("stdin 超过 512 KiB，仅使用首段内容。");
        return Ok(Some(format!("{text}\n[stdin truncated at 512 KiB]")));
    }
    Ok((!text.trim().is_empty()).then(|| text.trim_end_matches(['\n', '\r']).to_owned()))
}

pub(super) async fn run_review(
    instance_lock: &mut Option<std::fs::File>,
    top_data_dir: Option<PathBuf>,
    top_workspace: Option<PathBuf>,
    json_output: bool,
    args: super::review::ReviewArgs,
) -> Result<(), Failure> {
    let data_dir = resolve_user_data_dir(args.data_dir.or(top_data_dir));
    let root = args
        .dir
        .or(top_workspace)
        .unwrap_or_else(|| PathBuf::from("."))
        .canonicalize()
        .map_err(super::review::error)?;
    let raw = coda::git_diff::workbench_patch(&root, args.base.as_deref(), false, None)
        .await
        .map_err(super::review::error)?
        .ok_or_else(|| {
            super::review::error("Use /review in a session to inspect recorded edits outside Git.")
        })?;
    if raw.is_empty() {
        if json_output {
            println!(
                "{}",
                json!({"ok":true,"status":"clean","output":"No changes to review."})
            );
        } else {
            println!("No changes to review.");
        }
        return Ok(());
    }
    let engine = open_local_engine(instance_lock, &data_dir)?;
    let result = async {
        let summary = coda::git_diff::workbench_summary(&root, args.base.as_deref())
            .await
            .map_err(super::review::error)?;
        let project = resolve_workbench_project(&engine, root).await?;
        let config = engine
            .project_config(&project.id)
            .map_err(super::review::error)?;
        let fresh = config.has_initial_defaults();
        let route_id = args
            .route
            .as_deref()
            .or(config.config.default_route_id.as_deref())
            .or_else(|| config.config.allowed_route_ids.first().map(String::as_str));
        if !fresh
            && (!config.config.tools
                || !route_id
                    .is_some_and(|id| config.config.allowed_route_ids.iter().any(|r| r == id)))
        {
            return Err(Failure::custom(
                "project_permission",
                "Project configuration does not authorize read tools and this review route.",
            ));
        }
        let route = if fresh {
            ensure_route_ready(&engine, &project.id, route_id, args.model.as_deref()).await?
        } else {
            super::review::existing_route(
                &engine,
                &project,
                &config.config,
                args.route.as_deref(),
                args.model.as_deref(),
            )?
        };
        if fresh {
            engine
                .configure_project(ConfigureProject {
                    project_id: project.id.clone(),
                    expected_revision: config.revision,
                    config: ProjectConfig {
                        allowed_route_ids: vec![route.id.clone()],
                        default_route_id: Some(route.id.clone()),
                        tools: true,
                        write_scopes: vec![],
                        allow_commands: false,
                    },
                })
                .await
                .map_err(super::review::error)?;
            prepare_workbench_route(&engine, &project, &route.id)?;
        }
        super::review::require_network_grant(&engine, &project, &route)?;
        let mut active = None;
        let prompt = super::review::prompt(
            &engine
                .scrub_transcript(&raw)
                .map_err(super::review::error)?,
            &engine
                .scrub_transcript(&summary)
                .map_err(super::review::error)?,
            &args.focus.join(" "),
        )?;
        let mut approvals = AutoApproval::new(false);
        approvals.next_mode = Some(TurnMode::StandaloneReview);
        let task = execute_turn_and_stream(
            &engine,
            &project,
            &route,
            &mut active,
            prompt.as_str(),
            &mut approvals,
            json_output,
        )
        .await?;
        if json_output {
            println!(
                "{}",
                json!({"ok":task.status=="completed","status":task.status,"task_id":task.id,
                "run_id":task.run_id,"session_id":active.as_ref().map(|s| &s.session_id.0),
                "output":task.output,"error":task.error,"usage":task.usage})
            );
        }
        if task.status == "completed" {
            Ok(())
        } else {
            Err(Failure::custom(
                "task_failed",
                task.error.unwrap_or(task.status),
            ))
        }
    }
    .await;
    let _ = engine.shutdown(Duration::from_secs(10)).await;
    result
}

pub(super) async fn run_ask(
    instance_lock: &mut Option<std::fs::File>,
    top_data_dir: Option<PathBuf>,
    top_workspace: Option<PathBuf>,
    json_output: bool,
    args: AskArgs,
) -> Result<(), Failure> {
    let data_dir = resolve_user_data_dir(args.data_dir.or(top_data_dir));
    let target_dir = args
        .dir
        .or(top_workspace)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let question = if args.prompt.as_slice() == ["-"] {
        String::new()
    } else {
        args.prompt.join(" ")
    };
    let piped = if io::stdin().is_terminal() {
        None
    } else {
        read_piped_input(io::stdin().lock())?
    };
    if question.trim().is_empty() && piped.is_none() {
        return Err(Failure::fixed(
            "invalid_input",
            "请提供问题或通过 stdin 输入内容",
            false,
        ));
    }
    let prompt = TurnPrompt {
        question: question.trim(),
        piped: piped.as_deref(),
        reminder: None,
    };

    let engine = open_local_engine(instance_lock, &data_dir)?;
    let outcome = async {
        let (project, route, mut session_state) = open_workbench_context(
            &engine,
            target_dir,
            args.route.as_deref(),
            args.model.as_deref(),
            args.continue_session,
            args.resume.as_deref(),
            json_output,
        )
        .await?;
        let mut auto_approve = AutoApproval::new(args.auto_approve);
        auto_approve.resume_mode(&engine, session_state.as_ref());

        let task = execute_turn_and_stream(
            &engine,
            &project,
            &route,
            &mut session_state,
            prompt,
            &mut auto_approve,
            json_output,
        )
        .await?;

        if json_output {
            println!(
                "{}",
                json!({
                    "ok": task.status == "completed",
                    "status": task.status,
                    "task_id": task.id,
                    "run_id": task.run_id,
                    "session_id": session_state.as_ref().map(|s| &s.session_id.0),
                    "output": task.output,
                    "error": task.error,
                    "usage": task.usage,
                })
            );
        }

        if task.status == "completed" {
            Ok(())
        } else {
            Err(Failure::custom(
                "task_failed",
                task.error
                    .unwrap_or_else(|| format!("任务未完成，结束状态: {}", task.status)),
            ))
        }
    }
    .await;

    let _ = engine.shutdown(Duration::from_secs(10)).await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_is_bounded_and_keeps_utf8_at_a_truncated_boundary() {
        let text = "中".repeat(PIPE_LIMIT / 3 + 2);
        let clipped = read_piped_input(text.as_bytes()).unwrap().unwrap();
        assert!(clipped.ends_with("[stdin truncated at 512 KiB]"));
        assert!(clipped.starts_with('中'));
        assert!(read_piped_input(b" \n".as_slice()).unwrap().is_none());
        assert!(read_piped_input(&[0xff][..]).is_err());
        assert_eq!(
            read_piped_input(b"one\n".as_slice()).unwrap().as_deref(),
            Some("one")
        );
    }

    #[test]
    fn exploration_progress_shows_only_single_line_file_labels() {
        let scope = exploration_scope(&json!({
            "question": "private question",
            "paths": ["src/lib.rs", "example\nfile.rs"]
        }));
        assert_eq!(scope, r#"Exploring "src/lib.rs", "example\nfile.rs""#);
        assert_eq!(exploration_scope(&Value::Null), "Exploring files");
    }

    #[test]
    fn read_repl_input_joins_backslash_multiline_continuations() {
        let mut cursor = io::Cursor::new(
            b"Explain this:\\\r\nfn main() {\\\n    println!(\"hi\");\n}\n" as &[u8],
        );
        let mut continuations = 0usize;
        let joined = read_repl_input(&mut cursor, || {
            continuations += 1;
        })
        .unwrap();
        assert_eq!(continuations, 2);
        assert_eq!(joined, "Explain this:\nfn main() {\n    println!(\"hi\");");

        let closing = read_repl_input(&mut cursor, || {}).unwrap();
        assert_eq!(closing, "}");

        assert!(read_repl_input(&mut cursor, || {}).is_none());
    }
}
