//! The `bash` tool: bounded command execution through the platform shell (ADR-020).
use crate::domain::Task;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fmt,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(crate) struct CommandOutcomeUnknown;

impl fmt::Display for CommandOutcomeUnknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("命令执行结果未知；请检查工作区后创建新任务")
    }
}

impl std::error::Error for CommandOutcomeUnknown {}

const PAGE_MAX_LINES: usize = 2000;
const PAGE_MAX_BYTES: usize = 50 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TIMEOUT_SECONDS: u64 = 600;
/// ACT: the saved full output stops at 64 MiB so a runaway command cannot fill the disk.
const SPILL_MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellKind {
    Bash,
    Sh,
    #[cfg_attr(not(windows), allow(dead_code))]
    PowerShell,
}

struct Shell {
    program: PathBuf,
    kind: ShellKind,
}

/// D5: bash where available (Git Bash on Windows), otherwise sh or PowerShell. Resolved once
/// per process so the tool description and execution agree.
fn shell() -> Option<&'static Shell> {
    static SHELL: OnceLock<Option<Shell>> = OnceLock::new();
    SHELL.get_or_init(detect_shell).as_ref()
}

pub(crate) fn shell_name() -> &'static str {
    match shell().map(|s| s.kind) {
        Some(ShellKind::Bash) if cfg!(windows) => "Git Bash",
        Some(ShellKind::Bash) => "bash",
        Some(ShellKind::Sh) => "sh",
        Some(ShellKind::PowerShell) => "PowerShell",
        None => "the system shell",
    }
}

#[cfg(not(windows))]
fn detect_shell() -> Option<Shell> {
    let bash = ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.canonicalize().is_ok_and(|real| real.is_file()));
    if let Some(program) = bash {
        return Some(Shell {
            program,
            kind: ShellKind::Bash,
        });
    }
    let sh = PathBuf::from(if cfg!(target_os = "android") {
        "/system/bin/sh"
    } else {
        "/bin/sh"
    });
    // Keep argv[0] as sh when /bin/sh is a symlink to another shell.
    sh.canonicalize()
        .is_ok_and(|real| real.is_file())
        .then_some(Shell {
            program: sh,
            kind: ShellKind::Sh,
        })
}

#[cfg(windows)]
fn detect_shell() -> Option<Shell> {
    // Git for Windows ships git.exe in cmd\, bin\ or mingw64\bin\ and bash.exe in bin\.
    // System32\bash.exe is the WSL launcher and is deliberately never a candidate.
    let mut candidates = Vec::new();
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths).filter(|dir| dir.is_absolute()) {
            let git = dir.join("git.exe");
            if git.is_file() {
                candidates.extend(
                    git.ancestors()
                        .skip(2)
                        .take(3)
                        .map(|base| base.join(r"bin\bash.exe")),
                );
            }
        }
    }
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(var) {
            candidates.push(PathBuf::from(base).join(r"Git\bin\bash.exe"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join(r"Programs\Git\bin\bash.exe"));
    }
    // Launch by the plain path: Git's bash.exe derives its install root and PATH from it.
    if let Some(program) = candidates
        .into_iter()
        .find_map(|path| path.canonicalize().ok().filter(|real| real.is_file()))
    {
        return Some(Shell {
            program: crate::mcp::strip_verbatim_prefix(program),
            kind: ShellKind::Bash,
        });
    }
    resolve_powershell().map(|program| Shell {
        program: crate::mcp::strip_verbatim_prefix(program),
        kind: ShellKind::PowerShell,
    })
}

/// PowerShell for the `bash` fallback and for MCP servers configured as `pwsh`/`powershell`.
#[cfg(windows)]
pub(crate) fn resolve_powershell() -> Option<PathBuf> {
    let search_path = |binary: &str| -> Option<PathBuf> {
        let paths = std::env::var_os("PATH")?;
        std::env::split_paths(&paths)
            .filter(|dir| dir.is_absolute())
            .filter_map(|dir| dir.join(binary).canonicalize().ok())
            .find(|candidate| candidate.is_file())
    };
    if let Some(found) = search_path("pwsh.exe").or_else(|| search_path("powershell.exe")) {
        return Some(found);
    }
    let mut fallbacks = Vec::new();
    if let Some(sysroot) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        fallbacks
            .push(PathBuf::from(sysroot).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    }
    fallbacks.push(PathBuf::from(
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
    ));
    fallbacks
        .into_iter()
        .find_map(|path| path.canonicalize().ok().filter(|real| real.is_file()))
}

