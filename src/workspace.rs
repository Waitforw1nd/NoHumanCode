mod exploration;
mod parallel_exploration;
pub(crate) use exploration::{ExplorationRequest, exploration_definition};

pub(crate) use parallel_exploration::{
    ParallelExploration, SearchBranch, SearchEvidence, parallel_exploration_definition,
};

use crate::domain::{Task, scope_path};
use anyhow::{Context, Result, bail, ensure};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Default excerpt size for `explore_files`.
const DEFAULT_READ_MAX_LINES: usize = 800;
/// One `read`, `grep` or `bash` page (ADR-020).
const PAGE_MAX_LINES: usize = 2000;
const PAGE_MAX_BYTES: usize = 50 * 1024;
const LS_DEFAULT_LIMIT: usize = 500;
const DIFF_PREVIEW_MAX_BYTES: usize = 64 * 1024;
const MAX_GITIGNORE_BYTES: u64 = 256 * 1024;
const MAX_TODOS_PER_RUN: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

static RUN_TODOS: OnceLock<Mutex<HashMap<String, Vec<TodoItem>>>> = OnceLock::new();

fn todo_store() -> &'static Mutex<HashMap<String, Vec<TodoItem>>> {
    RUN_TODOS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn todos_for_run(run_id: &str) -> Vec<TodoItem> {
    let guard = todo_store().lock().unwrap_or_else(|e| e.into_inner());
    guard.get(run_id).cloned().unwrap_or_default()
}

pub fn clear_todo_cache_for_run(run_id: &str) {
    let mut guard = todo_store().lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(run_id);
}

pub(crate) fn set_session_todos(run_id: &str, mut todos: Vec<TodoItem>) {
    // Receipts written before ADR-020 use `in_progress`.
    for item in &mut todos {
        if item.status == "in_progress" {
            item.status = "inProgress".into();
        }
    }
    todo_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(run_id.to_owned(), todos);
}

pub fn todos_for_task(task: &Task) -> Vec<TodoItem> {
    {
        let guard = todo_store().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(items) = guard.get(&task.run_id) {
            return items.clone();
        }
    }
    for msg in task.messages.iter().rev() {
        if !matches!(msg.role, crate::messages::NeutralRole::Assistant) {
            continue;
        }
        for call in msg.tool_calls().rev() {
            let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else {
                continue;
            };
            let (name, args) = canonical_call(&call.name, &args);
            if name == "todoPlan"
                && let Ok((_, items)) = parse_todo_plan(&args)
            {
                let mut guard = todo_store().lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(task.run_id.clone(), items.clone());
                return items;
            }
        }
    }
    Vec::new()
}

fn parse_todo_plan(args: &Value) -> Result<(Option<String>, Vec<TodoItem>)> {
    let title = match args.get("title").filter(|v| !v.is_null()) {
        Some(value) => {
            let title = value.as_str().context("title 必须是字符串")?.trim();
            ensure!(title.chars().count() <= 60, "title 不能超过 60 个字符");
            (!title.is_empty()).then(|| title.to_owned())
        }
        None => None,
    };
    let list = args
        .get("items")
        .and_then(Value::as_array)
        .context("缺少 items 数组")?;
    ensure!(
        list.len() <= MAX_TODOS_PER_RUN,
        "items 数量超出上限 ({MAX_TODOS_PER_RUN})"
    );
    let mut items: Vec<TodoItem> = Vec::with_capacity(list.len());
    for (index, raw) in list.iter().enumerate() {
        let content = raw["content"]
            .as_str()
            .context("items 项缺少 content")?
            .trim()
            .to_owned();
        ensure!(!content.is_empty(), "items 项 content 不能为空");
        let status = match raw["status"]
            .as_str()
            .context("items 项缺少 status")?
            .trim()
        {
            "pending" => "pending",
            "inProgress" | "in_progress" => "inProgress",
            "completed" => "completed",
            "cancelled" => "cancelled",
            other => bail!(
                "无效的步骤状态：{other}（允许 pending | inProgress | completed | cancelled）"
            ),
        };
        let mut id = match raw.get("id").filter(|v| !v.is_null()) {
            Some(value) => value
                .as_str()
                .context("items 项 id 必须是字符串")?
                .trim()
                .to_owned(),
            None => String::new(),
        };
        if id.is_empty() {
            id = (index + 1).to_string();
        }
        if items.iter().any(|item| item.id == id) {
            id = format!("{id}_{}", index + 1);
        }
        items.push(TodoItem {
            id,
            content,
            status: status.into(),
        });
    }
    Ok((title, items))
}

fn todo_response(title: Option<&str>, items: &[TodoItem]) -> Value {
    let count = |status: &str| items.iter().filter(|t| t.status == status).count();
    let mut out = json!({
        "items": items,
        "summary": {
            "total": items.len(),
            "pending": count("pending"),
            "inProgress": count("inProgress"),
            "completed": count("completed"),
            "cancelled": count("cancelled")
        }
    });
    if let Some(title) = title {
        out["title"] = json!(title);
    }
    out
}

pub struct FileMutationPreview {
    pub target: PathBuf,
    pub display_path: String,
    pub before: Option<Vec<u8>>,
    pub after: Vec<u8>,
    pub replacements: usize,
    pub diff: String,
}

pub(crate) fn read_safe_file(path: &Path) -> Result<Option<Vec<u8>>> {
    let bytes = read_file_bytes(path)?;
    if let Some(bytes) = &bytes {
        std::str::from_utf8(bytes).context("文件不是 UTF-8")?;
    }
    Ok(bytes)
}

/// Reads a regular project file of at most 4 MiB without requiring UTF-8.
fn read_file_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(!metadata.file_type().is_symlink(), "拒绝链接文件");
    ensure!(metadata.is_file(), "目标不是普通文件");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "拒绝 reparse point"
        );
    }
    ensure!(metadata.len() <= MAX_FILE_BYTES as u64, "文件大于 4 MiB");
    Ok(Some(std::fs::read(path)?))
}

pub(crate) fn atomic_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    struct TempCleanup(PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            if !self.0.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }
    let parent = path.parent().context("文件没有父目录")?;
    std::fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".coda-{}.tmp", uuid::Uuid::new_v4()));
    let mut cleanup = TempCleanup(temp.clone());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                let mode = meta.permissions().mode() & 0o777;
                options.mode(mode);
                Some(mode)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        }
    };
    let mut file = options.open(&temp)?;
    use std::io::Write as _;
    file.write_all(bytes)?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    file.sync_all()?;
    drop(file);
    if path.exists() {
        let _ = read_safe_file(path)?;
    }
    replace_path(&temp, path)?;
    cleanup.0.clear();
    Ok(())
}

#[cfg(not(windows))]
fn replace_path(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(windows)]
fn replace_path(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, replacement: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn skipped_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".git" | "node_modules" | "target" | ".cargo-target"
    )
}

fn forbidden(relative: &str) -> bool {
    relative.replace('\\', "/").split('/').any(|part| {
        let p = part.to_lowercase();
        matches!(
            p.as_str(),
            ".git"
                | ".ssh"
                | ".aws"
                | "node_modules"
                | "target"
                | ".cargo-target"
                | ".credentials.yaml"
                | "coda.sqlite3"
                | "coda.sqlite3-wal"
                | "coda.sqlite3-shm"
        ) || p == ".env"
            || p.starts_with(".env.")
            || p.ends_with(".pem")
            || p.ends_with(".key")
    })
}

pub fn within_write_scopes(normalized: &str, scopes: &[String]) -> bool {
    scopes.iter().any(|s| {
        s == "*"
            || scope_path(s).ok().is_some_and(|scope| {
                normalized == scope || normalized.starts_with(&format!("{scope}/"))
            })
    })
}

/// Accepts a project-relative path or an absolute path inside the project (ADR-020) and
/// returns it project-relative; the project root itself becomes `.`.
pub(crate) fn project_relative(root: &Path, raw: &str) -> Result<String> {
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Ok(raw.to_owned());
    }
    let canonical = root.canonicalize().context("工作目录不存在")?;
    // Windows canonical paths carry a verbatim prefix that user-facing paths lack.
    let plain = canonical
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .map(PathBuf::from);
    let rest = [Some(root.to_path_buf()), Some(canonical.clone()), plain]
        .into_iter()
        .flatten()
        .find_map(|base| path.strip_prefix(&base).ok())
        .context("路径超出工作目录")?;
    let rest = rest
        .to_str()
        .context("文件路径不是 UTF-8")?
        .replace('\\', "/");
    Ok(if rest.is_empty() { ".".into() } else { rest })
}

