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
    /// Delete an exited session's saved state. Zellij does not check that
    /// the session is exited, so the rail checks a fresh session list
    /// first (`delete_refusal`) and refuses a session that is running.
    DeleteDeadSession(String),
    FocusTerminal(u32),
    FocusPlugin(u32),
    FocusSessionPane {
        session: String,
        pane_id: PaneId,
    },
    /// Attach to a running session, or resurrect an exited one.
    SwitchSession(String),
    /// Request a `Timer` event after this many milliseconds.
    ArmTimer(u32),
    SetSelectable(bool),
    /// Read the machine's session list. Zellij answers with a
    /// `SessionUpdate` that, unlike its broadcasts, includes the other
    /// running sessions and the resurrectable ones as they are now.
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
}

pub fn perform(action: HostAction) -> Option<HostReply> {
    match action {
        HostAction::DeleteDeadSession(name) => {
            let result = match delete_refusal(&name, &get_session_list()) {
                Some(reason) => Err(reason),
                None => delete_dead_session(&name),
            };
            return Some(HostReply::SessionDeleted { name, result });
        }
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

/// Why the saved state of session `name` must not be deleted, given a
/// session list read just before the delete, or `None` when it may be.
/// Zellij deletes whatever saved state the name has, also a running
/// session's, and the rail's own lists can be behind a session that was
/// just resurrected elsewhere. So only a session the read lists as exited
/// and not as running is deleted; a failed read deletes nothing.
pub fn delete_refusal(
    name: &str,
    sessions: &Result<SessionListSnapshot, String>,
) -> Option<String> {
    let snapshot = match sessions {
        Ok(snapshot) => snapshot,
        Err(error) => return Some(format!("could not read the session list: {error}")),
    };
    if snapshot.live_sessions.iter().any(|s| s.name == name) {
        return Some("it is running".to_string());
    }
    if !snapshot
        .resurrectable_sessions
        .iter()
        .any(|(exited, _)| exited == name)
    {
        return Some("it is not an exited session".to_string());
    }
    None
}

/// Wall-clock time in Unix milliseconds. Zellij provides WASI clocks to
/// plugins, so this is the same clock attention timestamps use.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
