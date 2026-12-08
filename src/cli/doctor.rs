use super::{Failure, resolve_user_data_dir};
use anyhow::{Result, ensure};
use clap::Args;
use coda::{
    domain::Settings,
    mcp::{self, WorkspaceServers},
    store::{SCHEMA_VERSION, Store},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Args)]
pub struct DoctorArgs {
    #[arg(long)]
    pub dir: Option<PathBuf>,
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
}

#[derive(Args)]
pub struct McpListArgs {
    #[arg(long)]
    pub dir: Option<PathBuf>,
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    /// Connect to enabled servers and count the tools they actually advertise.
    #[arg(long)]
    pub probe: bool,
}

fn directories(data: Option<PathBuf>, workspace: Option<PathBuf>) -> Result<(PathBuf, PathBuf)> {
    Ok((
        resolve_user_data_dir(data),
        match workspace {
            Some(path) => path,
            None => std::env::current_dir()?,
        },
    ))
}

fn readonly_database(data: &Path) -> Result<Option<Connection>> {
    let path = data.join("coda.sqlite3");
    let path = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut url = reqwest::Url::from_file_path(&path)
        .map_err(|_| anyhow::anyhow!("Invalid database path"))?;
    // A readonly SQLite connection may otherwise create -wal/-shm on a clean database.
    // Use the live WAL index only when both sidecars already exist.
    let wal = data.join("coda.sqlite3-wal");
    if wal.try_exists()? {
        ensure!(
            data.join("coda.sqlite3-shm").try_exists()?,
            "WAL index unavailable for read-only inspection"
        );
        url.set_query(Some("mode=ro"));
    } else {
        url.set_query(Some("mode=ro&immutable=1"));
    }
    Connection::open_with_flags(
        url.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map(Some)
    .map_err(Into::into)
}

fn secret(db: Option<&Connection>, key: &str) -> Result<Option<String>> {
    let Some(db) = db else { return Ok(None) };
    let blob: Option<Vec<u8>> = db
        .query_row("SELECT value FROM secrets WHERE id=?1", [key], |r| r.get(0))
        .optional()?;
    blob.map(|b| Ok(String::from_utf8(coda::secrets::open(&b)?)?))
        .transpose()
}

fn lock_state(data: &Path) -> &'static str {
    match fs::File::open(data.join("instance.lock")) {
        Ok(file) => match file.try_lock_shared() {
            Ok(()) => "idle",
            Err(std::fs::TryLockError::WouldBlock) => "active",
            Err(std::fs::TryLockError::Error(_)) => "unavailable",
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => "absent",
        Err(_) => "unavailable",
    }
}

fn instructions(path: &Path) -> &'static str {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "absent",
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            use io::Read;
            let mut bytes = Vec::new();
            let read =
                fs::File::open(path).and_then(|f| f.take(16 * 1024 + 4).read_to_end(&mut bytes));
            if read.is_err() {
                "unreadable"
            } else if let Err(err) = std::str::from_utf8(&bytes)
                && (err.error_len().is_some() || bytes.len() < 16 * 1024 + 4)
            {
                "invalid UTF-8"
            } else if meta.len() > 16 * 1024 {
                "truncated at 16 KiB by runtime"
            } else {
                "readable"
            }
        }
        Ok(_) => "unsupported file type",
        Err(_) => "unreadable",
    }
}