pub fn resolve(root: &Path, relative: &str, writing: bool, scopes: &[String]) -> Result<PathBuf> {
    let relative = project_relative(root, relative)?;
    let relative = relative.as_str();
    let normalized = scope_path(relative)?;
    ensure!(!forbidden(relative), "此路径不允许由文件工具访问");
    if writing {
        ensure!(
            within_write_scopes(&normalized, scopes),
            "写入超出当前成员范围"
        );
    }
    crate::workspace_identity::verify_directory_policy(root)?;
    let root = root.canonicalize().context("工作目录不存在")?;
    let relative = relative.replace('\\', "/");
    let mut target = root.clone();
    for part in relative.split('/') {
        target.push(part);
        let meta = match std::fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("无法检查文件路径"),
        };
        if meta.is_dir() {
            crate::workspace_identity::verify_directory_policy(&target)?;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "不允许经过目录联接或符号链接"
            );
        }
        ensure!(!meta.file_type().is_symlink(), "不允许经过符号链接");
        let canonical = target.canonicalize()?;
        let actual_relative = canonical.strip_prefix(&root).context("路径超出工作目录")?;
        ensure!(
            !forbidden(actual_relative.to_str().context("文件路径不是 UTF-8")?),
            "此路径不允许由文件工具访问"
        );
        target = canonical;
    }
    if writing {
        let actual = scope_path(
            target
                .strip_prefix(&root)?
                .to_str()
                .context("文件路径不是 UTF-8")?,
        )?;
        ensure!(within_write_scopes(&actual, scopes), "写入超出当前成员范围");
    }
    Ok(target)
}

pub(crate) fn change_target(
    root: &Path,
    relative: &str,
    scopes: &[String],
) -> Result<(PathBuf, String, String)> {
    let target = resolve(root, relative, true, scopes)?;
    let canonical_root = root.canonicalize()?;
    let identity = if target.exists() {
        target.canonicalize()?
    } else if let Some(parent) = target.parent().filter(|parent| parent.exists()) {
        parent
            .canonicalize()?
            .join(target.file_name().context("文件名无效")?)
    } else {
        target.clone()
    };
    ensure!(
        identity.starts_with(&canonical_root),
        "路径身份超出工作目录"
    );
    let display = identity
        .strip_prefix(&canonical_root)?
        .to_string_lossy()
        .trim_start_matches(['/', '\\'])
        .replace('\\', "/");
    ensure!(!display.is_empty(), "文件路径无效");
    let key = scope_path(&display)?;
    Ok((target, display, key))
}

fn bounded_diff(display_path: &str, before: &str, after: &str) -> String {
    let diff = crate::git_diff::unified_diff(display_path, before, after, 3);
    if diff.len() <= DIFF_PREVIEW_MAX_BYTES {
        return diff;
    }
    let mut cut = DIFF_PREVIEW_MAX_BYTES;
    while cut > 0 && !diff.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n... [diff truncated] ...\n", &diff[..cut])
}

struct EditSpec {
    old_text: String,
    new_text: String,
    replace_all: bool,
}

