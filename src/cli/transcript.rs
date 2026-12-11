use anyhow::{Context, Result, ensure};
use coda::{
    domain::{SessionId, Task},
    engine::Engine,
    messages::NeutralRole,
};
use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

fn turn_messages(task: &Task, first: bool) -> &[coda::messages::NeutralMessage] {
    if first {
        return &task.messages;
    }
    let start = task
        .messages
        .iter()
        .rposition(|m| m.role == NeutralRole::User && m.text_content() == task.spec.prompt)
        .or_else(|| {
            task.messages
                .iter()
                .rposition(|m| m.role == NeutralRole::User)
        })
        .unwrap_or(task.messages.len());
    &task.messages[start..]
}

fn tasks(engine: &Engine, id: &SessionId) -> Result<Vec<Task>> {
    let mut tasks = Vec::new();
    for turn in engine.store.turns_for_session(id)? {
        for item in engine.store.turn_tasks(&turn.id)? {
            tasks.push(engine.store.task(&item.legacy_task_id)?);
        }
    }
    Ok(tasks)
}

pub(super) fn copy(engine: &Engine, id: &SessionId, n: usize) -> Result<()> {
    ensure!(n > 0, "用法 /copy [从 1 开始的回答序号]");
    let turns = tasks(engine, id)?;
    let mut replies = Vec::new();
    for (i, task) in turns.iter().enumerate() {
        let mut reply = String::new();
        for message in turn_messages(task, i == 0) {
            if message.role == NeutralRole::User && !reply.is_empty() {
                replies.push(std::mem::take(&mut reply));
            }
            if message.role == NeutralRole::Assistant {
                let text = message.text_content();
                if !text.is_empty() {
                    if !reply.is_empty() {
                        reply.push('\n');
                    }
                    reply.push_str(&text);
                }
            }
        }
        if reply.is_empty() && !task.output.is_empty() {
            reply.clone_from(&task.output);
        }
        if !reply.is_empty() {
            replies.push(reply);
        }
    }
    let index = replies
        .len()
        .checked_sub(n)
        .context("没有对应序号的助手回复")?;
    super::clipboard::copy(&replies[index])?;
    Ok(())
}

pub(super) fn export(
    engine: &Engine,
    id: &SessionId,
    root: &Path,
    argument: &str,
) -> Result<PathBuf> {
    let session = engine.store.session(id)?;
    let path = if argument.is_empty() {
        root.join(format!(
            "coda-session-{}.md",
            id.0.chars().take(8).collect::<String>()
        ))
    } else {
        root.join(argument)
    };
    if let Ok(meta) = fs::symlink_metadata(&path) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(meta.file_attributes() & 0x400 == 0, "导出目标是重解析点");
        }
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "导出目标必须是普通文件"
        );
    }
    let mut md = format!(
        "# {}\n\n会话 {}  \n工作区 {}  \n创建时间 {}（Unix 秒）\n",
        session.title,
        id.0,
        root.display(),
        session.created_at
    );
    let turns = tasks(engine, id)?;
    for (index, task) in turns.iter().enumerate() {
        writeln!(
            md,
            "\n## 回合 {}\n\n模型 {}，状态 {}\n",
            index + 1,
            task.route.model,
            task.status
        )?;
        let messages = turn_messages(task, index == 0);
        let mut assistant_visible = false;
        for message in messages {
            let text = message.text_content();
            match &message.role {
                NeutralRole::User => match coda::goal::continuation_label(&text) {
                    Some(label) => writeln!(md, "### {label}\n")?,
                    None => writeln!(md, "### 用户\n\n{}\n", coda::goal::user_text(&text))?,
                },
                NeutralRole::Assistant => {
                    if !text.is_empty() {
                        writeln!(md, "### 助手\n\n{text}\n")?;
                        assistant_visible = true;
                    }
                    for call in message.tool_calls() {
                        writeln!(md, "- 调用工具 {}", call.name)?;
                    }
                }
                NeutralRole::ToolResult { name, is_error, .. } => writeln!(
                    md,
                    "- 工具 {} 返回{}",
                    name.as_deref().unwrap_or(""),
                    if *is_error { "错误" } else { "结果" }
                )?,
                _ => {}
            }
        }
        if !assistant_visible && !task.output.is_empty() {
            writeln!(md, "\n### 助手\n\n{}", task.output)?;
        }
    }
    let md = engine.scrub_transcript(&md)?;
    let parent = path.parent().context("无效的导出路径")?;
    let tmp = parent.join(format!(".coda-export-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    // Rename a complete sibling into place, so a replaced target cannot redirect a write.
    let result = (|| -> std::io::Result<()> {
        file.write_all(md.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    Ok(path)
}
