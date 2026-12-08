use coda::domain::{Project, Route, Task, TaskSpec};
use coda::engine::{Engine, build_system_prompt_async, compact_neutral_messages};
use coda::kernel_embedded::projection::{estimate_context_tokens, estimate_message_tokens};
use coda::messages::{ContentBlock, NeutralMessage, NeutralRole};
use serde_json::{Value, json};
use std::path::Path;

fn window(model: &str) -> (u64, &'static str) {
    let model = model.to_ascii_lowercase();
    let known = if model.starts_with("gpt-4.1") {
        Some(1_047_576)
    } else if model.starts_with("gpt-4o") {
        Some(128_000)
    } else if model.starts_with("gpt-5.2") {
        Some(400_000)
    } else if model.starts_with("claude-sonnet-4-") || model.starts_with("claude-3-") {
        Some(200_000)
    } else if model.starts_with("gemini-2.5-") {
        Some(1_048_576)
    } else {
        None
    };
    known.map_or((128_000, "fallback estimate"), |v| {
        (v, "model-family estimate")
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn describe(
    engine: &Engine,
    project: &Project,
    route: &Route,
    previous: Option<&Task>,
    role: &str,
    scopes: &[String],
    allow_commands: bool,
) -> anyhow::Result<Value> {
    let spec = TaskSpec {
        name: previous.map_or("coder", |t| &t.spec.name).into(),
        role: role.into(),
        route_id: route.id.clone(),
        prompt: String::new(),
        depends_on: vec![],
        write_scopes: scopes.to_vec(),
        tools: previous.is_none_or(|t| t.spec.tools),
        allow_commands,
        max_rounds: 1,
    };
    let system = build_system_prompt_async(&spec, &project.root_path).await?;
    let mut messages = if let Some(task) = previous {
        let ctx = engine.store.run_context(&task.run_id)?;
        engine
            .store
            .chat_continuation_prefix(&ctx.session.id, task)?
    } else {
        Vec::new()
    };
    if messages
        .first()
        .is_some_and(|m| m.role == NeutralRole::System)
    {
        messages[0] = NeutralMessage::system(&system);
    } else {
        messages.insert(0, NeutralMessage::system(&system));
    }
    let projected = compact_neutral_messages(&messages);
    let parts = system
        .split_once("\n## Project Instructions\n")
        .and_then(|(_, text)| {
            text.rsplit_once("\n## Engineering Methodology\n")
                .map(|(instructions, _)| instructions)
        });
    let mut instructions = Vec::new();
    if let Some(parts) = parts {
        for name in ["AGENTS.md", "CLAUDE.md"] {
            if parts.lines().any(|s| s == format!("### \x60{name}\x60")) {
                let bytes =
                    std::fs::symlink_metadata(Path::new(&project.root_path).join(name))?.len();
                instructions.push(
                    json!({"file":name,"file_bytes":bytes,"included_bytes_max":bytes.min(16384)}),
                );
            }
        }
    }
    let project_tokens = parts.map_or(0, |text| text.chars().count().div_ceil(4) as u64);
    let mut sys = 0u64;
    let mut discussion = 0u64;
    let mut calls = 0u64;
    for msg in &projected {
        let total = estimate_message_tokens(msg);
        match msg.role {
            NeutralRole::System => sys += total,
            NeutralRole::ToolResult { .. } => calls += total,
            _ => {
                let only_calls = NeutralMessage {
                    role: msg.role.clone(),
                    content: msg
                        .content
                        .iter()
                        .filter(|b| matches!(b, ContentBlock::ToolCall(_)))
                        .cloned()
                        .collect(),
                };
                let tools = estimate_message_tokens(&only_calls);
                calls += tools;
                discussion += total.saturating_sub(tools);
            }
        }
    }
    let task = Task {
        id: previous.map_or("", |t| &t.id).into(),
        run_id: previous.map_or("", |t| &t.run_id).into(),
        spec,
        route: route.clone(),
        workspace: project.root_path.clone(),
        status: String::new(),
        output: String::new(),
        error: None,
        messages: Vec::new(),
        usage: Value::Null,
        created_at: 0,
        updated_at: 0,
    };
    let builtin = estimate_context_tokens(&[], &engine.context_builtin_tools(&task)?);
    let sample = if previous.is_some() {
        engine.store.last_context_sample(&task.run_id)?
    } else {
        None
    };
    let mcp_allowed = allow_commands
        && engine
            .plugin_status("builtin.shell")
            .is_ok_and(|s| s.desired.enabled && s.runtime.admission_open);
    let mcp = if mcp_allowed {
        sample
            .as_ref()
            .and_then(|v| v["mcp_schema_tokens_est"].as_u64())
    } else {
        Some(0)
    };
    let last_input = sample.as_ref().and_then(|v| v["prompt_tokens"].as_u64());
    let (limit, source) = window(&route.model);
    let used = sys + discussion + calls + builtin + mcp.unwrap_or(0);
    Ok(
        json!({"model":route.model,"window_tokens_est":limit,"window_source":source,"max_output_tokens":route.max_tokens,
        "used_tokens_est":used,"remaining_tokens_est":limit.saturating_sub(used),
        "remaining_percent_est":100*limit.saturating_sub(used)/limit,"last_measured_prompt_tokens":last_input,
        "components_est":{"system_workspace":sys.saturating_sub(project_tokens),"project_instructions":project_tokens,
            "builtin_tools":builtin,"mcp_tools_last_observed":mcp,"conversation_and_thinking":discussion,"tool_calls_and_results":calls},
        "instruction_files":instructions}),
    )
}

pub(super) fn print(stats: &Value, json_output: bool) {
    if json_output {
        println!("{stats}");
        return;
    }
    let percent = stats["remaining_percent_est"]
        .as_u64()
        .unwrap_or_default()
        .min(100);
    let filled = (100 - percent).div_ceil(5) as usize;
    println!(
        "Context (est.) [{}{}] {} used / {} window; {}% remaining ({}).",
        "#".repeat(filled),
        "-".repeat(20 - filled),
        stats["used_tokens_est"],
        stats["window_tokens_est"],
        percent,
        stats["window_source"].as_str().unwrap_or("")
    );
    println!(
        "Model {} | max output {} | last measured prompt tokens: {}",
        stats["model"], stats["max_output_tokens"], stats["last_measured_prompt_tokens"]
    );
    println!("Estimated tokens by source: {}", stats["components_est"]);
    println!("Project instructions: {}", stats["instruction_files"]);
    if stats["components_est"]["mcp_tools_last_observed"].is_null() {
        println!("MCP schemas have not been observed; their size is excluded from this estimate.");
    }
}