fn parse_edit_specs(args: &Value) -> Result<Vec<EditSpec>> {
    ensure!(
        args.get("patch").is_none_or(Value::is_null),
        "edit 不再支持 patch 写法（ADR-020）；请改用 edits: [{{oldText, newText}}]"
    );
    let list = args["edits"].as_array().context("缺少 edits 数组")?;
    ensure!(!list.is_empty(), "edits 不能为空");
    list.iter()
        .enumerate()
        .map(|(index, item)| {
            let text = |key: &str| {
                item[key]
                    .as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("edits[{index}] 缺少字符串 {key}"))
            };
            let old_text = text("oldText")?;
            ensure!(!old_text.is_empty(), "edits[{index}].oldText 不能为空");
            Ok(EditSpec {
                old_text,
                new_text: text("newText")?,
                replace_all: item["replaceAll"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// Loose form of a text, used when an exact match fails: compatibility decomposition (NFKD,
/// so it matches exactly what NFKC treats as equal), typographic quotes, dashes and spaces
/// folded to ASCII, CRLF as LF and no trailing whitespace per line. `segments` keeps, for
/// every original char that left output, (folded start, original start, original end), so a
/// loose match replaces only the original bytes it covers.
struct Folded {
    text: String,
    /// ACT: u32 offsets keep the map at 12 bytes a char; files are capped at 4 MiB.
    segments: Vec<(u32, u32, u32)>,
}

fn fold(text: &str) -> Folded {
    use unicode_normalization::UnicodeNormalization;
    let mut folded = Folded {
        text: String::with_capacity(text.len()),
        segments: Vec::new(),
    };
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let body = line
            .strip_suffix('\n')
            .map_or(line, |l| l.strip_suffix('\r').unwrap_or(l));
        let kept = body.trim_end_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        for (index, c) in kept.char_indices() {
            let start = offset + index;
            folded.segments.push((
                folded.text.len() as u32,
                start as u32,
                (start + c.len_utf8()) as u32,
            ));
            folded
                .text
                .extend(std::iter::once(c).nfkd().map(|d| match d {
                    '‘' | '’' | '‚' | '‛' => '\'',
                    '“' | '”' | '„' | '‟' => '"',
                    '‐' | '‑' | '‒' | '–' | '—' | '―' | '−' => '-',
                    '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => {
                        ' '
                    }
                    other => other,
                }));
        }
        if body.len() < line.len() {
            folded.segments.push((
                folded.text.len() as u32,
                (offset + body.len()) as u32,
                (offset + line.len()) as u32,
            ));
            folded.text.push('\n');
        }
        offset += line.len();
    }
    folded
}

impl Folded {
    /// Original byte ranges of the occurrences of `key` that begin and end on whole original
    /// chars; a match covering only part of a ligature or an expanded char is ignored.
    fn find(&self, key: &str) -> Vec<(usize, usize)> {
        let segment = |at: usize| self.segments.binary_search_by_key(&(at as u32), |s| s.0);
        self.text
            .match_indices(key)
            .filter_map(|(start, _)| {
                let end = start + key.len();
                let first = segment(start).ok()?;
                let last = match segment(end) {
                    Ok(next) => next.checked_sub(1)?,
                    Err(count) if end == self.text.len() => count.checked_sub(1)?,
                    Err(_) => return None,
                };
                Some((
                    self.segments[first].1 as usize,
                    self.segments[last].2 as usize,
                ))
            })
            .collect()
    }
}

/// Applies every edit against the original text and returns the result and the number of
/// replaced ranges. Each `oldText` is matched exactly when it can be (as written, then with
/// the file's line ending) and loosely otherwise; either way only the matched bytes change,
/// so untouched text, the BOM and existing line endings stay as they were. Inserted text
/// takes the line ending of the file's first line.
fn apply_edits(display_path: &str, original: &str, edits: &[EditSpec]) -> Result<(String, usize)> {
    let (bom, body) = match original.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", original),
    };
    let crlf = body
        .split_once('\n')
        .is_some_and(|(first, _)| first.ends_with('\r'));
    let eol = |text: &str| {
        let lf = text.replace("\r\n", "\n");
        if crlf { lf.replace('\n', "\r\n") } else { lf }
    };
    let mut folded: Option<Folded> = None;
    let mut ranges = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let exact = [edit.old_text.clone(), eol(&edit.old_text)]
            .into_iter()
            .find(|key| body.contains(key.as_str()));
        let found: Vec<(usize, usize)> = match exact {
            Some(key) => body
                .match_indices(key.as_str())
                .map(|(start, text)| (start, start + text.len()))
                .collect(),
            None => {
                let key = fold(&edit.old_text).text;
                ensure!(
                    !key.is_empty(),
                    "edits[{index}].oldText 只含空白，无法在 {display_path} 中定位"
                );
                folded.get_or_insert_with(|| fold(body)).find(&key)
            }
        };
        if found.is_empty() {
            bail!(
                "在 {display_path} 中找不到 edits[{index}].oldText；请先用 read 查看文件当前内容"
            );
        }
        if found.len() > 1 && !edit.replace_all {
            let lines: Vec<String> = found
                .iter()
                .map(|(start, _)| (1 + body[..*start].matches('\n').count()).to_string())
                .collect();
            bail!(
                "edits[{index}].oldText 在 {display_path} 中出现 {} 处（第 {} 行）；请补充上下文使其唯一，或设置 replaceAll: true",
                found.len(),
                lines.join(", ")
            );
        }
        ranges.extend(found.into_iter().map(|(start, end)| (start, end, index)));
    }
    ranges.sort_unstable();
    for pair in ranges.windows(2) {
        ensure!(
            pair[0].1 <= pair[1].0,
            "edits[{}] 与 edits[{}] 在 {display_path} 中重叠；请合并，或改为互不相交的片段",
            pair[0].2,
            pair[1].2
        );
    }
    let mut updated = String::with_capacity(original.len());
    updated.push_str(bom);
    let mut cursor = 0;
    for &(start, end, index) in &ranges {
        updated.push_str(&body[cursor..start]);
        updated.push_str(&eol(&edits[index].new_text));
        cursor = end;
    }
    updated.push_str(&body[cursor..]);
    ensure!(updated != original, "edits 没有改变 {display_path} 的内容");
    ensure!(updated.len() <= MAX_FILE_BYTES, "编辑后的文件大于 4 MiB");
    Ok((updated, ranges.len()))
}

pub fn preview_file_mutation_full(
    root: &Path,
    name: &str,
    args: &Value,
    scopes: &[String],
) -> Result<FileMutationPreview> {
    let (name, args) = canonical_call(name, args);
    let args = &args;
    let relative = args["path"].as_str().context("缺少 path")?;
    if name == "computer_save_as" {
        ensure!(
            args.as_object().is_some_and(|o| o.len() == 3)
                && args["observation_ref"]
                    .as_str()
                    .is_some_and(|r| !r.trim().is_empty())
                && args["expected_text"].is_string(),
            "invalid computer_save_as arguments"
        );
        let (stem, ext) = relative
            .rsplit_once('.')
            .context("expected .txt filename")?;
        ensure!(
            ext.eq_ignore_ascii_case("txt")
                && !stem.trim_matches([' ', '.']).is_empty()
                && relative.trim() == relative
                && !relative.contains(['/', '\\', '~', '%'])
                && relative.encode_utf16().count() <= 255,
            "expected a single literal .txt filename"
        );
        let device = stem
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        ensure!(
            !matches!(
                device.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) && !["COM", "LPT"]
                .iter()
                .any(|p| device
                    .strip_prefix(p)
                    .is_some_and(|n| matches!(n, "¹" | "²" | "³")
                        || n.len() == 1 && n.as_bytes()[0].is_ascii_digit())),
            "reserved device name"
        );
    }
    let (target, display_path, _) = change_target(root, relative, scopes)?;
    if name == "computer_save_as" {
        ensure!(
            display_path == relative
                && matches!(target.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "save target must be new"
        );
    }
    let before = read_safe_file(&target)?;
    let before_str = match &before {
        Some(bytes) => std::str::from_utf8(bytes).context("原文件不是有效 UTF-8")?,
        None => "",
    };

    match name {
        "write" | "computer_save_as" => {
            let field = if name == "computer_save_as" {
                "expected_text"
            } else {
                "content"
            };
            ensure!(
                name != "computer_save_as" || before.is_none(),
                "save target already exists"
            );
            let content = args[field].as_str().context("缺少文件内容")?;
            ensure!(content.len() <= MAX_FILE_BYTES, "单个文件写入大于 4 MiB");
            let diff = bounded_diff(&display_path, before_str, content);
            Ok(FileMutationPreview {
                target,
                display_path,
                before,
                after: content.as_bytes().to_vec(),
                replacements: 1,
                diff,
            })
        }
        "edit" => {
            ensure!(
                before.is_some(),
                "目标文件不存在，无法 edit：{display_path}"
            );
            let edits = parse_edit_specs(args)?;
            let (updated, replacements) = apply_edits(&display_path, before_str, &edits)?;
            let diff = bounded_diff(&display_path, before_str, &updated);
            Ok(FileMutationPreview {
                target,
                display_path,
                before,
                after: updated.into_bytes(),
                replacements,
                diff,
            })
        }
        _ => bail!("不支持的文件变更预览工具：{name}"),
    }
}

/// Resolves target path within `scopes`, reads existing file bytes (`Option<Vec<u8>>`),
/// computes resulting `new_bytes: Vec<u8>`, and returns the normalized `display_path`
/// expected by `workspace_changes` (Checkpoint & Restore).
#[allow(clippy::type_complexity)]
pub fn preview_file_mutation(
    root: &Path,
    name: &str,
    args: &Value,
    scopes: &[String],
) -> Result<(PathBuf, Option<Vec<u8>>, Vec<u8>, String)> {
    let preview = preview_file_mutation_full(root, name, args, scopes)?;
    Ok((
        preview.target,
        preview.before,
        preview.after,
        preview.display_path,
    ))
}

/// Computes a bounded unified diff preview for `write` or `edit`.
pub fn preview_file_diff(
    root: &Path,
    name: &str,
    args: &Value,
    scopes: &[String],
) -> Result<String> {
    Ok(preview_file_mutation_full(root, name, args, scopes)?.diff)
}

fn glob_to_regex(pattern: &str) -> Result<Regex> {
    let normalized = pattern.trim().replace('\\', "/");
    ensure!(
        !normalized.is_empty() && normalized.len() <= 1024,
        "glob 模式为空或过长"
    );
    let chars: Vec<char> = normalized.chars().collect();
    let mut rx = String::from("^");
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if chars.get(i + 1) == Some(&'*') {
                    while chars.get(i + 1) == Some(&'*') {
                        i += 1;
                    }
                    if chars.get(i + 1) == Some(&'/') {
                        i += 1;
                        rx.push_str("(?:.*/)?");
                    } else {
                        rx.push_str(".*");
                    }
                } else {
                    rx.push_str("[^/]*");
                }
            }
            '?' => rx.push_str("[^/]"),
            '{' => {
                if let Some(end) = chars[i + 1..].iter().position(|&c| c == '}') {
                    let inner: String = chars[i + 1..i + 1 + end].iter().collect();
                    let parts: Vec<String> = inner.split(',').map(regex::escape).collect();
                    rx.push_str("(?:");
                    rx.push_str(&parts.join("|"));
                    rx.push(')');
                    i += end + 1;
                } else {
                    rx.push_str("\\{");
                }
            }
            '[' => {
                if let Some(end) = chars[i + 1..].iter().position(|&c| c == ']') {
                    rx.push('[');
                    for &ch in &chars[i + 1..i + 1 + end] {
                        if ch == '\\' {
                            rx.push_str("\\\\");
                        } else {
                            rx.push(ch);
                        }
                    }
                    rx.push(']');
                    i += end + 1;
                } else {
                    rx.push_str("\\[");
                }
            }
            ch => rx.push_str(&regex::escape(&ch.to_string())),
        }
        i += 1;
    }
    rx.push('$');
    RegexBuilder::new(&rx)
        .case_insensitive(cfg!(windows))
        .build()
        .context("无效的 glob 模式")
}

fn matches_glob(rx: &Regex, raw_pattern: &str, relative_path: &str, file_name: &str) -> bool {
    if rx.is_match(relative_path) {
        return true;
    }
    if !raw_pattern.contains('/') && !raw_pattern.contains('\\') {
        return rx.is_match(file_name);
    }
    false
}

struct GitignoreRule {
    base: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
    regex: Regex,
}

impl GitignoreRule {
    fn matches_candidate(&self, cand_path: &str, cand_is_dir: bool) -> bool {
        let sub_rel = if self.base.is_empty() {
            cand_path
        } else if let Some(rest) = cand_path.strip_prefix(&self.base) {
            match rest.strip_prefix('/') {
                Some(after_slash) if !after_slash.is_empty() => after_slash,
                _ => return false,
            }
        } else {
            return false;
        };
        if self.dir_only && !cand_is_dir {
            return false;
        }
        if self.anchored {
            self.regex.is_match(sub_rel)
        } else {
            let name = sub_rel.rsplit('/').next().unwrap_or(sub_rel);
            self.regex.is_match(name)
        }
    }
}

fn parse_gitignore_line(raw_line: &str, base: &str) -> Option<GitignoreRule> {
    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        if end >= 2 && bytes[end - 2] == b'\\' {
            break;
        }
        end -= 1;
    }
    let trimmed_end = &line[..end];
    if trimmed_end.trim().is_empty() || trimmed_end.starts_with('#') {
        return None;
    }
    let (negated, rest) = if let Some(s) = trimmed_end.strip_prefix('!') {
        (true, s)
    } else if let Some(s) = trimmed_end.strip_prefix("\\!") {
        (false, s)
    } else if let Some(s) = trimmed_end.strip_prefix("\\#") {
        (false, s)
    } else {
        (false, trimmed_end)
    };
    let unescaped = rest.replace("\\ ", " ");
    let (dir_only, body) = match unescaped.strip_suffix('/') {
        Some(s) => (true, s),
        None => (false, unescaped.as_str()),
    };
    if body.is_empty() {
        return None;
    }
    let (anchored, pat) = if let Some(s) = body.strip_prefix('/') {
        (true, s)
    } else if body.contains('/') {
        (true, body)
    } else {
        (false, body)
    };
    if pat.is_empty() {
        return None;
    }
    let regex = glob_to_regex(pat).ok()?;
    Some(GitignoreRule {
        base: base.to_owned(),
        negated,
        dir_only,
        anchored,
        regex,
    })
}

