//! `/goal`: set, view, continue, stop and cancel the session goal, and run its segments.

use super::{ActiveChatSession, AutoApproval, Failure, TurnPrompt, execute_turn_and_stream};
use coda::approval::ApprovalStatus;
use coda::domain::{Project, Route, SessionId, Task};
use coda::engine::Engine;
use coda::goal::{self, Decision, Goal, GoalStatus, RoundOutcome, Runner, SegmentGuard};
use serde_json::json;
use std::sync::Arc;

const USAGE: &str = "用法：/goal <目标> [--rounds N] | /goal | /goal continue [--rounds N] | /goal stop | /goal cancel";

fn failure(error: impl std::fmt::Display) -> Failure {
    Failure::custom("goal_error", error.to_string())
}

/// Splits `--rounds N` off the arguments.
fn split_rounds(args: &str) -> Result<(String, Option<u32>), Failure> {
    let mut words: Vec<&str> = args.split_whitespace().collect();
    let Some(at) = words.iter().position(|word| *word == "--rounds") else {
        return Ok((words.join(" "), None));
    };
    let rounds = words
        .get(at + 1)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| failure(USAGE))?;
    words.drain(at..at + 2);
    Ok((words.join(" "), Some(rounds)))
}

fn latest(engine: &Engine, session: Option<&ActiveChatSession>) -> Result<Option<Goal>, Failure> {
    let Some(active) = session else {
        return Ok(None);
    };
    Ok(goal::latest(&engine.store, &active.session_id.0)
        .map_err(failure)?
        .map(Goal::displayed))
}

fn status_label(goal: &Goal) -> String {
    match (goal.status, goal.pause_reason) {
        (GoalStatus::Paused, Some(reason)) => format!("已暂停 · {}", reason.label()),
        (GoalStatus::Active, _) => "推进中".into(),
        (GoalStatus::Paused, None) => "已暂停".into(),
        (GoalStatus::Completed, _) => "已完成".into(),
        (GoalStatus::Blocked, _) => "受阻".into(),
        (GoalStatus::Cancelled, _) => "已取消".into(),
    }
}

fn show(goal: &Goal, json_output: bool) {
    if json_output {
        println!("{}", json!({"goal": goal.snapshot()}));
        return;
    }
    println!("\x1b[1m会话目标\x1b[0m [{}]", status_label(goal));
    println!("  目标：{}", goal.objective);
    println!(
        "  本段 {}/{} 轮 · 已用 {}/{} 次模型请求 · 累计 {} 轮",
        goal.segment_rounds,
        goal.max_rounds,
        goal.segment_requests,
        goal.max_requests,
        goal.total_rounds
    );
    if let Some(summary) = &goal.summary {
        println!("  结论：{summary}");
    }
    if !goal.status.is_terminal() {
        println!("\x1b[90m  /goal continue 继续 · /goal cancel 取消\x1b[0m");
    }
}

