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
    FocusTerminal(u32),
    FocusPlugin(u32),
    FocusSessionPane {
        session: String,
        pane_id: PaneId,
    },
    SwitchSession(String),
    /// Request a `Timer` event after this many milliseconds.
    ArmTimer(u32),
}

pub fn perform(action: HostAction) {
    match action {
        HostAction::MarkSeen { session, pane_id } => mark_session_pane_seen(&session, pane_id),
        HostAction::FocusTerminal(id) => focus_terminal_pane(id, false, false),
        HostAction::FocusPlugin(id) => focus_plugin_pane(id, false, false),
        HostAction::FocusSessionPane { session, pane_id } => focus_session_pane(&session, pane_id),
        HostAction::SwitchSession(name) => switch_session(Some(&name)),
        HostAction::ArmTimer(ms) => set_timeout(f64::from(ms) / 1000.0),
    }
}