fn read_gitignore_rules(dir: &Path, base: &str) -> Vec<Arc<GitignoreRule>> {
    let gitignore_path = dir.join(".gitignore");
    let Ok(meta) = std::fs::symlink_metadata(&gitignore_path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_GITIGNORE_BYTES {
        return Vec::new();
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Vec::new();
        }
    }
    let Ok(bytes) = std::fs::read(&gitignore_path) else {
        return Vec::new();
    };
    let content = String::from_utf8_lossy(&bytes);
    content
        .lines()
        .filter_map(|line| parse_gitignore_line(line, base).map(Arc::new))
        .collect()
}

#[derive(Clone, Default)]
struct GitignoreMatcher {
    rules: Vec<Arc<GitignoreRule>>,
}

impl GitignoreMatcher {
    fn for_directory(root_canonical: &Path, relative_dir: &str) -> Self {
        let mut rules = read_gitignore_rules(root_canonical, "");
        let normalized = relative_dir.replace('\\', "/");
        let trimmed = normalized.trim_matches('/');
        if !trimmed.is_empty() {
            let mut cur_path = root_canonical.to_path_buf();
            let mut cur_rel = String::new();
            for part in trimmed.split('/') {
                cur_path.push(part);
                cur_rel = if cur_rel.is_empty() {
                    part.to_owned()
                } else {
                    format!("{cur_rel}/{part}")
                };
                if let Ok(meta) = std::fs::symlink_metadata(&cur_path)
                    && !meta.file_type().is_symlink()
                    && meta.is_dir()
                {
                    rules.extend(read_gitignore_rules(&cur_path, &cur_rel));
                }
            }
        }
        Self { rules }
    }

    fn with_dir(&self, dir_canonical: &Path, rel_dir: &str) -> Self {
        let extra = read_gitignore_rules(dir_canonical, rel_dir);
        if extra.is_empty() {
            return self.clone();
        }
        let mut rules = self.rules.clone();
        rules.extend(extra);
        Self { rules }
    }

    fn is_single_path_ignored(&self, cand_path: &str, cand_is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            if rule.matches_candidate(cand_path, cand_is_dir) {
                ignored = !rule.negated;
            }
        }
        ignored
    }

    fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let normalized = rel_path.replace('\\', "/");
        let trimmed = normalized.trim_matches('/');
        if trimmed.is_empty() {
            return false;
        }
        for (idx, ch) in trimmed.char_indices() {
            if ch == '/' && self.is_single_path_ignored(&trimmed[..idx], true) {
                return true;
            }
        }
        self.is_single_path_ignored(trimmed, is_dir)
    }
}

// Read a size-limited UTF-8 candidate even if the file grows after the metadata check.
fn search_file_text(path: &Path) -> Result<Option<String>> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES || bytes.contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

fn collect_project_files(
    root: &Path,
    start_relative: &str,
    include_ignored: bool,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<(PathBuf, String, String)>> {
    let start_relative = project_relative(root, start_relative)?;
    let start_relative = start_relative.as_str();
    let dir = if start_relative == "." || start_relative.is_empty() {
        root.canonicalize()?
    } else {
        resolve(root, start_relative, false, &[])?
    };
    ensure!(dir.is_dir(), "指定路径不是目录");
    let root_canonical = root.canonicalize()?;
    let prefix = if start_relative == "." || start_relative.is_empty() {
        String::new()
    } else {
        start_relative
            .replace('\\', "/")
            .trim_matches('/')
            .to_owned()
    };

    let initial_matcher = if include_ignored {
        GitignoreMatcher::default()
    } else {
        GitignoreMatcher::for_directory(&root_canonical, &prefix)
    };
    if !include_ignored && !prefix.is_empty() && initial_matcher.is_ignored(&prefix, true) {
        return Ok(Vec::new());
    }

    let mut stack = vec![(dir, prefix, initial_matcher)];
    let mut results = Vec::new();
    let mut visited = 0usize;
    while let Some((current_dir, current_prefix, current_matcher)) = stack.pop() {
        let entries = match std::fs::read_dir(&current_dir) {
            Ok(entries) => entries,
            Err(err) if cancel.is_some() => return Err(err).context("无法遍历检索目录"),
            Err(_) => continue,
        };
        let mut dir_entries = Vec::new();
        for entry in entries {
            if let Some(cancel) = cancel {
                ensure!(!cancel.is_cancelled(), "任务已停止");
                visited += 1;
                ensure!(visited <= 100_000, "检索超过 100000 项，请缩小目录范围");
            }
            if let Ok(entry) = entry {
                dir_entries.push(entry);
            }
        }
        dir_entries.sort_by_key(|e| e.file_name());
        for entry in dir_entries.into_iter().rev() {
            ensure!(!cancel.is_some_and(|c| c.is_cancelled()), "任务已停止");
            let name = entry.file_name().to_string_lossy().into_owned();
            if skipped_dir(&name) || forbidden(&name) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if std::fs::symlink_metadata(&path)
                    .map_or(true, |m| m.file_attributes() & 0x400 != 0)
                {
                    continue;
                }
            }
            let rel = if current_prefix.is_empty() {
                name.clone()
            } else {
                format!("{current_prefix}/{name}")
            };
            if forbidden(&rel) {
                continue;
            }
            let is_dir = ft.is_dir();
            if !include_ignored && current_matcher.is_ignored(&rel, is_dir) {
                continue;
            }
            if is_dir
                && let Ok(canon) = path.canonicalize()
                && canon.starts_with(&root_canonical)
            {
                let next_matcher = if include_ignored {
                    current_matcher.clone()
                } else {
                    current_matcher.with_dir(&canon, &rel)
                };
                stack.push((canon, rel, next_matcher));
            } else if ft.is_file()
                && let Ok(canon) = path.canonicalize()
                && canon.starts_with(&root_canonical)
            {
                results.push((canon, rel, name));
            }
        }
    }
    results.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(results)
}

fn parse_porcelain_branch(header_rest: &str) -> String {
    let trimmed = header_rest.trim();
    if let Some(rest) = trimmed
        .strip_prefix("No commits yet on ")
        .or_else(|| trimmed.strip_prefix("Initial commit on "))
    {
        return rest.trim().to_owned();
    }
    if trimmed.starts_with("HEAD (") {
        return "HEAD".to_owned();
    }
    let before_ahead = trimmed.split(" [").next().unwrap_or(trimmed);
    before_ahead
        .split("...")
        .next()
        .unwrap_or(before_ahead)
        .trim()
        .to_owned()
}

fn normalize_porcelain_path(raw: &str) -> String {
    let target = raw.rsplit(" -> ").next().unwrap_or(raw).trim();
    let unquoted = target
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(target);
    unquoted.replace('\\', "/")
}

async fn run_git_readonly(
    executable: &Path,
    cwd: &Path,
    extra_args: &[&str],
) -> Result<(i32, String)> {
    let mut command = tokio::process::Command::new(executable);
    command.env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR", "SYSTEMDRIVE", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=",
            "-c",
            "diff.external=",
            "-c",
            "core.quotepath=false",
        ])
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    use crate::process_lifetime::{CompletionReason, Outcome};
    let spec = crate::execution_authority::command_spec(
        &command,
        256 * 1024,
        Instant::now() + Duration::from_secs(10),
    )?;
    let outcome = if crate::execution_authority::current().is_some() {
        crate::execution_authority::run_process(spec).await?
    } else {
        crate::process_lifetime::run_direct(spec).await
    };
    match outcome {
        Outcome::Settled(res) if res.reason == CompletionReason::Exited => {
            let stdout = String::from_utf8_lossy(&res.stdout.bytes).into_owned();
            Ok((res.exit_code as i32, stdout))
        }
        _ => bail!("执行 git 状态命令超时或中断"),
    }
}