fn db_report(db: &Connection) -> Result<Value> {
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let integrity: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    let schema = match version.cmp(&SCHEMA_VERSION) {
        std::cmp::Ordering::Less => "migration needed",
        std::cmp::Ordering::Greater => "newer than CLI",
        std::cmp::Ordering::Equal => "current",
    };
    let interrupted = db
        .query_row(
            "SELECT count(*) FROM tasks WHERE json_extract(value,'$.status')='interrupted'",
            [],
            |r| r.get::<_, u64>(0),
        )
        .ok();
    let mut routes = Vec::new();
    let config = db
        .query_row("SELECT value FROM config WHERE id='settings'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional();
    let configuration = match config {
        Ok(Some(raw)) => match serde_json::from_str::<Settings>(&raw) {
            Err(_) => "invalid settings",
            Ok(settings) => {
                for route in &settings.routes {
                    let env_ready = route
                        .key_env
                        .as_ref()
                        .and_then(|name| std::env::var(name).ok())
                        .is_some_and(|s| !s.trim().is_empty());
                    let stored =
                        secret(Some(db), &format!("route::{}", route.id)).and_then(|s| match s {
                            Some(_) => Ok(s),
                            None => secret(Some(db), &route.id),
                        });
                    let credential = match stored {
                        Ok(Some(s)) if !s.trim().is_empty() => "readable",
                        Ok(_) => "absent",
                        Err(_) => "unreadable",
                    };
                    routes.push(json!({"id":route.id,"model":route.model,"stored_credential":credential,"environment_ready":env_ready}));
                }
                if settings.validate().is_ok() {
                    "valid"
                } else {
                    "invalid settings"
                }
            }
        },
        Ok(None) => "not configured",
        Err(_) => "unavailable",
    };
    Ok(
        json!({"state":"present","schema_version":version,"expected_schema":SCHEMA_VERSION,
        "schema":schema,"integrity":if integrity=="ok" {"ok"} else {"failed"},
        "interrupted_tasks":interrupted,"configuration":configuration,"routes":routes}),
    )
}

fn emit<T: Serialize>(value: &T, json_output: bool) -> Result<(), Failure> {
    let s = if json_output {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    };
    println!(
        "{}",
        s.map_err(|e| Failure::custom("serialization", e.to_string()))?
    );
    Ok(())
}

pub(super) async fn run(
    data: Option<PathBuf>,
    workspace: Option<PathBuf>,
    args: DoctorArgs,
    json_output: bool,
) -> Result<(), Failure> {
    let (data, workspace) = directories(args.data_dir.or(data), args.dir.or(workspace))
        .map_err(|e| Failure::custom("invalid_directory", e.to_string()))?;
    let db = readonly_database(&data);
    let database = match &db {
        Ok(Some(conn)) => db_report(conn).unwrap_or_else(|_| json!({"state":"unreadable"})),
        Ok(None) => json!({"state":"absent"}),
        Err(_) => json!({"state":"unreadable"}),
    };
    let conn = db.as_ref().ok().and_then(Option::as_ref);
    let servers = mcp::inspect_workspace_credentials(&workspace, |key| secret(conn, key))
        .map_err(|e| Failure::custom("mcp_inspection", e.to_string()))?;
    let git = coda::git_diff::version(&workspace).await;
    emit(
        &json!({"version":env!("CARGO_PKG_VERSION"),"platform":std::env::consts::OS,"architecture":std::env::consts::ARCH,
        "data_dir":data,"instance_lock":lock_state(&data),"database":database,
        "workspace":workspace,"workspace_exists":workspace.is_dir(),"git":git,
        "instructions":{"AGENTS.md":instructions(&workspace.join("AGENTS.md")),"CLAUDE.md":instructions(&workspace.join("CLAUDE.md"))},"mcp":servers}),
        json_output,
    )
}

pub(super) fn print_servers(report: &WorkspaceServers, json_output: bool) -> Result<(), Failure> {
    if json_output {
        return emit(report, true);
    }
    for issue in &report.issues {
        eprintln!("{issue}");
    }
    if report.servers.is_empty() {
        println!("No MCP servers registered in this workspace.");
    }
    for s in &report.servers {
        println!(
            "{}  [{}]  {}  {}  {}  ({})  {}{}",
            s.name,
            s.transport,
            s.status,
            s.authentication,
            s.target,
            s.source,
            s.probe.unwrap_or(""),
            s.tool_count
                .map(|n| format!(": {n} tools"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

pub(super) async fn list(
    data: Option<PathBuf>,
    workspace: Option<PathBuf>,
    args: McpListArgs,
    json_output: bool,
) -> Result<(), Failure> {
    let work = async {
        let (data, workspace) = directories(args.data_dir.or(data), args.dir.or(workspace))?;
        ensure!(workspace.is_dir(), "MCP workspace does not exist");
        let db = readonly_database(&data)?;
        let mut report =
            mcp::inspect_workspace_credentials(&workspace, |key| secret(db.as_ref(), key))?;
        drop(db);
        if args.probe {
            let needs_store = report
                .servers
                .iter()
                .any(|s| s.enabled && s.authentication == "OAuth authorized");
            let store = if needs_store {
                match Store::open(&data.join("coda.sqlite3")) {
                    Ok(store) => Some(Arc::new(store)),
                    Err(_) => {
                        report.issues.push("OAuth probe needs access to the credential store; other servers can still be probed.".into());
                        None
                    }
                }
            } else {
                None
            };
            mcp::probe_workspace_servers(store, &workspace, &mut report).await?;
        }
        Ok::<_, anyhow::Error>(report)
    }
    .await
    .map_err(|e| Failure::custom("mcp_inspection", e.to_string()))?;
    print_servers(&work, json_output)
}
