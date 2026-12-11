//! Session goals (Sprint 07 S7-T2, same rules as the desktop Harness): the user sets an
//! objective and starts every continuation segment; the host runs a bounded number of rounds;
//! the model can only report the goal `complete` or `blocked` through `updateGoal`.

use crate::domain::Task;
use crate::messages::{NeutralMessage, NeutralRole};
use crate::store::Store;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

pub const UPDATE_GOAL: &str = "updateGoal";
pub const DEFAULT_MAX_ROUNDS: u32 = 8;
pub const MAX_ROUNDS_LIMIT: u32 = 30;
pub const MAX_REQUESTS: u32 = 128;
const REQUESTS_PER_ROUND: u32 = 64;
const NO_PROGRESS_ROUNDS: u32 = 3;
const TEXT_CHARS: std::ops::RangeInclusive<usize> = 4..=2000;
const MAX_GOAL_ID_CHARS: usize = 64;
const ERROR_SUMMARY_CHARS: usize = 500;
pub(crate) const MIGRATION_ID: &str = "session-goals-v21";
/// Every goal turn carries one reminder block that starts with this line prefix.
const REMINDER_HEAD: &str = "<system-reminder>\n[Session goal ";

/// Tools that never change the workspace or anything outside the session. A round that only
/// ran these (or nothing) made no progress. `bash` always counts as progress.
const READ_ONLY_TOOLS: &[&str] = &[
    "read",
    "ls",
    "glob",
    "grep",
    "gitStatus",
    "todoPlan",
    "bashOutput",
    "explore_files",
    "explore_parallel",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalStatus {
    Active,
    Paused,
    Completed,
    Blocked,
    Cancelled,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "active" => Self::Active,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "blocked" => Self::Blocked,
            "cancelled" => Self::Cancelled,
            other => bail!("未知的目标状态 {other}"),
        })
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Blocked | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    MaxRoundsReached,
    RequestBudgetReached,
    NoProgress,
    TurnError,
    OwnerDenied,
    UserStopped,
    Interrupted,
}

impl PauseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaxRoundsReached => "maxRoundsReached",
            Self::RequestBudgetReached => "requestBudgetReached",
            Self::NoProgress => "noProgress",
            Self::TurnError => "turnError",
            Self::OwnerDenied => "ownerDenied",
            Self::UserStopped => "userStopped",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "maxRoundsReached" => Self::MaxRoundsReached,
            "requestBudgetReached" => Self::RequestBudgetReached,
            "noProgress" => Self::NoProgress,
            "turnError" => Self::TurnError,
            "ownerDenied" => Self::OwnerDenied,
            "userStopped" => Self::UserStopped,
            "interrupted" => Self::Interrupted,
            other => bail!("未知的暂停原因 {other}"),
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MaxRoundsReached => "已达本段轮数上限",
            Self::RequestBudgetReached => "本段模型请求预算已用完",
            Self::NoProgress => "连续 3 轮没有实际进展",
            Self::TurnError => "本轮出错",
            Self::OwnerDenied => "你拒绝了授权",
            Self::UserStopped => "已手动停止",
            Self::Interrupted => "上次运行已中断",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Goal {
    pub id: String,
    /// `None` only while the first round of a brand-new session has not bound it yet.
    pub session_id: Option<String>,
    pub objective: String,
    pub status: GoalStatus,
    pub pause_reason: Option<PauseReason>,
    pub summary: Option<String>,
    pub max_rounds: u32,
    pub max_requests: u32,
    pub segment_rounds: u32,
    pub segment_requests: u32,
    pub total_rounds: u32,
    pub revision: u64,
    pub created_at: u64,
    pub updated_at: u64,
}

fn checked_text(value: &str, what: &str) -> Result<String> {
    let text = value.trim();
    ensure!(
        TEXT_CHARS.contains(&text.chars().count()),
        "{what}需要 {}–{} 个字符",
        TEXT_CHARS.start(),
        TEXT_CHARS.end()
    );
    Ok(text.to_owned())
}

/// The reminder block names the goal it belongs to; an objective must not be able to forge one.
fn checked_objective(value: &str) -> Result<String> {
    let text = checked_text(value, "目标")?;
    ensure!(
        !text.contains("<system-reminder>"),
        "目标不能包含 <system-reminder>"
    );
    Ok(text)
}