async fn execute_git_status(root: &Path, args: &Value) -> Result<Value> {
    let root_canon = root.canonicalize().context("工作目录不存在")?;
    if let Some(rel) = args.get("path").and_then(Value::as_str) {
        let rel = project_relative(root, rel)?;
        if rel != "." && !rel.is_empty() {
            let _ = resolve(root, &rel, false, &[])?;
        }
    }

    let executable = std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(if cfg!(windows) { "git.exe" } else { "git" }))
                .filter_map(|candidate| candidate.canonicalize().ok())
                .find(|candidate| candidate.is_file() && !candidate.starts_with(&root_canon))
        })
        .context("未找到系统 git 可执行文件")?;

    let (status_code, status_out) = run_git_readonly(
        &executable,
        &root_canon,
        &["status", "--porcelain=v1", "-b"],
    )
    .await?;
    ensure!(
        status_code == 0,
        "当前工作目录不是有效的 Git 仓库或无法读取 Git 状态"
    );

    let mut branch = String::from("HEAD");
    let mut staged = Vec::new();
    let mut modified = Vec::new();
    let mut untracked = Vec::new();

    for raw_line in status_out.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(rest) = line.strip_prefix("## ") {
            branch = parse_porcelain_branch(rest);
            continue;
        }
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let path = normalize_porcelain_path(&line[3..]);
        if x == '?' && y == '?' {
            untracked.push(path);
        } else if x == '!' && y == '!' {
            continue;
        } else {
            if x != ' ' && x != '?' {
                staged.push(path.clone());
            }
            if y != ' ' && y != '?' {
                modified.push(path);
            }
        }
    }

    let (stat_code, stat_out) =
        run_git_readonly(&executable, &root_canon, &["diff", "--stat"]).await?;
    let mut diff_stat = if stat_code == 0 {
        stat_out.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        String::new()
    };
    if diff_stat.is_empty()
        && !staged.is_empty()
        && let Ok((0, cached_stat)) =
            run_git_readonly(&executable, &root_canon, &["diff", "--cached", "--stat"]).await
    {
        diff_stat = cached_stat.trim_end_matches(['\r', '\n']).to_owned();
    }

    let clean = staged.is_empty() && modified.is_empty() && untracked.is_empty();
    Ok(json!({
        "branch": branch,
        "clean": clean,
        "staged": staged,
        "modified": modified,
        "untracked": untracked,
        "diff_stat": diff_stat
    }))
}

fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false
            }
        }
    })
}

pub fn definitions(task: &Task) -> Vec<Value> {
    if !task.spec.tools {
        return vec![];
    }
    let mut tools = vec![
        definition(
            "read",
            "Read a project text file. path may be project-relative or an absolute path inside the project. Returns up to 2000 lines or 50 KB as `N: text` lines; when cut short, continue with the suggested offset. Files over 4 MiB, credential files (.env, .env.*, *.pem, *.key, .ssh/, .aws/) and .git/ are refused; non-UTF-8 bytes are decoded lossily.",
            json!({
                "path": { "type": "string" },
                "offset": { "type": "integer", "minimum": 1, "description": "1-based first line" },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of lines" }
            }),
            &["path"],
        ),
        definition(
            "ls",
            "List a project directory alphabetically; directory names end with '/'. Does not apply .gitignore; credential files are not listed. Default limit 500.",
            json!({
                "path": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1 }
            }),
            &[],
        ),
        definition(
            "glob",
            "Find project files matching a glob pattern such as '**/*.rs' or 'src/**/*.ts'. A pattern without '/' matches file names at any depth. Newest first. Respects .gitignore unless includeIgnored is true; .git, node_modules and target are always skipped.",
            json!({
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "includeIgnored": { "type": "boolean" }
            }),
            &["pattern"],
        ),
        definition(
            "grep",
            "Search project text files with Rust regex syntax (no look-around or backreferences); set literal to search plain text. Prints `path:line: text`, context lines in the same format. Respects .gitignore and skips binary files and files over 4 MiB.",
            json!({
                "pattern": { "type": "string" },
                "path": { "type": "string", "description": "Directory or file to search" },
                "include": { "type": "string", "description": "Glob filter such as '*.rs'" },
                "ignoreCase": { "type": "boolean" },
                "literal": { "type": "boolean" },
                "context": { "type": "integer", "minimum": 0, "maximum": 10 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
            }),
            &["pattern"],
        ),
        definition(
            "gitStatus",
            "Inspect read-only Git repository status: current branch, clean flag, staged/modified/untracked file lists, and diff --stat summary.",
            json!({
                "path": { "type": "string" }
            }),
            &[],
        ),
        definition(
            "todoPlan",
            "Create or update the task plan for long or multi-step work. Send the full list every time; it replaces the previous plan. Keep one item inProgress while working and mark finished items completed.",
            json!({
                "title": { "type": "string", "maxLength": 60 },
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "content": { "type": "string" },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "inProgress", "completed", "cancelled"]
                            }
                        },
                        "required": ["content", "status"],
                        "additionalProperties": false
                    }
                }
            }),
            &["items"],
        ),
    ];
    if !task.spec.write_scopes.is_empty() {
        tools.push(definition(
            "edit",
            "Replace text in an existing project file within the assigned write scopes. Every edits[].oldText is matched against the original file and must be unique unless replaceAll is true; edits must not overlap. Falls back to a loose match (Unicode NFKC, trailing whitespace ignored) when no exact match exists. Keeps BOM and CRLF line endings and returns a unified diff.",
            json!({
                "path": { "type": "string" },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": { "type": "string" },
                            "newText": { "type": "string" },
                            "replaceAll": { "type": "boolean" }
                        },
                        "required": ["oldText", "newText"],
                        "additionalProperties": false
                    }
                }
            }),
            &["path", "edits"],
        ));
        tools.push(definition(
            "write",
            "Create or replace a project file within the assigned write scopes; parent directories are created. Returns bytes written and a unified diff.",
            json!({
                "path": { "type": "string" },
                "content": { "type": "string" }
            }),
            &["path", "content"],
        ));
    }
    if task.spec.allow_commands {
        let description = format!(
            "Run a command with {} in the project directory. stdout and stderr are merged; the last 2000 lines or 50 KB are returned and the full output is saved to a temporary file when cut short. Without timeout the command stops after 120 seconds without output or 600 seconds in total; timeout (seconds, at most 600) sets a hard limit. Environment variables whose names contain KEY, TOKEN or SECRET are not passed.",
            shell_name()
        );
        tools.push(definition(
            "bash",
            &description,
            json!({
                "command": { "type": "string" },
                "timeout": { "type": "integer", "minimum": 1, "maximum": 600 }
            }),
            &["command"],
        ));
    }
    tools
}

/// The shell `bash` runs with on this machine (D5).
pub fn shell_name() -> &'static str {
    crate::command_execution::shell_name()
}

/// Maps a call recorded under a legacy tool name (ADR-020) to the current name and arguments,
/// so resumed approvals and old sessions keep working for one release.
pub fn canonical_call<'a>(name: &'a str, args: &Value) -> (&'a str, Value) {
    fn rename(map: &mut serde_json::Map<String, Value>, old: &str, new: &str) {
        if let Some(value) = map.remove(old) {
            map.insert(new.into(), value);
        }
    }
    let canonical = crate::tool_results::canonical_tool_name(name);
    let mut map = args.as_object().cloned().unwrap_or_default();
    let map = &mut map;
    match name {
        "read_file" => {
            rename(map, "start_line", "offset");
            if let Some(end) = map.remove("end_line").and_then(|v| v.as_u64()) {
                let start = map.get("offset").and_then(Value::as_u64).unwrap_or(1);
                map.insert("limit".into(), json!((end + 1).saturating_sub(start)));
            }
        }
        "edit_file" => {
            let item = |edit: &Value| {
                json!({
                    "oldText": edit["old_string"],
                    "newText": edit["new_string"],
                    "replaceAll": edit["replace_all"].as_bool().unwrap_or(false)
                })
            };
            let edits = match map.get("edits").and_then(Value::as_array) {
                Some(list) => list.iter().map(item).collect(),
                None if map.contains_key("old_string") => {
                    vec![item(&Value::Object(map.clone()))]
                }
                None => vec![],
            };
            for key in ["old_string", "new_string", "replace_all"] {
                map.remove(key);
            }
            if !edits.is_empty() {
                map.insert("edits".into(), Value::Array(edits));
            }
        }
        "list_files" => {
            map.remove("include_ignored");
        }
        "glob_files" => rename(map, "include_ignored", "includeIgnored"),
        "search_files" => {
            rename(map, "query", "pattern");
            rename(map, "case_insensitive", "ignoreCase");
            rename(map, "file_pattern", "include");
            rename(map, "context_lines", "context");
            rename(map, "max_results", "limit");
            map.remove("include_ignored");
            if let Some(regex) = map.remove("is_regex").and_then(|v| v.as_bool()) {
                map.insert("literal".into(), json!(!regex));
            }
        }
        "run_command" => {
            rename(map, "timeout_seconds", "timeout");
            // The legacy default was a 30 second hard limit.
            map.entry("timeout").or_insert(json!(30));
        }
        "todo_write" => rename(map, "todos", "items"),
        _ => return (canonical, args.clone()),
    }
    (canonical, Value::Object(std::mem::take(map)))
}