#[cfg(windows)]
fn shell_cwd(root: &Path) -> Result<PathBuf> {
    ensure!(root.to_str().is_some(), "命令工作区路径不是有效 UTF-8");
    let cwd = crate::mcp::strip_verbatim_prefix(root.to_path_buf());
    ensure!(cwd.is_absolute(), "命令工作区必须是绝对路径");
    ensure!(
        cwd.canonicalize().context("命令启动目录不可用")? == root,
        "命令启动目录与真实工作区不一致"
    );
    Ok(cwd)
}

#[cfg(not(windows))]
fn shell_cwd(root: &Path) -> Result<PathBuf> {
    Ok(root.to_path_buf())
}

/// Merged stdout/stderr. Everything stays in memory until the output outgrows one page; from
/// then on it is streamed to a temporary file and only a recent tail is kept.
#[derive(Default)]
struct MergedOutput {
    buffer: Vec<u8>,
    total: u64,
    newlines: u64,
    ends_with_newline: bool,
    clipped: bool,
    tail_cut: bool,
    spill: Option<(std::fs::File, PathBuf)>,
    spill_error: Option<String>,
}

/// ACT: a full output stays for a day so a later turn can still read it, and each new spill
/// removes this tool's older ones. Session-scoped cleanup can replace this sweep.
const SPILL_KEEP: Duration = Duration::from_secs(24 * 60 * 60);