pub fn checked_rounds(rounds: Option<u32>) -> Result<u32> {
    let rounds = rounds.unwrap_or(DEFAULT_MAX_ROUNDS);
    ensure!(
        (1..=MAX_ROUNDS_LIMIT).contains(&rounds),
        "轮数上限需要在 1–{MAX_ROUNDS_LIMIT} 之间"
    );
    Ok(rounds)
}

impl Goal {
    pub fn new(
        session_id: Option<String>,
        objective: &str,
        max_rounds: Option<u32>,
    ) -> Result<Self> {
        let now = crate::domain::now();
        Ok(Self {
            id: uuid::Uuid::new_v4().to_string(),
            session_id,
            objective: checked_objective(objective)?,
            status: GoalStatus::Active,
            pause_reason: None,
            summary: None,
            max_rounds: checked_rounds(max_rounds)?,
            max_requests: MAX_REQUESTS,
            segment_rounds: 0,
            segment_requests: 0,
            total_rounds: 0,
            revision: 1,
            created_at: now,
            updated_at: now,
        })
    }

    fn touch(&mut self) {
        self.revision += 1;
        self.updated_at = crate::domain::now();
    }

    /// Starts a new segment with a fresh budget. Only an unfinished goal that is not being
    /// advanced right now (paused, or left active by a process that exited) can resume.
    pub fn resume(&mut self, max_rounds: Option<u32>) -> Result<()> {
        ensure!(
            !self.status.is_terminal(),
            "目标已结束，不能继续；请新建目标"
        );
        self.max_rounds = checked_rounds(max_rounds.or(Some(self.max_rounds)))?;
        self.status = GoalStatus::Active;
        self.pause_reason = None;
        self.summary = None;
        self.segment_rounds = 0;
        self.segment_requests = 0;
        self.touch();
        Ok(())
    }

    pub fn start_round(&mut self) {
        self.segment_rounds += 1;
        self.total_rounds += 1;
        self.touch();
    }

    pub fn pause(&mut self, reason: PauseReason, summary: Option<String>) {
        if self.status.is_terminal() {
            return;
        }
        self.status = GoalStatus::Paused;
        self.pause_reason = Some(reason);
        self.summary = summary;
        self.touch();
    }

    fn finish(&mut self, status: GoalStatus, summary: Option<String>) {
        self.status = status;
        self.pause_reason = None;
        self.summary = summary;
        self.touch();
    }

    pub fn cancel(&mut self) -> Result<()> {
        ensure!(!self.status.is_terminal(), "目标已结束");
        self.finish(GoalStatus::Cancelled, None);
        Ok(())
    }

    /// How the goal reads to the user: an `active` goal that no segment in this process is
    /// advancing was left behind by an exited process and shows as interrupted.
    pub fn displayed(mut self) -> Self {
        if self.status == GoalStatus::Active && !running(&self.id) {
            self.status = GoalStatus::Paused;
            self.pause_reason = Some(PauseReason::Interrupted);
        }
        self
    }