fn optional_count(args: &Value, key: &str) -> Result<Option<usize>> {
    match args.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => {
            let count = value
                .as_u64()
                .filter(|n| *n >= 1)
                .with_context(|| format!("{key} 必须是正整数"))?;
            Ok(Some(usize::try_from(count).unwrap_or(usize::MAX)))
        }
    }
}

fn is_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
}

fn clip_line(line: &str, max_bytes: usize) -> &str {
    if line.len() <= max_bytes {
        return line;
    }
    let mut cut = max_bytes;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    &line[..cut]
}

/// One `read` page: numbered lines from `offset`, at most `limit` lines, 2000 lines or 50 KB.
fn read_page(text: &str, offset: Option<usize>, limit: Option<usize>) -> Result<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = offset.unwrap_or(1);
    if total == 0 {
        ensure!(start == 1, "offset {start} 超出文件末尾（文件为空）");
        return Ok(json!({ "content": "", "total_lines": 0 }));
    }
    ensure!(
        start <= total,
        "offset {start} 超出文件末尾（共 {total} 行）"
    );
    let end = limit.map_or(total, |n| (start - 1).saturating_add(n).min(total));
    let mut content = String::new();
    let mut last = start - 1;
    let mut by_bytes = false;
    for (index, line) in lines[start - 1..end]
        .iter()
        .enumerate()
        .take(PAGE_MAX_LINES)
    {
        let number = start + index;
        let entry = format!("{number}: {line}\n");
        if content.len() + entry.len() > PAGE_MAX_BYTES {
            by_bytes = true;
            if content.is_empty() {
                content = format!(
                    "{number}: {}\n[第 {number} 行超过 50 KB，只显示开头；完整内容请用 bash 截取]\n",
                    clip_line(line, PAGE_MAX_BYTES)
                );
                last = number;
            }
            break;
        }
        content.push_str(&entry);
        last = number;
    }
    if last < total {
        let cap = if by_bytes {
            "（50 KB 上限）"
        } else if last + 1 - start >= PAGE_MAX_LINES {
            "（2000 行上限）"
        } else {
            ""
        };
        content.push_str(&format!(
            "\n[显示第 {start}-{last} 行，共 {total} 行{cap}。用 offset={} 继续读取]",
            last + 1
        ));
    }
    Ok(json!({ "content": content, "total_lines": total }))
}

fn list_directory(root: &Path, args: &Value) -> Result<Value> {
    let raw = args["path"].as_str().unwrap_or(".");
    let relative = project_relative(root, raw)?;
    let limit = optional_count(args, "limit")?.unwrap_or(LS_DEFAULT_LIMIT);
    let (dir, prefix) = if relative == "." || relative.is_empty() {
        (root.canonicalize()?, String::new())
    } else {
        (
            resolve(root, &relative, false, &[])?,
            relative.replace('\\', "/").trim_matches('/').to_owned(),
        )
    };
    ensure!(dir.is_dir(), "{raw} 不是目录");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let kind = entry.file_type()?;
        if kind.is_symlink() || forbidden(&rel) {
            continue;
        }
        names.push(if kind.is_dir() {
            format!("{name}/")
        } else {
            name
        });
    }
    names.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));
    let total = names.len();
    names.truncate(limit);
    let mut content = if names.is_empty() {
        "(空目录)".to_owned()
    } else {
        names.join("\n")
    };
    if total > limit {
        content.push_str(&format!(
            "\n\n[共 {total} 项，只列出前 {limit} 项。用更大的 limit 查看更多]"
        ));
    }
    Ok(json!({ "content": content, "truncated": total > limit }))
}

