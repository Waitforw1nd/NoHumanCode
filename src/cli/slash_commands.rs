//! Commands shown by /help and the interactive completion menu.
pub(super) struct SlashCommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub description: &'static str,
    pub requires_args: bool,
}

macro_rules! cmd {
    ($name:literal, $aliases:expr, $usage:literal, $description:literal, $required:literal) => {
        SlashCommandSpec {
            name: $name,
            aliases: $aliases,
            usage: $usage,
            description: $description,
            requires_args: $required,
        }
    };
}

pub(super) const COMMANDS: &[SlashCommandSpec] = &[
    cmd!(
        "help",
        &["h", "?"],
        "/help",
        "Show the command reference",
        false
    ),
    cmd!(
        "sessions",
        &[],
        "/sessions",
        "List recent project conversations",
        false
    ),
    cmd!(
        "resume",
        &[],
        "/resume [id|title]",
        "Find and switch to a saved conversation",
        false
    ),
    cmd!(
        "rename",
        &[],
        "/rename <title>",
        "Rename the active conversation",
        true
    ),
    cmd!("new", &["clear"], "/new", "Start a new conversation", false),
    cmd!(
        "fork",
        &[],
        "/fork [title]",
        "Branch the conversation history",
        false
    ),
    cmd!(
        "status",
        &[],
        "/status",
        "Show workspace, model and cumulative usage",
        false
    ),
    cmd!(
        "plan",
        &[],
        "/plan [on|off|request]",
        "Switch planning mode or plan a request",
        false
    ),
    cmd!(
        "permissions",
        &[],
        "/permissions",
        "Show active permissions and tool access",
        false
    ),
    cmd!(
        "context",
        &[],
        "/context",
        "Estimate the current context window usage",
        false
    ),
    cmd!(
        "review",
        &[],
        "/review [--base <branch>] [focus]",
        "Review changes with read-only tools",
        false
    ),
    cmd!(
        "diff",
        &[],
        "/diff [--all|--staged|--base <ref>] [path]",
        "Inspect workspace changes or a file diff",
        false
    ),
    cmd!(
        "goal",
        &[],
        "/goal [<objective> [--rounds N] | continue [--rounds N] | stop | cancel]",
        "Set, view or continue the session goal",
        false
    ),
    cmd!(
        "jobs",
        &[],
        "/jobs [command]",
        "Manage exploration jobs",
        false
    ),
    cmd!(
        "todos",
        &["todo"],
        "/todos",
        "Show the active checklist",
        false
    ),
    cmd!(
        "checkpoint",
        &[],
        "/checkpoint",
        "Save a workspace checkpoint",
        false
    ),
    cmd!(
        "checkpoints",
        &[],
        "/checkpoints",
        "List durable checkpoints",
        false
    ),
    cmd!(
        "restore",
        &[],
        "/restore <id>",
        "Restore a checkpoint",
        true
    ),
    cmd!(
        "undo",
        &[],
        "/undo",
        "Restore the most recent file edits",
        false
    ),
    cmd!(
        "compact",
        &[],
        "/compact",
        "Compact the active message history",
        false
    ),
    cmd!(
        "mcp",
        &[],
        "/mcp [list [--probe]|login <server>]",
        "Inspect MCP servers or sign in",
        false
    ),
    cmd!(
        "route",
        &["routes"],
        "/route [id]",
        "Show or switch the provider route",
        false
    ),
    cmd!("model", &[], "/model <name>", "Choose a model", true),
    cmd!(
        "auto",
        &[],
        "/auto",
        "Toggle automatic approval for this session",
        false
    ),
    cmd!(
        "copy",
        &[],
        "/copy [N]",
        "Copy a recent assistant reply",
        false
    ),
    cmd!(
        "export",
        &[],
        "/export [file]",
        "Export the conversation as Markdown",
        false
    ),
    cmd!(
        "init",
        &[],
        "/init [--force]",
        "Draft project instructions",
        false
    ),
    cmd!(
        "exit",
        &["quit", "q"],
        "/exit",
        "Leave the workbench",
        false
    ),
];

pub(super) fn matching(input: &str) -> Vec<&'static SlashCommandSpec> {
    let Some(query) = input.strip_prefix('/') else {
        return Vec::new();
    };
    if query.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    let query = query.to_ascii_lowercase();
    let mut hits = Vec::new();
    for cmd in COMMANDS {
        let rank = if cmd.name == query || cmd.aliases.contains(&query.as_str()) {
            0
        } else if cmd.name.starts_with(&query) {
            1
        } else if cmd.aliases.iter().any(|name| name.starts_with(&query)) {
            2
        } else if cmd.name.contains(&query) || cmd.aliases.iter().any(|name| name.contains(&query))
        {
            3
        } else {
            continue;
        };
        hits.push((rank, cmd));
    }
    hits.sort_by_key(|(rank, _)| *rank);
    hits.into_iter().take(8).map(|(_, cmd)| cmd).collect()
}

pub(super) fn print_help() {
    println!("\x1b[1mREPL Slash Commands:\x1b[0m");
    for cmd in COMMANDS {
        let aliases = if cmd.aliases.is_empty() {
            String::new()
        } else {
            format!(" (/{})", cmd.aliases.join(", /"))
        };
        println!(
            "  \x1b[36m{:<36}\x1b[0m {}{}",
            cmd.usage, cmd.description, aliases
        );
    }
    println!("Tip: Reference files with @path or @dir/; end a line with \\ for multiline input.");
}