    pub fn remaining_requests(&self) -> u32 {
        self.max_requests.saturating_sub(self.segment_requests)
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "goalId": self.id,
            "status": self.status.as_str(),
            "objective": self.objective,
            "pauseReason": self.pause_reason.map(PauseReason::as_str),
            "summary": self.summary,
            "segmentRounds": self.segment_rounds,
            "maxRounds": self.max_rounds,
            "segmentRequests": self.segment_requests,
            "maxRequests": self.max_requests,
            "totalRounds": self.total_rounds,
            "revision": self.revision,
            "running": running(&self.id),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Turn text

fn reminder(goal: &Goal, heading: &str, body: &str) -> String {
    format!(
        "{REMINDER_HEAD}{} · {heading}]\ngoalId: {}\nobjective:\n{}\n\n{body}\n- When every completion criterion of the objective is verified, call updateGoal(goalId, action=\"complete\", summary=...) with the concrete deliverables and how they were verified.\n- If a persistent blocker prevents any further progress, call updateGoal(goalId, action=\"blocked\", summary=...) with the blocker and what the user needs to do.\n- Do not ask whether to continue; ask the user only when information or confirmation that only the user can give is genuinely required.\n</system-reminder>",
        goal.id, goal.id, goal.objective
    )
}

/// Appended to the user's own message in the round that starts a goal.
pub fn start_reminder(goal: &Goal) -> String {
    reminder(
        goal,
        &format!(
            "started · up to {} automatic rounds and {} model requests follow",
            goal.max_rounds, goal.max_requests
        ),
        "The user set the objective above as this session's goal. Work toward it now; automatic continuation rounds follow until it is complete, blocked or the budget runs out.",
    )
}

/// The whole message of an automatic continuation round.
pub fn continuation_reminder(goal: &Goal, round: u32) -> String {
    reminder(
        goal,
        &format!(
            "automatic continuation · round {round}/{} · {} model requests left in this segment",
            goal.max_rounds,
            goal.remaining_requests()
        ),
        "Continue the session goal. Check the actual workspace and tool state and continue from where the previous round stopped; do not repeat finished work.",
    )
}

/// The goal a turn message belongs to, read from its reminder block.
pub fn prompt_goal_id(prompt: &str) -> Option<&str> {
    let start = prompt.find(REMINDER_HEAD)? + REMINDER_HEAD.len();
    let rest = &prompt[start..];
    let id = rest.split_once(" · ")?.0;
    (!id.is_empty() && id.len() <= MAX_GOAL_ID_CHARS && !id.contains(char::is_whitespace))
        .then_some(id)
}

/// "自动续跑 · 第 k/N 轮" for the message of an automatic continuation round: host text that
/// is never shown as something the user wrote.
pub fn continuation_label(text: &str) -> Option<String> {
    let head = text.strip_prefix(REMINDER_HEAD)?.lines().next()?;
    let mut parts = head.split(" · ").skip(1);
    (parts.next()? == "automatic continuation").then_some(())?;
    let round = parts.next()?.strip_prefix("round ")?;
    Some(format!("自动续跑 · 第 {round} 轮"))
}

/// The user-written part of a goal turn message, without the reminder block.
pub fn user_text(text: &str) -> &str {
    text.find(REMINDER_HEAD)
        .map_or(text, |start| text[..start].trim_end())
}

// ---------------------------------------------------------------------------------------------
// Segments running in this process

pub struct Segment {
    pub goal: Goal,
    /// Model requests the current round may make; `None` keeps the session's own limit.
    pub round_cap: Option<usize>,
    /// The chat run the goal advances in; learnt from the first round of a new session.
    run_id: Option<String>,
    /// A new goal is stored once its first round reaches the model, never before.
    pub persisted: bool,
}

type Shared = Arc<Mutex<Segment>>;

static SEGMENTS: LazyLock<Mutex<HashMap<String, Shared>>> = LazyLock::new(Default::default);

fn lock(segment: &Shared) -> MutexGuard<'_, Segment> {
    segment.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers a segment for the goal until the guard is dropped.
pub struct SegmentGuard {
    id: String,
    segment: Shared,
}

impl SegmentGuard {
    pub fn open(goal: Goal, run_id: Option<String>, persisted: bool) -> Result<Self> {
        let id = goal.id.clone();
        let segment = Arc::new(Mutex::new(Segment {
            goal,
            round_cap: None,
            run_id,
            persisted,
        }));
        let mut all = SEGMENTS.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(!all.contains_key(&id), "该目标正在推进");
        all.insert(id.clone(), segment.clone());
        Ok(Self { id, segment })
    }

    pub fn lock(&self) -> MutexGuard<'_, Segment> {
        lock(&self.segment)
    }
}

impl Drop for SegmentGuard {
    fn drop(&mut self) {
        SEGMENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

pub fn running(goal_id: &str) -> bool {
    SEGMENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(goal_id)
}

/// The segment `task` is a round of: its message names a goal advancing in this process, in
/// the same chat run.
fn segment_for(task: &Task) -> Option<Shared> {
    let id = prompt_goal_id(&task.spec.prompt)?;
    let segment = SEGMENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()?;
    let same_run = lock(&segment)
        .run_id
        .as_deref()
        .is_none_or(|run| run == task.run_id);
    same_run.then_some(segment)
}

/// The narrower request limit of a goal round, if `task` is one.
pub fn round_limit(task: &Task) -> Option<usize> {
    segment_for(task).and_then(|segment| lock(&segment).round_cap)
}

/// Called before each model request. For a goal round, records the session on a goal that
/// started in a brand-new session and returns the `updateGoal` definition to declare.
pub fn prepare_round(store: &Store, task: &Task) -> Result<Option<Value>> {
    let Some(segment) = segment_for(task) else {
        return Ok(None);
    };
    if !task.spec.tools {
        return Ok(None);
    }
    let mut segment = lock(&segment);
    segment.run_id.get_or_insert_with(|| task.run_id.clone());
    if !segment.persisted {
        let session = {
            let db = store.db.lock().unwrap();
            crate::repository::Repository::new(&db).session_by_legacy_run(&task.run_id)?
        }
        .context("目标所在的会话不存在")?;
        let mut goal = segment.goal.clone();
        ensure!(
            goal.session_id
                .as_ref()
                .is_none_or(|id| *id == session.id.0),
            "目标所在的会话已切换"
        );
        goal.session_id = Some(session.id.0);
        insert(store, &goal)?;
        record_event(store, &task.id, "created", &goal)?;
        segment.goal = goal;
        segment.persisted = true;
    }
    Ok((!segment.goal.status.is_terminal()).then(definition))
}

pub fn definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": UPDATE_GOAL,
            "description": "Report the terminal outcome of the current session goal. Call with action=\"complete\" when every completion criterion is verified, or action=\"blocked\" if a persistent blocker prevents further progress.",
            "parameters": {
                "type": "object",
                "properties": {
                    "goalId": {"type": "string", "minLength": 1, "maxLength": MAX_GOAL_ID_CHARS},
                    "action": {"type": "string", "enum": ["complete", "blocked"]},
                    "summary": {
                        "type": "string",
                        "minLength": TEXT_CHARS.start(),
                        "maxLength": TEXT_CHARS.end(),
                        "description": "complete: concrete deliverables and how they were verified. blocked: the persistent condition that prevents progress and what the user needs to do."
                    }
                },
                "required": ["goalId", "action", "summary"],
                "additionalProperties": false
            }
        }
    })
}

