use super::*;
use crate::store::Store;

#[derive(Serialize, Default)]
pub struct WorkspaceServers {
    pub servers: Vec<ServerInfo>,
    pub issues: Vec<String>,
}

#[derive(Serialize)]
pub struct ServerInfo {
    pub name: String,
    pub transport: &'static str,
    pub source: &'static str,
    pub target: String,
    pub enabled: bool,
    pub status: String,
    pub authentication: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<&'static str>,
}

pub fn inspect_workspace_servers(
    store: Option<&Store>,
    workspace: &Path,
) -> Result<WorkspaceServers> {
    inspect_workspace_credentials(workspace, |key| match store {
        Some(store) => store.secret(key),
        None => Ok(None),
    })
}

/// Only the OAuth grant check needs a credential reader. No connections are made here.
pub fn inspect_workspace_credentials(
    workspace: &Path,
    mut credential: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<WorkspaceServers> {
    let mut report = WorkspaceServers::default();
    let active = load_servers(workspace).unwrap_or_default();
    let http = http_registry::servers(workspace);
    if let Some(raw) = std::env::var_os(http_registry::REGISTRY_ENV)
        && raw.to_str().is_none_or(|value| {
            value.len() > MAX_CONFIG_BYTES as usize
                || serde_json::from_str::<Vec<Value>>(value).is_err()
        })
    {
        report
            .issues
            .push("CODA_MCP_HTTP_SERVERS must be a JSON array within 256 KiB".into());
    }
    let mut locals = Vec::new();
    for source in [".mcp.json", ".coda/mcp.json"] {
        let path = workspace.join(source);
        if source == ".coda/mcp.json" && !is_safe_dir(&workspace.join(".coda")) {
            continue;
        }
        if let Err(error) = std::fs::symlink_metadata(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                report.issues.push(format!("{source} unreadable"));
            }
            continue;
        }
        match read_config_file(&path) {
            Ok(config) => {
                locals.extend(config.mcp_servers.into_iter().map(|(n, c)| (source, n, c)))
            }
            Err(_) => report
                .issues
                .push(format!("Invalid or unsafe MCP configuration: {source}")),
        }
    }
    for (index, (source, name, config)) in locals.iter().enumerate() {
        let prefix = format!("{}__", sanitize_name(name));
        let status = if locals.iter().skip(index + 1).any(|(_, n, _)| n == name) {
            "overridden by .coda/mcp.json"
        } else if config.disabled {
            "disabled"
        } else if http
            .keys()
            .any(|host| prefix.starts_with(&format!("{host}__")))
        {
            "shadowed by HTTP namespace"
        } else if matches!(active.get(name), Some(ServerConfig::Stdio(_))) {
            "enabled"
        } else {
            "invalid configuration"
        };
        report.servers.push(ServerInfo {
            name: name.clone(),
            transport: "stdio",
            source,
            target: config.command.clone(),
            status: status.into(),
            enabled: status == "enabled",
            authentication: "none",
            tool_count: None,
            probe: None,
        });
    }
    for (name, config) in http {
        let authentication = if let Some(oauth) = &config.oauth {
            let binding = oauth::Binding::new(workspace, &name, &config.url, oauth)?;
            match credential(&binding.storage_key()?) {
                Ok(Some(s)) if oauth::session::usable_for_login(&s) => "OAuth authorized",
                Ok(_) => "OAuth login required",
                Err(_) => "OAuth credential unreadable",
            }
        } else if config.bearer_env.is_some() {
            if config.bearer().is_ok() {
                "Bearer ready"
            } else {
                "Bearer missing or invalid"
            }
        } else {
            "none"
        };
        report.servers.push(ServerInfo {
            name,
            transport: "http",
            source: "CODA_MCP_HTTP_SERVERS",
            target: config.url.to_string(),
            enabled: true,
            status: "enabled".into(),
            authentication,
            tool_count: None,
            probe: None,
        });
    }
    Ok(report)
}

pub async fn probe_workspace_servers(
    store: Option<Arc<Store>>,
    workspace: &Path,
    report: &mut WorkspaceServers,
) -> Result<()> {
    let available_store = store.is_some();
    let pool = store.map(McpPool::with_store).unwrap_or_default();
    let cwd = clean_workspace_cwd(workspace)?;
    let active = pool.servers(&cwd)?;
    for row in report.servers.iter_mut().filter(|s| s.enabled) {
        if !available_store && row.authentication.starts_with("OAuth ") {
            row.probe = Some(if row.authentication == "OAuth authorized" {
                "credential store unavailable"
            } else {
                "OAuth login required"
            });
            continue;
        }
        let Some(config) = active.get(&row.name) else {
            continue;
        };
        let entry = pool.entry("cli-probe", &cwd, &row.name, config)?;
        let mut slot = entry.connection.lock().await;
        match entry.connect(&mut slot).await {
            Ok(connection) => {
                row.tool_count = Some(connection.definitions.len());
                row.probe = Some("connected");
                *slot = Some(connection);
            }
            Err(_) => row.probe = Some("handshake failed"),
        }
    }
    pool.close().await;
    Ok(())
}
