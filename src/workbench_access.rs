//! The CLI's persistent session mode and exact ordinary-turn authority.
use crate::domain::{ChatTurnError, SendChatTurn, SessionId, TaskSpec};
use crate::project_config::ProjectConfig;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum WorkbenchMode {
    Act,
    Plan,
    Review { resume_plan: bool },
    StandaloneReview,
    Init,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnAccess {
    pub role: String,
    pub write_scopes: Vec<String>,
    pub allow_commands: bool,
}

impl TurnAccess {
    pub fn from_spec(spec: &TaskSpec) -> Self {
        Self {
            role: spec.role.clone(),
            write_scopes: spec.write_scopes.clone(),
            allow_commands: spec.allow_commands,
        }
    }
    pub fn apply(&self, spec: &mut TaskSpec) {
        spec.role.clone_from(&self.role);
        spec.write_scopes.clone_from(&self.write_scopes);
        spec.allow_commands = self.allow_commands;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionAccess {
    pub act: TurnAccess,
    pub plan: bool,
}

impl SessionAccess {
    pub fn from_project(config: &ProjectConfig) -> Self {
        Self {
            act: TurnAccess {
                role: "autonomous coding agent".into(),
                write_scopes: config.write_scopes.clone(),
                allow_commands: config.allow_commands,
            },
            plan: false,
        }
    }
    fn inherited(spec: &TaskSpec) -> Self {
        Self {
            act: TurnAccess::from_spec(spec),
            plan: false,
        }
    }
    pub fn turn(&self, mode: WorkbenchMode) -> Result<TurnAccess> {
        let (role, scopes) = match mode {
            WorkbenchMode::Act => return Ok(self.act.clone()),
            WorkbenchMode::Plan => ("read-only planner", vec![]),
            WorkbenchMode::Review { .. } | WorkbenchMode::StandaloneReview => {
                ("read-only reviewer", vec![])
            }
            WorkbenchMode::Init
                if crate::approval::within_write_scopes("AGENTS.md", &self.act.write_scopes)
                    && !self.plan =>
            {
                ("project instructions author", vec!["AGENTS.md".to_owned()])
            }
            WorkbenchMode::Init => return Err(ChatTurnError::InvalidInput.into()),
        };
        Ok(TurnAccess {
            role: role.into(),
            write_scopes: scopes,
            allow_commands: false,
        })
    }
    pub(crate) fn transition(&mut self, mode: WorkbenchMode) {
        self.plan = matches!(
            mode,
            WorkbenchMode::Plan | WorkbenchMode::Review { resume_plan: true }
        );
    }
    pub(crate) fn save(&self, db: &Connection, session: &SessionId) -> Result<()> {
        db.execute("INSERT INTO config(id,value) VALUES (?1,?2) ON CONFLICT(id) DO UPDATE SET value=excluded.value",
            params![format!("workbench-mode:{}",session.0),serde_json::to_string(self)?])?;
        Ok(())
    }
    pub(crate) fn read(db: &Connection, session: &SessionId) -> Result<Option<Self>> {
        let raw: Option<String> = db
            .query_row(
                "SELECT value FROM config WHERE id=?1",
                [format!("workbench-mode:{}", session.0)],
                |r| r.get(0),
            )
            .optional()?;
        raw.map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(Into::into)
    }
    pub(crate) fn for_previous(
        db: &Connection,
        session: &SessionId,
        spec: &TaskSpec,
    ) -> Result<Self> {
        Ok(Self::read(db, session)?.unwrap_or_else(|| Self::inherited(spec)))
    }
}

pub(crate) fn continuation(
    db: &Connection,
    cmd: &SendChatTurn,
    previous: &TaskSpec,
    requested: Option<WorkbenchMode>,
) -> Result<(TurnAccess, SessionAccess, bool)> {
    let saved = SessionAccess::read(db, &cmd.session_id)?;
    let managed = saved.is_some() || requested.is_some();
    let mut state = saved.unwrap_or_else(|| SessionAccess::inherited(previous));
    let mode = requested.unwrap_or(if state.plan {
        WorkbenchMode::Plan
    } else {
        WorkbenchMode::Act
    });
    let access = state.turn(mode)?;
    // Generic callers inherit the real predecessor. A string supplied as "role"
    // never selects a CLI mode or restores capabilities.
    if cmd.role.as_ref().is_some_and(|v| *v != access.role)
        || cmd
            .write_scopes
            .as_ref()
            .is_some_and(|v| *v != access.write_scopes)
        || cmd
            .allow_commands
            .is_some_and(|v| v != access.allow_commands)
    {
        return Err(ChatTurnError::InvalidInput.into());
    }
    state.transition(mode);
    Ok((access, state, managed))
}