/// Executes `updateGoal`. It can only end the goal this round is advancing.
pub fn update(store: &Store, task: &Task, args: &Value) -> Result<Value> {
    let fields = args.as_object().context("参数必须是对象")?;
    if let Some(key) = fields
        .keys()
        .find(|key| !matches!(key.as_str(), "goalId" | "action" | "summary"))
    {
        bail!("不支持的参数：{key}");
    }
    let goal_id = args["goalId"].as_str().context("缺少 goalId")?;
    let status = match args["action"].as_str() {
        Some("complete") => GoalStatus::Completed,
        Some("blocked") => GoalStatus::Blocked,
        _ => bail!("action 必须是 \"complete\" 或 \"blocked\""),
    };
    let summary = checked_text(
        args["summary"].as_str().context("缺少 summary")?,
        "summary ",
    )?;
    let segment = segment_for(task).context("当前回合没有进行中的会话目标")?;
    let mut segment = lock(&segment);
    ensure!(segment.goal.id == goal_id, "goalId 与当前会话目标不匹配");
    ensure!(
        !segment.goal.status.is_terminal(),
        "当前会话目标已结束，不能重复更新"
    );
    ensure!(segment.persisted, "会话目标尚未保存");
    let mut goal = segment.goal.clone();
    goal.finish(status, Some(summary));
    save(store, &goal)?;
    segment.goal = goal;
    record_event(store, &task.id, status.as_str(), &segment.goal)?;
    Ok(json!({
        "goalId": segment.goal.id,
        "status": status.as_str(),
        "summary": segment.goal.summary,
    }))
}

// ---------------------------------------------------------------------------------------------
// Round decisions

