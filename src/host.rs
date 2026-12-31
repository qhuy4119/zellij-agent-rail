//! Side effects the rail asks Zellij to perform.
//!
//! State logic in `model` only queues `HostAction`s; the plugin entry point
//! drains and executes them after each event. This keeps every decision
//! (what to focus, what to mark seen, when to arm a timer) testable without
//! a Zellij host.

use zellij_tile::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    MarkSeen {
        session: String,
        pane_id: PaneId,
    },
    /// Mark every pane of this session and of every session in the
    /// attention snapshot seen.
    MarkAllSeen,
    ToggleMute {
        session: String,
        pane_id: PaneId,
    },
    ToggleWatch {
        session: String,
        pane_id: PaneId,
    },
    /// End another session, with everything running in it, and delete its
    /// saved state so it cannot be resurrected.
    DeleteSession(String),
    /// End this rail's own session `name`, first moving the user to
    /// `switch_to` when there is another session. Its saved state stays:
    /// the rail ends with the session and cannot delete it afterwards.
    CloseOwnSession {
        name: String,
        switch_to: Option<String>,
    },
    /// Start Zellij's own prompt for renaming this session.
    StartRename,
    FocusTerminal(u32),
    FocusPlugin(u32),
    FocusSessionPane {
        session: String,
        pane_id: PaneId,
    },
    /// Attach to a running session.
    SwitchSession(String),
    /// Request a `Timer` event after this many milliseconds.
    ArmTimer(u32),
    SetSelectable(bool),
    /// Read the machine's session list. Zellij answers with a
    /// `SessionUpdate` that, unlike its broadcasts, includes the other
    /// running sessions as they are now.
    RefreshSessionList,
    /// Show a live preview in the rail's pane, or remove it (`None`).
    SetPreview(Option<PreviewView>),
}

/// A live view of an agent's pane drawn inside the rail. The only way to
/// build one is `PreviewView::new`, which makes it view-only and forbids
/// resizing: Zellij otherwise resizes the viewed pane to the view's size
/// (a rail-wide column) and lets the view forward input to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewView(LiveView);

impl PreviewView {
    /// A view of `pane_id` in the local session `session`, drawn at the
    /// given cells of the rail's pane.
    pub fn new(
        session: &str,
        pane_id: PaneId,
        x: usize,
        y: usize,
        cols: usize,
        rows: usize,
    ) -> PreviewView {
        PreviewView(LiveView {
            target: PaneAddress::local(session, pane_id),
            x,
            y,
            cols,
            rows,
            resize_allowed: Some(false),
            view_only: true,
        })
    }

    pub fn live_view(&self) -> &LiveView {
        &self.0
    }
}

/// The result of a host call that the rail has to know about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostReply {
    SessionDeleted {
        name: String,
        result: Result<(), String>,
    },
    /// An action failed, worded for the user.
    Failed(String),
}

pub fn perform(action: HostAction) -> Option<HostReply> {
    match action {
        HostAction::DeleteSession(name) => {
            let result = delete_session(&name);
            return Some(HostReply::SessionDeleted { name, result });
        }
        HostAction::CloseOwnSession { name, switch_to } => {
            if let Some(other) = switch_to {
                switch_session(Some(&other));
            }
            if let Err(error) = kill_sessions(&[&name]) {
                return Some(HostReply::Failed(format!("close {name} failed: {error}")));
            }
        }
        HostAction::StartRename => switch_to_input_mode(&InputMode::RenameSession),
        HostAction::MarkSeen { session, pane_id } => mark_session_pane_seen(&session, pane_id),
        HostAction::MarkAllSeen => mark_all_seen(None),
        HostAction::ToggleMute { session, pane_id } => toggle_session_pane_mute(&session, pane_id),
        HostAction::ToggleWatch { session, pane_id } => {
            toggle_session_pane_watch(&session, pane_id)
        }
        HostAction::FocusTerminal(id) => focus_terminal_pane(id, false, false),
        HostAction::FocusPlugin(id) => focus_plugin_pane(id, false, false),
        HostAction::FocusSessionPane { session, pane_id } => focus_session_pane(&session, pane_id),
        HostAction::SwitchSession(name) => switch_session(Some(&name)),
        HostAction::ArmTimer(ms) => set_timeout(f64::from(ms) / 1000.0),
        HostAction::SetSelectable(selectable) => set_selectable(selectable),
        // The returned snapshot is not used: the same data arrives as a
        // SessionUpdate event, which is where sessions are ingested.
        HostAction::RefreshSessionList => {
            let _ = get_session_list();
        }
        HostAction::SetPreview(view) => set_live_view(view.map(|view| view.0)),
    }
    None
}

/// End session `name` and delete its saved state. The session list is read
/// afresh first, since the rail's own can be behind.
fn delete_session(name: &str) -> Result<(), String> {
    match delete_plan(name, &get_session_list())? {
        DeletePlan::KillFirst => kill_sessions(&[name])?,
        DeletePlan::SavedStateOnly => {}
    }
    let Err(error) = delete_dead_session(name) else {
        return Ok(());
    };
    // A session that never saved its state has none to delete.
    match delete_plan(name, &get_session_list()) {
        Err(reason) if reason == NOT_FOUND => Ok(()),
        _ => Err(error),
    }
}

const NOT_FOUND: &str = "no such session";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeletePlan {
    KillFirst,
    /// The session ended meanwhile; only its saved state is left.
    SavedStateOnly,
}

/// How to delete session `name`, given a session list read just before, or
/// why it must not be deleted. A failed read deletes nothing, and the
/// session this rail runs in is never deleted this way.
pub fn delete_plan(
    name: &str,
    sessions: &Result<SessionListSnapshot, String>,
) -> Result<DeletePlan, String> {
    let snapshot = sessions
        .as_ref()
        .map_err(|error| format!("could not read the session list: {error}"))?;
    if let Some(live) = snapshot.live_sessions.iter().find(|s| s.name == name) {
        return if live.is_current_session {
            Err("it is the current session".to_string())
        } else {
            Ok(DeletePlan::KillFirst)
        };
    }
    if snapshot
        .resurrectable_sessions
        .iter()
        .any(|(exited, _)| exited == name)
    {
        return Ok(DeletePlan::SavedStateOnly);
    }
    Err(NOT_FOUND.to_string())
}

/// Wall-clock time in Unix milliseconds. Zellij provides WASI clocks to
/// plugins, so this is the same clock attention timestamps use.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