/// Stores a state change and adds it to the event stream of the goal's latest turn.
fn save_change(engine: &Engine, event: &str, goal: &Goal) -> Result<(), Failure> {
    goal::save(&engine.store, goal).map_err(failure)?;
    let session = SessionId(
        goal.session_id
            .clone()
            .ok_or_else(|| failure("目标尚未保存"))?,
    );
    let turn = engine
        .store
        .turns_for_session(&session)
        .map_err(failure)?
        .pop();
    let task = match turn {
        Some(turn) => engine.store.turn_tasks(&turn.id).map_err(failure)?.pop(),
        None => None,
    }
    .ok_or_else(|| failure("目标所在的会话还没有回合"))?;
    goal::record_event(&engine.store, &task.legacy_task_id, event, goal).map_err(failure)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn slash(
    engine: &Arc<Engine>,
    project: &Project,
    route: &Route,
    session_state: &mut Option<ActiveChatSession>,
    auto_approve: &mut AutoApproval,
    json_output: bool,
    args: &str,
) -> Result<(), Failure> {
    let (command, rest) = args
        .split_once(char::is_whitespace)
        .map_or((args, ""), |(command, rest)| (command, rest.trim()));
    match command {
        "" => {
            match latest(engine, session_state.as_ref())? {
                Some(goal) => show(&goal, json_output),
                None => println!("当前会话没有目标。用 /goal <目标> [--rounds N] 设定。"),
            }
            Ok(())
        }
        // A subcommand word followed by anything else starts an objective, e.g.
        // `/goal stop the memory leak`.
        "stop" | "cancel" if rest.is_empty() => {
            let Some(mut goal) = latest(engine, session_state.as_ref())? else {
                return Err(failure("当前会话没有目标"));
            };
            if command == "cancel" {
                goal.cancel().map_err(failure)?;
                save_change(engine, "cancelled", &goal)?;
                println!("已取消会话目标。");
            } else if goal.status.is_terminal() {
                return Err(failure("目标已结束"));
            } else if goal.pause_reason == Some(goal::PauseReason::UserStopped) {
                println!("目标已暂停。");
            } else {
                // Ctrl+C stops a running segment; between segments this settles one that a
                // previous process left unfinished.
                goal.pause(goal::PauseReason::UserStopped, None);
                save_change(engine, "paused", &goal)?;
                println!("目标已暂停；/goal continue 继续。");
            }
            Ok(())
        }
        "continue" if rest.is_empty() || rest.starts_with("--rounds") => {
            let (extra, rounds) = split_rounds(rest)?;
            if !extra.is_empty() {
                return Err(failure(USAGE));
            }
            let Some(mut goal) = latest(engine, session_state.as_ref())? else {
                return Err(failure("当前会话没有目标"));
            };
            goal.resume(rounds).map_err(failure)?;
            save_change(engine, "resumed", &goal)?;
            run_segment(
                engine,
                project,
                route,
                session_state,
                auto_approve,
                json_output,
                goal,
                false,
            )
            .await
        }
        _ => {
            let (objective, rounds) = split_rounds(args)?;
            if let Some(goal) = latest(engine, session_state.as_ref())?
                && !goal.status.is_terminal()
            {
                return Err(failure(
                    "当前会话已有未结束的目标；先 /goal continue 继续或 /goal cancel 取消",
                ));
            }
            let session_id = session_state.as_ref().map(|s| s.session_id.0.clone());
            let goal = Goal::new(session_id, &objective, rounds).map_err(failure)?;
            run_segment(
                engine,
                project,
                route,
                session_state,
                auto_approve,
                json_output,
                goal,
                true,
            )
            .await
        }
    }
}

fn scrub(engine: &Engine, text: String) -> String {
    engine.scrub_transcript(&text).unwrap_or(text)
}

/// What one round amounted to. A round that used every request it was allowed ends at an
/// ordinary round boundary, not with an error.
fn outcome(engine: &Engine, round: Result<Task, Failure>, round_zero: bool) -> RoundOutcome {
    let task = match round {
        Ok(task) => task,
        Err(error) => {
            return RoundOutcome {
                error: Some(scrub(engine, error.message)),
                round_zero,
                ..Default::default()
            };
        }
    };
    let (requests, progressed) = goal::summarize_round(&task);
    let denied = engine
        .store
        .approvals_for_task(&task.id)
        .is_ok_and(|records| records.iter().any(|r| r.status == ApprovalStatus::Denied));
    let error = match task.status.as_str() {
        "completed" | "cancelled" => None,
        _ => task
            .error
            .clone()
            .filter(|error| !goal::is_round_limit(error))
            .map(|error| scrub(engine, error)),
    };
    RoundOutcome {
        requests,
        progressed,
        error,
        denied,
        stopped: task.status == "cancelled",
        round_zero,
    }
}

fn announce(goal: &Goal, json_output: bool) {
    if json_output {
        println!("{}", json!({"goal": goal.snapshot()}));
        return;
    }
    let summary = goal.summary.as_deref().unwrap_or_default();
    match goal.status {
        GoalStatus::Completed => eprintln!("\x1b[32m✓ 目标已完成\x1b[0m {summary}"),
        GoalStatus::Blocked => eprintln!("\x1b[31m✗ 目标受阻\x1b[0m {summary}"),
        _ => eprintln!(
            "\x1b[33m⏸ 目标已暂停（{}）\x1b[0m{}{summary}\n\x1b[90m  /goal continue 继续 · /goal 查看 · /goal cancel 取消\x1b[0m",
            goal.pause_reason.map_or("", |reason| reason.label()),
            if summary.is_empty() { "" } else { " " },
        ),
    }
}

/// Runs one segment: an optional round 0 (the user's own objective message), then automatic
/// continuation rounds until the goal ends or a pause rule fires.
#[allow(clippy::too_many_arguments)]
async fn run_segment(
    engine: &Arc<Engine>,
    project: &Project,
    route: &Route,
    session_state: &mut Option<ActiveChatSession>,
    auto_approve: &mut AutoApproval,
    json_output: bool,
    goal: Goal,
    round_zero: bool,
) -> Result<(), Failure> {
    let run_id = session_state.as_ref().map(|s| s.run_id.clone());
    let guard = SegmentGuard::open(goal, run_id, !round_zero).map_err(failure)?;
    let mut runner = Runner::default();
    let mut next = if round_zero {
        None
    } else {
        let mut segment = guard.lock();
        let cap = segment.goal.remaining_requests().min(64) as usize;
        segment.goal.start_round();
        segment.round_cap = Some(cap);
        goal::save(&engine.store, &segment.goal).map_err(failure)?;
        Some(1)
    };
    loop {
        let (objective, reminder) = {
            let segment = guard.lock();
            let goal = &segment.goal;
            match next {
                None => (goal.objective.clone(), goal::start_reminder(goal)),
                Some(round) => {
                    if !json_output {
                        eprintln!(
                            "\x1b[36m◎ 目标推进中 · 第 {round}/{} 轮\x1b[0m \x1b[90m（本段剩余 {} 次模型请求，Ctrl+C 暂停）\x1b[0m",
                            goal.max_rounds,
                            goal.remaining_requests()
                        );
                    }
                    (String::new(), goal::continuation_reminder(goal, round))
                }
            }
        };
        let prompt = TurnPrompt {
            question: &objective,
            piped: None,
            reminder: Some(&reminder),
        };
        let round = execute_turn_and_stream(
            engine,
            project,
            route,
            session_state,
            prompt,
            auto_approve,
            json_output,
        )
        .await;
        if let Ok(task) = &round
            && task.status != "completed"
            && let Some(error) = &task.error
            && !goal::is_round_limit(error)
            && !json_output
        {
            eprintln!("\x1b[31m[{}] {}\x1b[0m", task.status, error);
        }
        let mut outcome = outcome(engine, round, next.is_none());
        let mut segment = guard.lock();
        if !segment.persisted {
            // The first round never reached the model, so there is no goal to keep.
            let reason = match outcome.error {
                Some(error) => error,
                None if outcome.stopped => "已手动停止".into(),
                None => "回合没有请求模型".into(),
            };
            return Err(failure(format!("目标未能开始：{reason}")));
        }
        let same_session = session_state
            .as_ref()
            .is_some_and(|s| segment.goal.session_id.as_deref() == Some(s.session_id.0.as_str()));
        if !same_session {
            // The turn fell back to a new session; the goal stays with the one it belongs to.
            outcome.error = Some("原会话无法继续，已切到新会话".into());
        }
        match runner.after_round(&mut segment.goal, outcome) {
            Decision::Continue { round, cap } => {
                segment.goal.start_round();
                segment.round_cap = Some(cap);
                goal::save(&engine.store, &segment.goal).map_err(failure)?;
                next = Some(round);
            }
            Decision::Finished => {
                goal::save(&engine.store, &segment.goal).map_err(failure)?;
                announce(&segment.goal, json_output);
                return Ok(());
            }
            Decision::Pause(reason, summary) => {
                segment.goal.pause(reason, summary);
                save_change(engine, "paused", &segment.goal)?;
                announce(&segment.goal, json_output);
                return Ok(());
            }
        }
    }
}