#[derive(Clone, Debug, Default)]
pub struct RoundOutcome {
    pub requests: u32,
    pub progressed: bool,
    pub error: Option<String>,
    pub denied: bool,
    pub stopped: bool,
    pub round_zero: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Continue { round: u32, cap: usize },
    Finished,
    Pause(PauseReason, Option<String>),
}

/// Tracks the no-progress breaker across the rounds of one segment.
#[derive(Default)]
pub struct Runner {
    idle_rounds: u32,
}

impl Runner {
    pub fn after_round(&mut self, goal: &mut Goal, outcome: RoundOutcome) -> Decision {
        if !outcome.round_zero {
            goal.segment_requests = goal.segment_requests.saturating_add(outcome.requests);
        }
        if goal.status.is_terminal() {
            // `updateGoal` already stored the outcome mid-round; this adds the round's requests.
            goal.touch();
            return Decision::Finished;
        }
        let pause = |reason| Decision::Pause(reason, None);
        if outcome.stopped {
            return pause(PauseReason::UserStopped);
        }
        if let Some(error) = outcome.error {
            return Decision::Pause(PauseReason::TurnError, Some(error_summary(&error)));
        }
        if outcome.denied {
            return pause(PauseReason::OwnerDenied);
        }
        if outcome.progressed {
            self.idle_rounds = 0;
        } else if !outcome.round_zero {
            self.idle_rounds += 1;
            if self.idle_rounds >= NO_PROGRESS_ROUNDS {
                return pause(PauseReason::NoProgress);
            }
        }
        let remaining = goal.remaining_requests();
        if remaining == 0 {
            return pause(PauseReason::RequestBudgetReached);
        }
        if goal.segment_rounds >= goal.max_rounds {
            return pause(PauseReason::MaxRoundsReached);
        }
        Decision::Continue {
            round: goal.segment_rounds + 1,
            cap: remaining.min(REQUESTS_PER_ROUND) as usize,
        }
    }
}

/// A round that used every request it was allowed ends at an ordinary round boundary.
pub fn is_round_limit(error: &str) -> bool {
    error.ends_with(crate::agent_loop::ROUND_LIMIT_ERROR)
}

/// One line of at most 500 characters; the caller scrubs credentials before handing it over.
fn error_summary(error: &str) -> String {
    error
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(ERROR_SUMMARY_CHARS)
        .collect()
}

fn is_read_only(name: &str) -> bool {
    READ_ONLY_TOOLS.contains(&crate::tool_results::canonical_tool_name(name))
}

/// A tool result counts as a success when it is the JSON a tool returned rather than an error
/// object or the plain-text note recorded for denied or interrupted calls.
fn succeeded(message: &NeutralMessage) -> bool {
    serde_json::from_str::<Value>(&message.text_content())
        .is_ok_and(|value| value.get("error").is_none())
}

/// Model requests made in the round and whether a tool that changes something succeeded.
pub fn summarize_round(task: &Task) -> (u32, bool) {
    let start = task
        .messages
        .iter()
        .rposition(|m| m.role == NeutralRole::User && m.text_content() == task.spec.prompt)
        .or_else(|| {
            task.messages
                .iter()
                .rposition(|m| m.role == NeutralRole::User)
        })
        .map_or(0, |index| index + 1);
    let mut requests = 0;
    let mut progressed = false;
    for message in &task.messages[start..] {
        match &message.role {
            NeutralRole::Assistant => requests += 1,
            NeutralRole::ToolResult {
                name: Some(name),
                is_error: false,
                ..
            } if name != UPDATE_GOAL && !is_read_only(name) && succeeded(message) => {
                progressed = true;
            }
            _ => {}
        }
    }
    (requests, progressed)
}

// ---------------------------------------------------------------------------------------------
// Storage

