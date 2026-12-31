//! Side effects the rail asks Zellij to perform.
//!
//! State logic in `model` only queues `HostAction`s; the plugin entry point
//! drains and executes them after each event. This keeps every decision
//! (what to focus, what to mark seen, when to arm a timer) testable without
//! a Zellij host.

use std::collections::BTreeMap;
use std::time::Duration;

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
    /// End this rail's own session `name`, first moving the user to one of
    /// `others` unless that is empty. The session is kept if none of them
    /// is ready or the user does not arrive. Any saved state stays: the rail ends
    /// with the session and cannot delete it afterwards.
    CloseOwnSession {
        name: String,
        others: Vec<String>,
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
        HostAction::CloseOwnSession { name, others } => {
            if !others.is_empty() {
                let sessions = get_session_list();
                let Some(other) = ready_session(&others, &sessions) else {
                    return Some(HostReply::Failed("no ready session to move to".to_string()));
                };
                let before = attached_clients(&other, &sessions);
                switch_session(Some(&other));
                if !arrived(&other, before) {
                    return Some(HostReply::Failed(format!(
                        "{name} not closed: could not move to {other}"
                    )));
                }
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

/// How long to wait for the user to arrive in another session. Sessions
/// write their client count to disk about once a second.
const ARRIVAL_WAIT: Duration = Duration::from_secs(5);
const ARRIVAL_POLL: Duration = Duration::from_millis(250);

/// Whether session `name` gets a client more than `before` in time. This
/// waits in place because Zellij ends a rail once its client has left: no
/// later event or timer would reach it.
fn arrived(name: &str, before: usize) -> bool {
    let deadline = now_ms() + ARRIVAL_WAIT.as_millis() as u64;
    while now_ms() < deadline {
        std::thread::sleep(ARRIVAL_POLL);
        if attached_clients(name, &get_session_list()) > before {
            return true;
        }
    }
    false
}

/// The first of `names` that can be attached to. A session is in a fresh list
/// only once it has started and written its state to disk; before that,
/// attaching fails and leaves the user outside Zellij. The rail's own list
/// also holds sessions still starting or just ended.
pub fn ready_session(
    names: &[String],
    sessions: &Result<SessionListSnapshot, String>,
) -> Option<String> {
    let live = &sessions.as_ref().ok()?.live_sessions;
    names
        .iter()
        .find(|name| live.iter().any(|session| session.name == **name))
        .cloned()
}

pub fn attached_clients(name: &str, sessions: &Result<SessionListSnapshot, String>) -> usize {
    sessions
        .iter()
        .flat_map(|snapshot| &snapshot.live_sessions)
        .find(|session| session.name == name)
        .map_or(0, |session| session.connected_clients)
}

/// App names of agents by session and pane.
pub type AgentNames = BTreeMap<(String, PaneId), String>;

/// In the plugin's cache directory, which all its rails share.
const NAMES_FILE: &str = "/cache/agent-names.tsv";
/// Names not learned again for this long are dropped.
const NAMES_KEPT_MS: u64 = 30 * 86_400_000;

pub fn load_agent_names() -> AgentNames {
    let text = std::fs::read_to_string(NAMES_FILE).unwrap_or_default();
    parse_names(&text, now_ms())
        .into_iter()
        .map(|(key, (_, app))| (key, app))
        .collect()
}

/// Add `names` to the file. Another rail writing at the same moment can
/// lose an addition, which only costs that agent its name after the next
/// attach, so there is no locking.
pub fn save_agent_names(names: &AgentNames) {
    let now = now_ms();
    let text = std::fs::read_to_string(NAMES_FILE).unwrap_or_default();
    let mut all = parse_names(&text, now);
    for (key, app) in names {
        all.insert(key.clone(), (now, app.clone()));
    }
    // Written aside and renamed, so no rail reads a half-written file.
    let partial = format!("{NAMES_FILE}.{}", get_plugin_ids().plugin_id);
    let saved = std::fs::write(&partial, format_names(&all))
        .and_then(|()| std::fs::rename(&partial, NAMES_FILE));
    if let Err(error) = saved {
        eprintln!("could not save agent names: {error}");
    }
}

type DatedNames = BTreeMap<(String, PaneId), (u64, String)>;

/// One `time, pane, session, app` line per agent, tab-separated. Lines that
/// are too old or not understood are skipped.
pub fn parse_names(text: &str, now_ms: u64) -> DatedNames {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let saved: u64 = fields.next()?.parse().ok()?;
            let pane_id: PaneId = fields.next()?.parse().ok()?;
            let session = fields.next()?.to_string();
            let app = fields.next()?.to_string();
            (saved + NAMES_KEPT_MS > now_ms).then_some(((session, pane_id), (saved, app)))
        })
        .collect()
}

pub fn format_names(names: &DatedNames) -> String {
    names
        .iter()
        .filter(|((session, _), (_, app))| {
            !session.contains(char::is_control) && !app.contains(char::is_control)
        })
        .map(|((session, pane_id), (saved, app))| format!("{saved}\t{pane_id}\t{session}\t{app}\n"))
        .collect()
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