fn sweep_old_spills(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("coda-bash-") && name.ends_with(".log")) {
            continue;
        }
        // DirEntry::metadata does not follow symlinks.
        let stale = entry
            .metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > SPILL_KEEP);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn open_spill() -> std::io::Result<(std::fs::File, PathBuf)> {
    let dir = std::env::temp_dir();
    sweep_old_spills(&dir);
    let path = dir.join(format!("coda-bash-{}.log", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok((options.open(&path)?, path))
}

impl MergedOutput {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let before = self.total;
        self.total += chunk.len() as u64;
        self.newlines += chunk.iter().filter(|b| **b == b'\n').count() as u64;
        self.ends_with_newline = chunk.ends_with(b"\n");
        self.buffer.extend_from_slice(chunk);
        if !self.clipped {
            if self.buffer.len() <= PAGE_MAX_BYTES && self.newlines <= PAGE_MAX_LINES as u64 {
                return;
            }
            self.clipped = true;
            match open_spill() {
                Ok(mut spill) => match spill.0.write_all(&self.buffer) {
                    Ok(()) => self.spill = Some(spill),
                    Err(error) => self.spill_error = Some(error.to_string()),
                },
                Err(error) => self.spill_error = Some(error.to_string()),
            }
        } else if let Some((file, _)) = &mut self.spill
            && before < SPILL_MAX_BYTES
        {
            let room = usize::try_from(SPILL_MAX_BYTES - before).unwrap_or(usize::MAX);
            if let Err(error) = file.write_all(&chunk[..chunk.len().min(room)]) {
                self.spill = None;
                self.spill_error = Some(error.to_string());
            }
        }
        if self.buffer.len() > 4 * PAGE_MAX_BYTES {
            self.buffer.drain(..self.buffer.len() - 2 * PAGE_MAX_BYTES);
            self.tail_cut = true;
        }
    }

    /// The text shown to the model and, when clipped, a note pointing at the full output.
    fn render(&self) -> (String, Option<String>) {
        let text = String::from_utf8_lossy(&self.buffer);
        if !self.clipped {
            return (text.into_owned(), None);
        }
        let mut body: &str = &text;
        if self.tail_cut {
            body = body.split_once('\n').map_or(body, |(_, rest)| rest);
        }
        let body = body.strip_suffix('\n').unwrap_or(body);
        let (mut start, mut kept) = (body.len(), 0usize);
        for line in body.rsplit('\n') {
            if kept == PAGE_MAX_LINES {
                break;
            }
            let cost = line.len() + usize::from(kept > 0);
            if body.len() - start + cost > PAGE_MAX_BYTES {
                if kept == 0 {
                    let mut cut = line.len() - PAGE_MAX_BYTES;
                    while !line.is_char_boundary(cut) {
                        cut += 1;
                    }
                    start = body.len() - (line.len() - cut);
                    kept = 1;
                }
                break;
            }
            start -= cost;
            kept += 1;
        }
        let lines = self.newlines + u64::from(!self.ends_with_newline);
        let saved = match (&self.spill, &self.spill_error) {
            (Some((_, path)), None) if self.total > SPILL_MAX_BYTES => {
                format!("前 64 MiB 已保存到 {}", path.display())
            }
            (Some((_, path)), None) => format!("完整输出：{}", path.display()),
            (_, Some(error)) => format!("完整输出未能保存：{error}"),
            (None, None) => "完整输出未保存".into(),
        };
        let note = format!(
            "[输出共 {lines} 行、{} 字节，只显示最后 {kept} 行。{saved}]",
            self.total
        );
        (body[start..].to_owned(), Some(note))
    }
}

pub(crate) async fn execute(task: &Task, args: &Value) -> Result<Value> {
    use crate::process_lifetime::{CompletionReason, Outcome, OverflowPolicy, ProcessSpec};

    ensure!(task.spec.allow_commands, "当前任务未授权运行命令");
    let command = args["command"].as_str().context("缺少 command")?;
    ensure!(command.len() <= 8192, "命令过长");
    let timeout = match args.get("timeout").filter(|v| !v.is_null()) {
        None => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|s| (1..=MAX_TIMEOUT_SECONDS).contains(s))
                .context("timeout 必须是 1–600 之间的整数秒")?,
        ),
    };

    let root = std::fs::canonicalize(&task.workspace).context("命令工作区不可用")?;
    let shell = shell().context("找不到可用的 shell（bash、sh 或 PowerShell）")?;
    ensure!(
        !shell
            .program
            .canonicalize()
            .is_ok_and(|real| real.starts_with(&root)),
        "拒绝运行工作区内的 shell 程序"
    );
    let mcp_credentials = crate::mcp::bearer_env_names();
    let pool_credentials = crate::key_pool_config::credential_env_names()?;
    let environment = std::env::vars_os()
        .filter(|(name, _)| {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            !upper.contains("KEY")
                && !upper.contains("TOKEN")
                && !upper.contains("SECRET")
                && !mcp_credentials.contains(&upper)
                && !pool_credentials.contains(&upper)
        })
        .collect();

    let started = Instant::now();
    let limit_seconds = timeout.unwrap_or(MAX_TIMEOUT_SECONDS);
    let output = Arc::new(Mutex::new(MergedOutput::default()));
    let sink = output.clone();
    let mut spec = ProcessSpec::new(
        shell.program.clone(),
        shell_cwd(&root)?,
        environment,
        (0, 0),
        OverflowPolicy::TruncateAndDrain,
        started + Duration::from_secs(limit_seconds),
        Duration::from_secs(5),
    );
    spec.idle_timeout = timeout.is_none().then_some(IDLE_TIMEOUT);
    spec.on_output = Some(Arc::new(move |chunk: &[u8]| {
        sink.lock().unwrap_or_else(|e| e.into_inner()).push(chunk);
    }));
    spec.args = match shell.kind {
        ShellKind::PowerShell => vec!["-NoProfile", "-NonInteractive", "-Command", command],
        ShellKind::Bash | ShellKind::Sh => vec!["-c", command],
    }
    .into_iter()
    .map(Into::into)
    .collect();

    let outcome = if crate::execution_authority::current().is_some() {
        crate::execution_authority::run_process(spec).await?
    } else {
        crate::process_lifetime::run_direct(spec).await
    };
    let wall_time = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;

    let result = match outcome {
        Outcome::NotStarted { stage, os_error } => {
            bail!("无法启动 {} ({stage}, {os_error:?})", shell_name())
        }
        Outcome::Unknown => return Err(CommandOutcomeUnknown.into()),
        Outcome::Settled(result) => result,
    };
    let stopped = match result.reason {
        CompletionReason::Exited => None,
        CompletionReason::Deadline => Some(format!("命令运行满 {limit_seconds} 秒，已结束进程树")),
        CompletionReason::Idle => Some(format!(
            "命令连续 {} 秒没有输出，已结束进程树",
            IDLE_TIMEOUT.as_secs()
        )),
        CompletionReason::Cancelled => bail!("命令已取消；进程树与输出收集已结束"),
        CompletionReason::OutputLimit => bail!("命令输出超过限制；进程树与输出收集已结束"),
    };
    let captured = std::mem::take(&mut *output.lock().unwrap_or_else(|e| e.into_inner()));
    let (mut text, note) = captured.render();
    for line in note.iter().chain(&stopped) {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
    }
    let mut value = json!({
        "output": text,
        "exit_code": if stopped.is_some() { Value::Null } else { json!(result.exit_code as i32) },
        "wall_time_seconds": wall_time,
    });
    if captured.clipped {
        value["truncated"] = json!(true);
        if let (Some((_, path)), None) = (&captured.spill, &captured.spill_error) {
            value["full_output_path"] = json!(path);
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Route, TaskSpec};

    fn sample_task(workspace: &Path) -> Task {
        Task {
            id: "cmd-test".into(),
            run_id: "run-test".into(),
            spec: TaskSpec {
                name: "coder".into(),
                role: "coder".into(),
                route_id: "r1".into(),
                prompt: "test".into(),
                depends_on: vec![],
                write_scopes: vec![],
                tools: true,
                allow_commands: true,
                max_rounds: 2,
            },
            route: Route {
                id: "r1".into(),
                name: "r1".into(),
                base_url: "https://example.invalid/v1".into(),
                model: "mock".into(),
                protocol: None,
                max_tokens: 128,
                parallel_limit: 1,
                key_env: None,
            },
            workspace: workspace.to_string_lossy().into_owned(),
            status: "running".into(),
            output: String::new(),
            error: None,
            messages: vec![],
            usage: Value::Null,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn command(posix: &str, powershell: &str) -> String {
        if shell().unwrap().kind == ShellKind::PowerShell {
            powershell.into()
        } else {
            posix.into()
        }
    }

    #[tokio::test]
    async fn bash_merges_streams_and_reports_exit_code_and_wall_time() {
        let dir = tempfile::tempdir().unwrap();
        let task = sample_task(&dir.path().canonicalize().unwrap());
        let command = command(
            "printf 'out-1\\n'; printf 'err-2\\n' >&2; exit 3",
            "Write-Output 'out-1'; [Console]::Error.WriteLine('err-2'); exit 3",
        );
        let out = execute(&task, &json!({ "command": command }))
            .await
            .unwrap();
        assert_eq!(out["exit_code"], 3);
        let text = out["output"].as_str().unwrap();
        assert!(text.contains("out-1") && text.contains("err-2"), "{text}");
        assert!(out["wall_time_seconds"].as_f64().unwrap() >= 0.0);
        assert!(out.get("truncated").is_none() && out.get("full_output_path").is_none());
    }

    #[tokio::test]
    async fn bash_timeout_stops_the_tree_and_keeps_output() {
        let dir = tempfile::tempdir().unwrap();
        let task = sample_task(&dir.path().canonicalize().unwrap());
        let command = command(
            "printf 'begin\\n'; sleep 30",
            "Write-Output 'begin'; Start-Sleep 30",
        );
        let started = Instant::now();
        let out = execute(&task, &json!({ "command": command, "timeout": 1 }))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(15));
        assert!(out["exit_code"].is_null());
        let text = out["output"].as_str().unwrap();
        assert!(text.contains("begin") && text.contains("满 1 秒"), "{text}");
        for bad in [json!(0), json!(601), json!("5")] {
            let error = execute(&task, &json!({ "command": "exit 0", "timeout": bad }))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("timeout"));
        }
    }

    #[test]
    fn long_output_keeps_the_last_2000_lines_and_saves_everything() {
        let mut output = MergedOutput::default();
        for i in 1..=5000 {
            output.push(format!("line {i}\n").as_bytes());
        }
        let (text, note) = output.render();
        assert!(text.starts_with("line 3001\n") && text.ends_with("line 5000"));
        assert_eq!(text.lines().count(), PAGE_MAX_LINES);
        let (_, path) = output.spill.as_ref().unwrap();
        let saved = std::fs::read_to_string(path).unwrap();
        assert_eq!(saved.lines().count(), 5000);
        assert!(note.unwrap().contains(&path.display().to_string()));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn one_huge_line_shows_its_last_50_kb() {
        let mut output = MergedOutput::default();
        output.push(&vec![b'a'; 300 * 1024]);
        output.push(b"END");
        let (text, note) = output.render();
        assert_eq!(text.len(), PAGE_MAX_BYTES);
        assert!(text.ends_with("aEND") && note.is_some());
        let (_, path) = output.spill.as_ref().unwrap();
        assert_eq!(std::fs::metadata(path).unwrap().len(), 300 * 1024 + 3);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sweep_removes_only_this_tools_stale_spills() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - SPILL_KEEP - Duration::from_secs(60);
        for name in ["coda-bash-old.log", "coda-bash-new.log", "other-old.log"] {
            let file = std::fs::File::create(dir.path().join(name)).unwrap();
            if name.contains("old") {
                file.set_modified(old).unwrap();
            }
        }
        sweep_old_spills(dir.path());
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["coda-bash-new.log", "other-old.log"]);
    }

    #[test]
    fn short_output_is_returned_whole() {
        let mut output = MergedOutput::default();
        output.push(b"one\ntwo\n");
        assert_eq!(output.render(), ("one\ntwo\n".to_owned(), None));
        assert!(output.spill.is_none());
    }
}