pub(crate) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_goals (
            id TEXT PRIMARY KEY CHECK(length(id) BETWEEN 1 AND 64),
            session_id TEXT NOT NULL,
            objective TEXT NOT NULL CHECK(length(objective) BETWEEN 1 AND 2000),
            status TEXT NOT NULL CHECK(status IN ('active','paused','completed','blocked','cancelled')),
            pause_reason TEXT,
            summary TEXT,
            max_rounds INTEGER NOT NULL CHECK(max_rounds BETWEEN 1 AND 30),
            max_requests INTEGER NOT NULL CHECK(max_requests > 0),
            segment_rounds INTEGER NOT NULL CHECK(segment_rounds >= 0),
            segment_requests INTEGER NOT NULL CHECK(segment_requests >= 0),
            total_rounds INTEGER NOT NULL CHECK(total_rounds >= 0),
            revision INTEGER NOT NULL CHECK(revision > 0),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS session_goals_open
            ON session_goals(session_id) WHERE status IN ('active','paused');
        CREATE INDEX IF NOT EXISTS session_goals_latest
            ON session_goals(session_id, created_at);",
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations(id, applied_at) VALUES (?1, ?2)",
        params![MIGRATION_ID, crate::domain::now()],
    )?;
    tx.pragma_update(None, "user_version", 21)?;
    Ok(())
}

const COLUMNS: &str = "id,session_id,objective,status,pause_reason,summary,max_rounds,max_requests,segment_rounds,segment_requests,total_rounds,revision,created_at,updated_at";

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Goal, String, Option<String>)> {
    Ok((
        Goal {
            id: row.get(0)?,
            session_id: Some(row.get(1)?),
            objective: row.get(2)?,
            status: GoalStatus::Active,
            pause_reason: None,
            summary: row.get(5)?,
            max_rounds: row.get(6)?,
            max_requests: row.get(7)?,
            segment_rounds: row.get(8)?,
            segment_requests: row.get(9)?,
            total_rounds: row.get(10)?,
            revision: row.get(11)?,
            created_at: row.get(12)?,
            updated_at: row.get(13)?,
        },
        row.get(3)?,
        row.get(4)?,
    ))
}

/// The session's most recent goal, finished or not.
pub fn latest(store: &Store, session_id: &str) -> Result<Option<Goal>> {
    let found = store
        .db
        .lock()
        .unwrap()
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM session_goals WHERE session_id=?1 ORDER BY created_at DESC, rowid DESC LIMIT 1"
            ),
            [session_id],
            row,
        )
        .optional()?;
    found
        .map(|(mut goal, status, reason)| {
            goal.status = GoalStatus::parse(&status)?;
            goal.pause_reason = reason.as_deref().map(PauseReason::parse).transpose()?;
            Ok(goal)
        })
        .transpose()
}

fn values(goal: &Goal) -> Result<[rusqlite::types::Value; 14]> {
    use rusqlite::types::Value as V;
    let text = |value: Option<&str>| value.map_or(V::Null, |v| V::Text(v.to_owned()));
    Ok([
        V::Text(goal.id.clone()),
        V::Text(goal.session_id.clone().context("目标尚未绑定会话")?),
        V::Text(goal.objective.clone()),
        V::Text(goal.status.as_str().into()),
        text(goal.pause_reason.map(PauseReason::as_str)),
        text(goal.summary.as_deref()),
        V::Integer(goal.max_rounds.into()),
        V::Integer(goal.max_requests.into()),
        V::Integer(goal.segment_rounds.into()),
        V::Integer(goal.segment_requests.into()),
        V::Integer(goal.total_rounds.into()),
        V::Integer(i64::try_from(goal.revision)?),
        V::Integer(i64::try_from(goal.created_at)?),
        V::Integer(i64::try_from(goal.updated_at)?),
    ])
}

/// Adds a new goal; a session holds at most one unfinished goal.
pub fn insert(store: &Store, goal: &Goal) -> Result<()> {
    let values = values(goal)?;
    let inserted = store.db.lock().unwrap().execute(
        &format!(
            "INSERT INTO session_goals({COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)"
        ),
        rusqlite::params_from_iter(values),
    );
    match inserted {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            bail!("当前会话已有未结束的目标；请先 /goal continue 或 /goal cancel")
        }
        Err(error) => Err(error.into()),
    }
}