fn glob_files(root: &Path, args: &Value) -> Result<Value> {
    let pattern = args["pattern"].as_str().context("缺少 pattern")?;
    let sub = project_relative(root, args["path"].as_str().unwrap_or("."))?;
    let include_ignored = args["includeIgnored"].as_bool().unwrap_or(false);
    let limit = optional_count(args, "limit")?.unwrap_or(200).min(500);
    let rx = glob_to_regex(pattern)?;
    let base = format!("{}/", sub.replace('\\', "/").trim_matches('/'));
    let mut matched: Vec<(std::time::SystemTime, String)> =
        collect_project_files(root, &sub, include_ignored, None)?
            .into_iter()
            .filter(|(_, rel, name)| {
                matches_glob(&rx, pattern, rel, name)
                    || rel
                        .strip_prefix(&base)
                        .is_some_and(|inner| rx.is_match(inner))
            })
            .map(|(path, rel, _)| {
                let modified = std::fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (modified, rel)
            })
            .collect();
    matched.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = matched.len();
    let mut content = if total == 0 {
        "(没有匹配的文件)".to_owned()
    } else {
        matched
            .iter()
            .take(limit)
            .map(|(_, rel)| rel.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    if total > limit {
        content.push_str(&format!(
            "\n\n[共 {total} 个文件，只列出最新的 {limit} 个。缩小模式或用更大的 limit]"
        ));
    }
    Ok(json!({ "content": content, "truncated": total > limit }))
}

fn grep_files(root: &Path, args: &Value) -> Result<Value> {
    let pattern = args["pattern"].as_str().context("缺少 pattern")?;
    ensure!(
        !pattern.is_empty() && pattern.len() <= 4096,
        "pattern 为空或过长"
    );
    let sub = project_relative(root, args["path"].as_str().unwrap_or("."))?;
    let context = args["context"].as_u64().unwrap_or(0);
    ensure!(context <= 10, "context 必须在 0–10 之间");
    let context = context as usize;
    let limit = optional_count(args, "limit")?.unwrap_or(100).min(100);
    let source = if args["literal"].as_bool().unwrap_or(false) {
        regex::escape(pattern)
    } else {
        pattern.to_owned()
    };
    let matcher = RegexBuilder::new(&source)
        .case_insensitive(args["ignoreCase"].as_bool().unwrap_or(false))
        .build()
        .context("无效的正则表达式（Rust regex 语法，不支持环视与反向引用）；按字面量搜索请设 literal: true")?;
    let include = match args["include"].as_str().filter(|s| !s.is_empty()) {
        Some(glob) => Some((glob, glob_to_regex(glob)?)),
        None => None,
    };
    let single = (sub != "." && !sub.is_empty())
        .then(|| resolve(root, &sub, false, &[]))
        .transpose()?
        .filter(|path| path.is_file());
    let files = match single {
        Some(path) => {
            let rel = sub.replace('\\', "/");
            let name = rel.rsplit('/').next().unwrap_or(&rel).to_owned();
            vec![(path, rel, name)]
        }
        None => collect_project_files(root, &sub, false, None)?,
    };
    let mut content = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    'files: for (path, rel, name) in files {
        if let Some((glob, rx)) = &include
            && !matches_glob(rx, glob, &rel, &name)
        {
            continue;
        }
        let Ok(Some(text)) = search_file_text(&path) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let mut printed = 0usize;
        for (index, line) in lines.iter().enumerate() {
            if !matcher.is_match(line) {
                continue;
            }
            if count == limit {
                truncated = true;
                break 'files;
            }
            count += 1;
            let to = (index + context + 1).min(lines.len());
            for (number, text) in lines
                .iter()
                .enumerate()
                .take(to)
                .skip(index.saturating_sub(context).max(printed))
            {
                content.push_str(&format!("{rel}:{}: {}\n", number + 1, clip_line(text, 500)));
            }
            printed = printed.max(to);
            if content.len() > PAGE_MAX_BYTES {
                truncated = true;
                break 'files;
            }
        }
    }
    if count == 0 {
        content.push_str("(没有匹配)");
    } else if truncated {
        content.push_str(&format!(
            "\n[已显示 {count} 处匹配并截断。缩小 path 或 include，或改用更精确的 pattern]"
        ));
    }
    Ok(json!({ "content": content, "matches": count, "truncated": truncated }))
}

pub async fn execute(task: &Task, name: &str, args: &Value) -> Result<Value> {
    execute_builtin(task, name, args).await
}

pub(crate) async fn execute_builtin(task: &Task, name: &str, args: &Value) -> Result<Value> {
    ensure!(task.spec.tools, "当前任务未启用项目工具");
    let root = Path::new(&task.workspace);
    crate::workspace_identity::verify_directory_policy(root)?;
    let (name, args) = canonical_call(name, args);
    let args = &args;

    match name {
        "ls" => list_directory(root, args),
        "glob" => glob_files(root, args),
        "grep" => grep_files(root, args),
        "read" => {
            let rel = args["path"].as_str().context("缺少 path")?;
            let path = resolve(root, rel, false, &[])?;
            let bytes = read_file_bytes(&path)?.context("文件不存在")?;
            ensure!(
                !is_image(&bytes),
                "{rel} 是图片文件；图片读取随图片通道接入（Sprint 07 S7-T6），当前只能读取文本"
            );
            let (text, lossy) = match String::from_utf8(bytes) {
                Ok(text) => (text, false),
                Err(error) => (String::from_utf8_lossy(error.as_bytes()).into_owned(), true),
            };
            let mut page = read_page(
                &text,
                optional_count(args, "offset")?,
                optional_count(args, "limit")?,
            )?;
            if lossy {
                page["note"] = json!("文件不是有效 UTF-8，已有损解码，无法解码的字节显示为 U+FFFD");
            }
            Ok(page)
        }
        "gitStatus" => execute_git_status(root, args).await,
        "todoPlan" => {
            let (title, items) = parse_todo_plan(args)?;
            set_session_todos(&task.run_id, items.clone());
            Ok(todo_response(title.as_deref(), &items))
        }
        "write" | "edit" => {
            ensure!(!task.spec.write_scopes.is_empty(), "当前任务无文件写入权限");
            let preview = preview_file_mutation_full(root, name, args, &task.spec.write_scopes)?;
            atomic_replace(&preview.target, &preview.after)?;
            let mut out = json!({
                "path": preview.display_path,
                "bytes": preview.after.len(),
                "diff": preview.diff
            });
            if name == "edit" {
                out["replacements"] = json!(preview.replacements);
            }
            Ok(out)
        }
        "bash" => crate::command_execution::execute(task, args).await,
        _ => bail!("未知工具：{name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Route, TaskSpec};

    fn test_task(workspace: &Path, scopes: Vec<String>) -> Task {
        Task {
            id: "task".into(),
            run_id: "run".into(),
            spec: TaskSpec {
                name: "worker".into(),
                role: "coder".into(),
                route_id: "route".into(),
                prompt: "work".into(),
                depends_on: vec![],
                write_scopes: scopes,
                tools: true,
                allow_commands: false,
                max_rounds: 2,
            },
            route: Route {
                id: "route".into(),
                name: "route".into(),
                base_url: "http://127.0.0.1".into(),
                model: "model".into(),
                protocol: None,
                max_tokens: 16,
                parallel_limit: 1,
                key_env: None,
            },
            workspace: workspace.to_string_lossy().into(),
            status: "queued".into(),
            output: String::new(),
            error: None,
            messages: vec![],
            usage: Value::Null,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn standalone_workspace_does_not_advertise_engine_exploration() {
        let task = test_task(Path::new("."), vec![]);
        assert!(
            definitions(&task)
                .iter()
                .all(|tool| tool["function"]["name"] != "explore_files")
        );
    }

    #[test]
    fn file_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        assert!(resolve(temp.path(), "../escape", false, &[]).is_err());
        assert!(resolve(temp.path(), ".env", false, &[]).is_err());
        assert!(resolve(temp.path(), "src/a.rs", true, &["src".into()]).is_ok());
        assert!(resolve(temp.path(), "src2/a.rs", true, &["src".into()]).is_err());
        assert!(resolve(temp.path(), "src/a.rs", true, &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_edit_preserves_executable_and_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("script");
        std::fs::write(&file, "original").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        atomic_replace(&file, b"updated").unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn write_scopes_and_change_keys_preserve_case() {
        let temp = tempfile::tempdir().unwrap();
        let scopes = ["Src".to_owned()];
        let (_, display, key) = change_target(temp.path(), "Src/ReadMe", &scopes).unwrap();
        assert_eq!(key, display);
        assert!(resolve(temp.path(), "src/ReadMe", true, &scopes).is_err());
    }

    async fn run(task: &Task, name: &str, args: Value) -> Result<Value> {
        execute(task, name, &args).await
    }

    fn content(value: &Value) -> &str {
        value["content"].as_str().unwrap()
    }

    #[tokio::test]
    async fn read_edit_glob_and_grep_work_end_to_end() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::create_dir_all(temp.path().join("target")).unwrap();
        std::fs::write(temp.path().join("target/ignored.rs"), "fn skip() {}\n").unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "fn alpha() {\r\n    let x = 1;\r\n}\r\nfn beta() {\r\n    let x = 1;\r\n}\r\n",
        )
        .unwrap();
        let task = test_task(temp.path(), vec!["src".into()]);

        let globbed = run(&task, "glob", json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        assert_eq!(content(&globbed), "src/lib.rs");

        let page = run(
            &task,
            "read",
            json!({"path": "src/lib.rs", "offset": 2, "limit": 2}),
        )
        .await
        .unwrap();
        assert!(content(&page).starts_with("2:     let x = 1;\n3: }\n"));
        assert!(content(&page).contains("offset=4"));
        assert_eq!(page["total_lines"], 6);

        let err = run(
            &task,
            "edit",
            json!({"path": "src/lib.rs", "edits": [{"oldText": "let x = 1;", "newText": "let x = 2;"}]}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("2, 5"),
            "expected line numbers 2, 5 in error: {err}"
        );

        let edited = run(
            &task,
            "edit",
            json!({"path": "src/lib.rs", "edits": [
                {"oldText": "fn alpha() {\n    let x = 1;\n}", "newText": "fn alpha() {\n    let x = 42;\n}"},
                {"oldText": "fn beta()", "newText": "fn gamma()"}
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(edited["replacements"], 2);
        assert!(
            edited["diff"]
                .as_str()
                .unwrap()
                .contains("+    let x = 42;")
        );
        let disk = std::fs::read_to_string(temp.path().join("src/lib.rs")).unwrap();
        assert_eq!(
            disk,
            "fn alpha() {\r\n    let x = 42;\r\n}\r\nfn gamma() {\r\n    let x = 1;\r\n}\r\n"
        );

        let searched = run(
            &task,
            "grep",
            json!({"pattern": "let x = \\d+", "include": "*.rs", "context": 1}),
        )
        .await
        .unwrap();
        assert_eq!(searched["matches"], 2);
        assert_eq!(
            content(&searched),
            "src/lib.rs:1: fn alpha() {\nsrc/lib.rs:2:     let x = 42;\nsrc/lib.rs:3: }\n\
             src/lib.rs:4: fn gamma() {\nsrc/lib.rs:5:     let x = 1;\nsrc/lib.rs:6: }\n"
        );
    }

    #[tokio::test]
    async fn read_pages_by_lines_and_bytes_and_decodes_lossily() {
        let temp = tempfile::tempdir().unwrap();
        let lines: String = (1..=2500).map(|i| format!("row {i}\n")).collect();
        std::fs::write(temp.path().join("many.txt"), lines).unwrap();
        std::fs::write(temp.path().join("wide.txt"), "x".repeat(60 * 1024)).unwrap();
        std::fs::write(temp.path().join("latin1.txt"), b"caf\xe9\n").unwrap();
        std::fs::write(temp.path().join("pic.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        let task = test_task(temp.path(), vec![]);

        let first = run(&task, "read", json!({"path": "many.txt"}))
            .await
            .unwrap();
        assert!(content(&first).contains("2000: row 2000\n"));
        assert!(!content(&first).contains("2001: "));
        assert!(content(&first).contains("2000 行上限") && content(&first).contains("offset=2001"));
        let rest = run(&task, "read", json!({"path": "many.txt", "offset": 2001}))
            .await
            .unwrap();
        assert!(content(&rest).starts_with("2001: row 2001\n"));
        assert!(content(&rest).ends_with("2500: row 2500\n"));
        let beyond = run(&task, "read", json!({"path": "many.txt", "offset": 2501})).await;
        assert!(beyond.unwrap_err().to_string().contains("共 2500 行"));

        let wide = run(&task, "read", json!({"path": "wide.txt"}))
            .await
            .unwrap();
        assert!(content(&wide).len() < 52 * 1024 && content(&wide).contains("超过 50 KB"));

        let latin1 = run(&task, "read", json!({"path": "latin1.txt"}))
            .await
            .unwrap();
        assert_eq!(content(&latin1), "1: caf\u{fffd}\n");
        assert!(latin1["note"].as_str().unwrap().contains("UTF-8"));

        let image = run(&task, "read", json!({"path": "pic.png"})).await;
        assert!(image.unwrap_err().to_string().contains("图片"));
    }

    #[tokio::test]
    async fn paths_accept_absolute_inside_and_refuse_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        std::fs::write(root.join(".env"), "TOKEN=1\n").unwrap();
        std::fs::write(root.join("id.pem"), "key\n").unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        let task = test_task(&root, vec!["*".into()]);

        let absolute = root.join("a.txt");
        let read = run(&task, "read", json!({"path": absolute.to_str().unwrap()}))
            .await
            .unwrap();
        assert_eq!(content(&read), "1: hello\n");
        let outside = std::env::temp_dir().join("coda-outside.txt");
        assert!(
            run(&task, "read", json!({"path": outside.to_str().unwrap()}))
                .await
                .is_err()
        );

        for path in [".env", "id.pem", ".ssh/config", ".git/config", ".env.local"] {
            assert!(
                run(&task, "read", json!({"path": path})).await.is_err(),
                "{path}"
            );
            let write = run(&task, "write", json!({"path": path, "content": "x"})).await;
            assert!(write.is_err(), "{path}");
        }
        let listed = run(&task, "ls", json!({})).await.unwrap();
        assert_eq!(content(&listed), "a.txt");
    }

    #[tokio::test]
    async fn edit_supports_replace_all_loose_match_bom_and_rejects_bad_input() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("doc.txt");
        let task = test_task(temp.path(), vec!["*".into()]);
        let edit = |edits: Value| run(&task, "edit", json!({"path": "doc.txt", "edits": edits}));

        std::fs::write(&file, "\u{feff}a = 1\r\nb = 1\r\n").unwrap();
        let all = edit(json!([{"oldText": "= 1", "newText": "= 2", "replaceAll": true}]))
            .await
            .unwrap();
        assert_eq!(all["replacements"], 2);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "\u{feff}a = 2\r\nb = 2\r\n"
        );

        // Smart quotes, a fullwidth digit and trailing spaces only match loosely; only the
        // matched bytes change, so the rest of each line, other edits and line endings stay.
        std::fs::write(
            &file,
            "说“hi”，（注）  \r\nkeep  \nnum ２：µ\r\nlast line   \r\nexact\r\n",
        )
        .unwrap();
        edit(json!([
            {"oldText": "说\"hi\"", "newText": "说'hey'"},
            {"oldText": "num 2", "newText": "num 3"},
            {"oldText": "last line\nexact", "newText": "last\nlines"},
            {"oldText": "keep", "newText": "kept"}
        ]))
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "说'hey'，（注）  \r\nkept  \nnum 3：µ\r\nlast\r\nlines\r\n"
        );
        // A loose match that covers only part of a ligature is not a match.
        std::fs::write(&file, "ﬁle\n").unwrap();
        let partial = edit(json!([{"oldText": "ile", "newText": "x"}])).await;
        assert!(partial.unwrap_err().to_string().contains("找不到"));
        edit(json!([{"oldText": "file", "newText": "doc"}]))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "doc\n");

        std::fs::write(&file, "one two three\n").unwrap();
        let overlap = edit(json!([
            {"oldText": "one two", "newText": "x"},
            {"oldText": "two three", "newText": "y"}
        ]))
        .await;
        assert!(overlap.unwrap_err().to_string().contains("重叠"));
        let missing = edit(json!([{"oldText": "four", "newText": "4"}])).await;
        assert!(missing.unwrap_err().to_string().contains("找不到"));
        let noop = edit(json!([{"oldText": "one", "newText": "one"}])).await;
        assert!(noop.unwrap_err().to_string().contains("没有改变"));
        let patch = run(
            &task,
            "edit",
            json!({"path": "doc.txt", "patch": "@@ -1 +1 @@"}),
        )
        .await;
        assert!(patch.unwrap_err().to_string().contains("patch"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one two three\n");
    }

    #[tokio::test]
    async fn ls_glob_and_grep_follow_the_contract() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("logs")).unwrap();
        std::fs::write(root.join(".gitignore"), "logs/\n").unwrap();
        std::fs::write(root.join("logs/run.log"), "needle\n").unwrap();
        std::fs::write(root.join("B.md"), "b\n").unwrap();
        std::fs::write(root.join("a.md"), "a\n").unwrap();
        std::fs::write(root.join("src/old.rs"), "let needle = 1;\n").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(root.join("src/deep/new.rs"), "a.b\naxb\n").unwrap();
        std::fs::write(root.join("src/blob.bin"), b"needle\0binary").unwrap();
        let task = test_task(root, vec![]);

        let listed = run(&task, "ls", json!({})).await.unwrap();
        assert_eq!(content(&listed), ".gitignore\na.md\nB.md\nlogs/\nsrc/");
        let limited = run(&task, "ls", json!({"limit": 2})).await.unwrap();
        assert!(content(&limited).starts_with(".gitignore\na.md\n\n[共 5 项"));

        let newest = run(&task, "glob", json!({"pattern": "*.rs"}))
            .await
            .unwrap();
        assert_eq!(content(&newest), "src/deep/new.rs\nsrc/old.rs");
        let relative = run(
            &task,
            "glob",
            json!({"pattern": "deep/*.rs", "path": "src"}),
        )
        .await
        .unwrap();
        assert_eq!(content(&relative), "src/deep/new.rs");
        let hidden = run(&task, "glob", json!({"pattern": "*.log"}))
            .await
            .unwrap();
        assert_eq!(content(&hidden), "(没有匹配的文件)");
        let ignored = run(
            &task,
            "glob",
            json!({"pattern": "*.log", "includeIgnored": true}),
        )
        .await
        .unwrap();
        assert_eq!(content(&ignored), "logs/run.log");

        let found = run(&task, "grep", json!({"pattern": "needle"}))
            .await
            .unwrap();
        assert_eq!(content(&found), "src/old.rs:1: let needle = 1;\n");
        let literal = run(&task, "grep", json!({"pattern": "a.b", "literal": true}))
            .await
            .unwrap();
        assert_eq!(content(&literal), "src/deep/new.rs:1: a.b\n");
        let regex = run(
            &task,
            "grep",
            json!({"pattern": "A.B", "ignoreCase": true, "limit": 1}),
        )
        .await
        .unwrap();
        assert_eq!(regex["matches"], 1);
        assert_eq!(regex["truncated"], true);
        let single = run(
            &task,
            "grep",
            json!({"pattern": "x", "path": "src/deep/new.rs"}),
        )
        .await
        .unwrap();
        assert_eq!(content(&single), "src/deep/new.rs:2: axb\n");
        let invalid = run(&task, "grep", json!({"pattern": "(?=a)"})).await;
        assert!(invalid.unwrap_err().to_string().contains("literal"));
        assert!(
            run(&task, "grep", json!({"pattern": "a", "context": 11}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn todo_plan_replaces_the_list_and_reads_legacy_todo_write() {
        let temp = tempfile::tempdir().unwrap();
        let mut task = test_task(temp.path(), vec![]);
        task.run_id = format!("todo-{}", uuid::Uuid::new_v4());
        let plan = run(
            &task,
            "todoPlan",
            json!({"title": "Ship", "items": [
                {"content": "design", "status": "completed"},
                {"content": "build", "status": "inProgress"},
                {"id": "2", "content": "test", "status": "pending"},
                {"content": "skip", "status": "cancelled"}
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(plan["title"], "Ship");
        assert_eq!(plan["summary"]["inProgress"], 1);
        let ids: Vec<_> = todos_for_run(&task.run_id)
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["1", "2", "2_3", "4"]);
        assert!(
            run(
                &task,
                "todoPlan",
                json!({"items": [{"content": "x", "status": "done"}]})
            )
            .await
            .is_err()
        );

        let legacy = run(
            &task,
            "todo_write",
            json!({"todos": [{"id": "a", "content": "old", "status": "in_progress"}]}),
        )
        .await
        .unwrap();
        assert_eq!(legacy["items"][0]["status"], "inProgress");
        assert_eq!(todos_for_run(&task.run_id)[0].status, "inProgress");
        clear_todo_cache_for_run(&task.run_id);
    }

    #[test]
    fn legacy_calls_map_to_the_new_contract() {
        let (name, args) = canonical_call(
            "read_file",
            &json!({"path": "a.rs", "start_line": 3, "end_line": 7}),
        );
        assert_eq!(
            (name, args),
            ("read", json!({"path": "a.rs", "offset": 3, "limit": 5}))
        );
        let (name, args) = canonical_call(
            "edit_file",
            &json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
        );
        assert_eq!(name, "edit");
        assert_eq!(
            args,
            json!({"path": "a.rs", "edits": [{"oldText": "x", "newText": "y", "replaceAll": false}]})
        );
        let (name, args) = canonical_call(
            "search_files",
            &json!({"query": "q", "is_regex": false, "file_pattern": "*.rs", "max_results": 5}),
        );
        assert_eq!(
            (name, args),
            (
                "grep",
                json!({"pattern": "q", "literal": true, "include": "*.rs", "limit": 5})
            )
        );
        let (name, args) = canonical_call("run_command", &json!({"command": "ls"}));
        assert_eq!(
            (name, args),
            ("bash", json!({"command": "ls", "timeout": 30}))
        );
        assert_eq!(canonical_call("gitStatus", &json!({})).0, "gitStatus");
        assert_eq!(canonical_call("todo_read", &json!({})).0, "todo_read");
    }
}