/// Writes the goal's new state. The update only lands on the revision it was derived from,
/// so two writers cannot silently overwrite each other.
pub fn save(store: &Store, goal: &Goal) -> Result<()> {
    let values = values(goal)?;
    let updated = store.db.lock().unwrap().execute(
        "UPDATE session_goals SET status=?4,pause_reason=?5,summary=?6,max_rounds=?7,max_requests=?8,segment_rounds=?9,segment_requests=?10,total_rounds=?11,revision=?12,updated_at=?14
         WHERE id=?1 AND session_id=?2 AND objective=?3 AND created_at=?13 AND revision<?12",
        rusqlite::params_from_iter(values),
    )?;
    ensure!(
        updated == 1,
        "目标已被其他操作修改，请用 /goal 查看最新状态"
    );
    Ok(())
}

/// Adds the goal's state change to the session's event stream.
pub fn record_event(store: &Store, task_id: &str, event: &str, goal: &Goal) -> Result<()> {
    store.event(
        task_id,
        "unknown:goal",
        json!({"event": event, "goal": goal.snapshot()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goal() -> Goal {
        Goal::new(Some("s".into()), "ship the parser", Some(3)).unwrap()
    }

    #[test]
    fn new_goals_validate_objective_and_rounds() {
        assert!(Goal::new(None, "abc", None).is_err());
        assert!(Goal::new(None, &"x".repeat(2001), None).is_err());
        assert!(Goal::new(None, "ship it", Some(0)).is_err());
        assert!(Goal::new(None, "ship it", Some(31)).is_err());
        assert!(Goal::new(None, "a <system-reminder> b", None).is_err());
        let goal = Goal::new(None, "  ship it  ", None).unwrap();
        assert_eq!(goal.objective, "ship it");
        assert_eq!((goal.max_rounds, goal.max_requests), (8, 128));
        assert_eq!(goal.status, GoalStatus::Active);
    }

    #[test]
    fn reminders_carry_the_goal_and_are_recognised() {
        let goal = goal();
        let start = format!("fix it\n\n{}", start_reminder(&goal));
        assert_eq!(prompt_goal_id(&start), Some(goal.id.as_str()));
        assert_eq!(user_text(&start), "fix it");
        assert_eq!(continuation_label(&start), None);
        let next = continuation_reminder(&goal, 2);
        assert!(next.contains("round 2/3 · 128 model requests left"));
        assert!(next.contains("ship the parser"));
        assert_eq!(prompt_goal_id(&next), Some(goal.id.as_str()));
        assert_eq!(
            continuation_label(&next).as_deref(),
            Some("自动续跑 · 第 2/3 轮")
        );
        assert_eq!(prompt_goal_id("plain message"), None);
    }

    #[test]
    fn runner_follows_budget_progress_and_stop_rules() {
        let mut goal = goal();
        let mut runner = Runner::default();
        let zero = RoundOutcome {
            requests: 40,
            round_zero: true,
            ..Default::default()
        };
        assert_eq!(
            runner.after_round(&mut goal, zero),
            Decision::Continue { round: 1, cap: 64 }
        );
        assert_eq!(goal.segment_requests, 0, "round 0 is not charged");
        goal.start_round();
        let busy = RoundOutcome {
            requests: 100,
            progressed: true,
            ..Default::default()
        };
        assert_eq!(
            runner.after_round(&mut goal, busy),
            Decision::Continue { round: 2, cap: 28 }
        );
        goal.start_round();
        let idle = || RoundOutcome {
            requests: 1,
            ..Default::default()
        };
        assert!(matches!(
            runner.after_round(&mut goal, idle()),
            Decision::Continue { round: 3, .. }
        ));
        goal.start_round();
        assert_eq!(
            runner.after_round(&mut goal, idle()),
            Decision::Pause(PauseReason::MaxRoundsReached, None)
        );

        let mut goal = Goal::new(None, "ship it", Some(30)).unwrap();
        let mut runner = Runner::default();
        for _ in 0..2 {
            goal.start_round();
            assert!(matches!(
                runner.after_round(&mut goal, idle()),
                Decision::Continue { .. }
            ));
        }
        goal.start_round();
        assert_eq!(
            runner.after_round(&mut goal, idle()),
            Decision::Pause(PauseReason::NoProgress, None)
        );

        let mut goal = Goal::new(None, "ship it", Some(30)).unwrap();
        goal.start_round();
        let spent = RoundOutcome {
            requests: 128,
            progressed: true,
            ..Default::default()
        };
        assert_eq!(
            Runner::default().after_round(&mut goal, spent),
            Decision::Pause(PauseReason::RequestBudgetReached, None)
        );
        for (outcome, reason) in [
            (
                RoundOutcome {
                    stopped: true,
                    ..Default::default()
                },
                PauseReason::UserStopped,
            ),
            (
                RoundOutcome {
                    denied: true,
                    ..Default::default()
                },
                PauseReason::OwnerDenied,
            ),
        ] {
            assert_eq!(
                Runner::default()
                    .after_round(&mut Goal::new(None, "ship it", None).unwrap(), outcome),
                Decision::Pause(reason, None)
            );
        }
        let failed = RoundOutcome {
            error: Some(format!("upstream said\n {}", "x".repeat(600))),
            ..Default::default()
        };
        let Decision::Pause(PauseReason::TurnError, Some(summary)) =
            Runner::default().after_round(&mut Goal::new(None, "ship it", None).unwrap(), failed)
        else {
            panic!("turn errors pause the goal");
        };
        assert!(summary.chars().count() == 500 && !summary.contains('\n'));

        let mut done = goal.clone();
        done.finish(GoalStatus::Completed, Some("done".into()));
        let (requests, revision) = (done.segment_requests, done.revision);
        let last = RoundOutcome {
            requests: 3,
            ..Default::default()
        };
        assert_eq!(
            Runner::default().after_round(&mut done, last),
            Decision::Finished
        );
        assert_eq!(
            (done.segment_requests, done.revision),
            (requests + 3, revision + 1)
        );
    }

    #[test]
    fn transitions_respect_terminal_states_and_interruption() {
        let mut goal = goal();
        assert_eq!(
            goal.clone().displayed().pause_reason,
            Some(PauseReason::Interrupted)
        );
        goal.pause(PauseReason::UserStopped, None);
        goal.segment_requests = 50;
        goal.resume(Some(5)).unwrap();
        assert_eq!(
            (goal.status, goal.max_rounds, goal.segment_requests),
            (GoalStatus::Active, 5, 0)
        );
        assert!(goal.resume(Some(31)).is_err());
        goal.cancel().unwrap();
        assert!(goal.resume(None).is_err());
        assert!(goal.cancel().is_err());
        let revision = goal.revision;
        goal.pause(PauseReason::UserStopped, None);
        assert_eq!(
            (goal.status, goal.revision),
            (GoalStatus::Cancelled, revision)
        );
    }

    #[test]
    fn rounds_count_requests_and_only_successful_changes_as_progress() {
        let mut task = Task {
            id: "t".into(),
            run_id: "r".into(),
            spec: crate::domain::TaskSpec {
                name: "n".into(),
                role: "r".into(),
                route_id: "x".into(),
                prompt: "go".into(),
                depends_on: vec![],
                write_scopes: vec![],
                tools: true,
                allow_commands: false,
                max_rounds: 4,
            },
            route: crate::domain::Route {
                id: "x".into(),
                name: "x".into(),
                base_url: "http://127.0.0.1".into(),
                model: "m".into(),
                protocol: None,
                max_tokens: 16,
                parallel_limit: 1,
                key_env: None,
            },
            workspace: ".".into(),
            status: "completed".into(),
            output: String::new(),
            error: None,
            messages: vec![],
            usage: Value::Null,
            created_at: 0,
            updated_at: 0,
        };
        let assistant = || NeutralMessage::assistant_text("…");
        let result = |name: &str, content: &str| {
            NeutralMessage::tool_result("c", Some(name.to_owned()), content, false)
        };
        task.messages = vec![
            NeutralMessage::user_text("earlier"),
            assistant(),
            result("write", r#"{"path":"old"}"#),
            NeutralMessage::user_text("go"),
            assistant(),
            result("read", r#"{"content":"x"}"#),
            result("write", r#"{"error":"denied path"}"#),
            result("edit", "审批已拒绝，工具未执行。"),
            result("updateGoal", r#"{"status":"completed"}"#),
            assistant(),
        ];
        assert_eq!(summarize_round(&task), (2, false));
        task.messages
            .push(result("run_command", r#"{"output":"","exit_code":1}"#));
        assert_eq!(summarize_round(&task), (2, true));
    }
}
