//! State for the attention rail.
//!
//! Everything here is push-fed by Zellij events:
//! - `GlobalAttentionUpdate` gives attention items and counts for every
//!   session that answered Zellij's cross-session attention query, including
//!   remembered statuses.
//! - `SessionUpdate` names the current session (its entry is the authority
//!   on the name, which changes only by a committed rename) and lists the
//!   running sessions; exited ones are not shown. Zellij's
//!   broadcasts carry other sessions only as of the last session-list read,
//!   so the rail asks for one (`HostAction::RefreshSessionList`) on a few
//!   pushed, infrequent triggers, at most once per `SESSION_LIST_INTERVAL_MS`.
//! - `TabUpdate` and `PaneUpdate` provide the current session's full pane
//!   inventory, including agents that are currently idle.
//! - `PaneAttentionChanged` refreshes a single pane's attention in place.
//! - `ModeUpdate` carries the theme the palette is derived from (never the
//!   session name: while the user types a new name it carries the draft).
//!
//! No polling, no subprocesses; the only blocking host calls on an event
//! path are that session-list read and ending a session, which only a
//! confirmed key press or menu click asks for; its result comes back
//! through `Rail::handle_reply`. The agents list is rebuilt only when an event changes
//! its inputs, and an event reports a redraw only when what would be drawn
//! actually changed (there is one rail per tab, so redundant redraws
//! multiply). A rail whose tab is hidden keeps ingesting every event but
//! defers rebuilding the list and comparing views until it is shown; it
//! still records when each status changed, so ages stay right. Zellij
//! sends `TabUpdate` and `PaneUpdate` only to the tab on screen, so a
//! hidden rail takes the tabs and panes from `SessionUpdate` broadcasts.
//!
//! Agent identity outlives a single snapshot: a pane that reported its own
//! status (OSC 7501) is remembered in `agent_cache` keyed by
//! `(session, pane_id)`. For a pane in the current session's inventory the
//! inventory decides: it is an agent while it keeps program-status records
//! (an idle agent keeps its record, while its attention no longer names the
//! app) or its attention names a reporter, and is forgotten otherwise (the
//! agent cleared its status or exited). The cache carries identities the
//! inventory cannot: other sessions' panes, known only from attention items
//! that stop naming the app once it goes idle, and current-session panes no
//! PaneUpdate has listed yet. When one other session's name is replaced by
//! exactly one new name between two attention snapshots, that is taken as
//! a rename and its cached identities follow it to the new name.
//!
//! The live preview of the agent under the cursor is opt-in (the `preview`
//! configuration key, which also asks for the permissions it needs). The
//! renderer decides where the preview goes (`Rail::preview_region`); the
//! model turns that into a `PreviewView`, queues it only when its target or
//! rectangle changed, and withdraws it as soon as an event makes it invalid
//! (toggled off, tab hidden, its entry gone, cursor out of the Agents list).
//! `LiveViewStateChanged` reports keep the rail's idea of the view true.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

use zellij_tile::prelude::*;

use crate::host::{AgentNames, HostAction, HostReply, PreviewView};
use crate::menu::{Menu, MenuArea, MenuTarget};
use crate::palette::Palette;
use crate::status::{status_rank, SPINNER};

/// How long the agents list keeps its displayed order after the last mouse
/// movement over it, so a row cannot move under a pointer that is about to
/// click it.
const HOVER_FREEZE_MS: u64 = 1500;

/// The working glyph advances once per this many milliseconds.
pub const SPINNER_STEP_MS: u64 = 1000;

/// Shortest time between two session-list reads. Each read scans the
/// session directories on disk, and the triggers for one tend to arrive in
/// bursts (permissions, visibility and the first attention snapshot at
/// load; a new session showing up in several snapshots).
pub const SESSION_LIST_INTERVAL_MS: u64 = 3000;

/// A clickable region produced during render, consumed on the next mouse
/// event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    /// A running session. Activating the current one does nothing.
    Session { name: String },
    /// An attention item (agent or urgent pane) in any session.
    Item { session: String, pane_id: PaneId },
}

/// One entry in the agents section: an agent, or a pane whose attention is
/// worth acting on.
#[derive(Clone, Debug)]
pub struct Entry {
    pub session: String,
    pub pane_id: PaneId,
    /// True when the pane is (or was) a program reporting its own status.
    pub is_agent: bool,
    /// The reporting program's name, when known (now or from the cache).
    pub app: Option<String>,
    /// The pane's title, as a fallback identity.
    pub title: String,
    pub tab_name: String,
    pub tab_id: usize,
    /// The status to display: current, or a remembered completion.
    pub status: AttentionStatus,
    /// Full attention, for hints (blocked kind, progress, exit code).
    pub attention: PaneAttention,
    /// When the displayed status began (Unix ms), or 0 when unknown.
    pub since_ms: u64,
    /// When the agent last did something that changed its status (Unix ms),
    /// or 0 when unknown; orders entries of equal status. Unlike
    /// `since_ms` it ignores a finished agent being seen.
    pub active_ms: u64,
    /// The pane has focus in the tab the user is looking at.
    pub focused: bool,
    /// What the program last reported it is doing (its status message, else
    /// its title), kept by Zellij while the program is idle; empty when not
    /// known. Raw external text.
    pub task: String,
}

/// One running session as shown in the sessions section.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionRow {
    pub name: String,
    pub current: bool,
    /// Aggregate status and counts; `None` when the session did not answer
    /// the attention query, so its state is unknown.
    pub attention: Option<(AttentionStatus, AttentionCounts)>,
}

/// One of the rail's two lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Section {
    Sessions,
    #[default]
    Agents,
}

/// The renderer's layouts, which draw different parts of an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Sessions and agents; an entry takes a second row for its message
    /// when there is room.
    Full,
    /// Agents only, one row each: no messages.
    Compact,
    /// Glyphs only, one row per agent: no messages and no ages.
    Strip,
}

/// What the last frame showed that changes with time alone, so timers are
/// scheduled only while such content is on screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Animation {
    /// A working glyph is visible and should spin.
    pub spinner: bool,
    /// Earliest time (Unix ms) at which a visible elapsed-time label changes.
    pub next_label_change: Option<u64>,
}

/// Name of an agent that does not give one.
const GENERIC_AGENT: &str = "agent";

/// How long a delete confirmation waits for its answer.
pub const DELETE_CONFIRM_MS: u64 = 5000;

/// Longest time a deleted session is kept out of the list while Zellij
/// still reports it as running.
pub const DELETED_HIDDEN_MS: u64 = 10_000;

/// How long a failed action's message stays on the rail.
pub const NOTICE_MS: u64 = 10_000;

/// Commands accepted from pipes (e.g. a `MessagePlugin` keybind) and from
/// keys while the rail pane is focused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailCommand {
    /// Focus the most urgent entry: needs-you, then failed, then done.
    JumpUrgent,
    /// Focus the next urgent entry in list order, so repeated use visits
    /// each one in turn.
    NextUrgent,
    /// Move the cursor down / up the section it is in.
    Next,
    Prev,
    /// Jump to the cursor's agent, or switch to the cursor's session.
    Open,
    /// Move the cursor between the Sessions and Agents sections.
    Section,
    /// Mark the cursor's agent seen without focusing it.
    Seen,
    /// Mark every pane of every known session seen.
    SeenAll,
    /// Toggle Zellij's mute on the cursor's agent.
    Mute,
    /// Toggle Zellij's watch on the cursor's agent.
    Watch,
    /// Ask to delete the session under the cursor. Has no pipe
    /// message: a destructive action is offered only to a user looking at
    /// the rail.
    Delete,
    /// Show or hide the live preview of the cursor's agent.
    Preview,
}

impl RailCommand {
    /// Commands that do not depend on a cursor, so any rail may carry them
    /// out, not only one the user is looking at.
    pub fn needs_no_cursor(self) -> bool {
        matches!(
            self,
            RailCommand::JumpUrgent | RailCommand::NextUrgent | RailCommand::SeenAll
        )
    }

    pub fn from_pipe_name(name: &str) -> Option<RailCommand> {
        match name {
            "jump-urgent" => Some(RailCommand::JumpUrgent),
            "next-urgent" => Some(RailCommand::NextUrgent),
            "rail-next" => Some(RailCommand::Next),
            "rail-prev" => Some(RailCommand::Prev),
            "rail-open" => Some(RailCommand::Open),
            "rail-section" => Some(RailCommand::Section),
            "rail-seen" => Some(RailCommand::Seen),
            "rail-seen-all" => Some(RailCommand::SeenAll),
            "rail-mute" => Some(RailCommand::Mute),
            "rail-watch" => Some(RailCommand::Watch),
            "rail-preview" => Some(RailCommand::Preview),
            _ => None,
        }
    }

    pub fn from_key(key: &KeyWithModifier) -> Option<RailCommand> {
        // Terminals report a capital letter either as the letter alone or
        // with Shift, depending on the keyboard protocol in use.
        let shifted = key.has_only_modifiers(&[KeyModifier::Shift]);
        if !key.has_no_modifiers() && !shifted {
            return None;
        }
        match key.bare_key {
            BareKey::Char('S') => Some(RailCommand::SeenAll),
            BareKey::Char('s') if shifted => Some(RailCommand::SeenAll),
            BareKey::Tab => Some(RailCommand::Section),
            _ if shifted => None,
            BareKey::Char('j') | BareKey::Down => Some(RailCommand::Next),
            BareKey::Char('k') | BareKey::Up => Some(RailCommand::Prev),
            BareKey::Enter => Some(RailCommand::Open),
            BareKey::Char('u') => Some(RailCommand::JumpUrgent),
            BareKey::Char('n') => Some(RailCommand::NextUrgent),
            BareKey::Char('s') => Some(RailCommand::Seen),
            BareKey::Char('m') => Some(RailCommand::Mute),
            BareKey::Char('w') => Some(RailCommand::Watch),
            BareKey::Char('d') => Some(RailCommand::Delete),
            BareKey::Char('p') => Some(RailCommand::Preview),
            _ => None,
        }
    }
}

/// Whether `key` answers a confirmation with yes.
fn is_yes(key: &KeyWithModifier) -> bool {
    key.has_no_modifiers() && key.bare_key == BareKey::Char('y')
}

/// Settings from the plugin's configuration block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub selectable: bool,
    pub sessions_percent: Option<usize>,
    /// The live preview of the cursor's agent may be used.
    pub preview: bool,
    /// One message per known key whose value could not be understood, so
    /// the rail can tell the user instead of silently using the default.
    pub errors: Vec<String>,
}

impl Config {
    /// Read the known keys. Unknown keys are ignored because Zellij passes
    /// keys of its own in the same map; an out-of-range `sessions_percent`
    /// is clamped rather than reported, since its intent is clear.
    pub fn parse(configuration: &BTreeMap<String, String>) -> Config {
        let mut config = Config::default();
        config.selectable = config.flag(configuration, "selectable");
        config.preview = config.flag(configuration, "preview");
        if let Some(value) = configuration.get("sessions_percent") {
            let trimmed = value.trim();
            match trimmed.parse::<f64>() {
                Ok(percent) if percent.is_finite() => {
                    config.sessions_percent = Some(percent.clamp(20.0, 80.0).round() as usize);
                }
                _ => config
                    .errors
                    .push(format!("bad sessions_percent \"{trimmed}\": not a number")),
            }
        }
        config
    }

    /// A true/false key, false when absent or not understood (which is
    /// reported).
    fn flag(&mut self, configuration: &BTreeMap<String, String>, key: &str) -> bool {
        let Some(value) = configuration.get(key) else {
            return false;
        };
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
        if !trimmed.eq_ignore_ascii_case("false") {
            self.errors
                .push(format!("bad {key} \"{trimmed}\": use true or false"));
        }
        false
    }

    /// The permissions to request. Zellij asks the user again whenever the
    /// requested set grows, so the preview's extra permissions are asked
    /// for only when the preview is enabled: Zellij's live-view call needs
    /// both pane contents and stdin access, even for a view that never
    /// forwards input.
    pub fn permissions(&self) -> Vec<PermissionType> {
        let mut permissions = vec![
            PermissionType::ReadApplicationState,
            PermissionType::ChangeApplicationState,
        ];
        if self.preview {
            permissions.extend([
                PermissionType::ReadPaneContents,
                PermissionType::WriteToStdin,
            ]);
        }
        permissions
    }

    /// The events to subscribe to.
    pub fn event_types(&self) -> Vec<EventType> {
        let mut events = vec![
            // Attention comes from global snapshots and pane deltas; local
            // pane/tab manifests keep idle agents visible without polling;
            // SessionUpdate lists sessions that did not answer the attention
            // query.
            EventType::GlobalAttentionUpdate,
            EventType::PaneAttentionChanged,
            EventType::TabUpdate,
            EventType::PaneUpdate,
            EventType::SessionUpdate,
            EventType::ModeUpdate,
            EventType::Visible,
            EventType::PermissionRequestResult,
            EventType::Mouse,
            EventType::Key,
            EventType::Timer,
        ];
        if self.preview {
            events.push(EventType::LiveViewStateChanged);
        }
        events
    }
}

/// Where the renderer placed the preview in the last frame: the entry it
/// shows and the cells of the rail's pane the live view may cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewRegion {
    pub key: EntryKey,
    pub x: usize,
    pub y: usize,
    pub cols: usize,
    pub rows: usize,
}

/// Identity of an agents-list entry; stable across re-sorting.
pub type EntryKey = (String, PaneId);

/// One position in the agents list as drawn: the entry shown there, or
/// `None` for an entry that vanished while the hover freeze holds, and the
/// row count pinned for the freeze (`None`: the entry's own height).
pub type AgentSlot = (Option<usize>, Option<usize>);

/// A displayed status, when it began (see `Entry::since_ms`) and when the
/// agent was last active (see `Entry::active_ms`).
#[derive(Clone, Copy)]
struct StatusSpan {
    status: AttentionStatus,
    since_ms: u64,
    active_ms: u64,
}

pub fn entry_key(entry: &Entry) -> EntryKey {
    (entry.session.clone(), entry.pane_id)
}

#[derive(Default)]
pub struct Rail {
    /// Wall-clock time of the event being handled (Unix ms).
    pub now_ms: u64,
    /// From the `selectable` configuration key: keep the pane focusable
    /// after permissions are granted so j/k/Enter reach it.
    pub selectable: bool,
    /// From the `sessions_percent` configuration key: share of the rail's
    /// height given to the Sessions section, 20–80.
    pub sessions_percent: Option<usize>,
    /// Configuration values that could not be understood, shown in the rail.
    pub config_errors: Vec<String>,
    /// From the `preview` configuration key: the live preview may be used,
    /// and its permissions were requested.
    pub preview_enabled: bool,

    /// The session this rail runs in.
    pub current_session: String,
    /// A SessionUpdate has named the current session. From then on only
    /// SessionUpdate renames it: the attention snapshot can carry the name
    /// from before a rename for several seconds.
    pub session_named: bool,
    /// Names this session had before it was renamed. A session-list read
    /// can return this session's entry from disk under its old name for a
    /// moment; such a name is not listed as another running session unless
    /// a session by that name answers the attention query.
    former_names: BTreeSet<String>,
    /// Every attention item of every answering session, with its session.
    pub items: Vec<(String, AttentionItem)>,
    /// Sessions that answered the attention query, with their aggregates.
    pub sessions: Vec<GlobalSessionAttention>,
    /// Every running session, from SessionUpdate.
    pub live_sessions: Vec<String>,
    /// Zellij's attention tracking is turned off, so no pane reports a
    /// status and an empty agents list says nothing about the agents.
    pub attention_disabled: bool,
    /// Current-session tabs (position → (tab id, name)) and panes.
    /// PaneUpdate includes idle panes omitted from the attention snapshot.
    pub tabs: BTreeMap<usize, (usize, String)>,
    pub panes: PaneManifest,
    /// Panes that have ever reported their own status, keyed by
    /// (session, pane id): the app name they reported. Reconciled against
    /// attention items and the current session's pane inventory.
    pub agent_cache: BTreeMap<(String, PaneId), String>,
    /// Names learned by this and earlier rails. Zellij starts a new rail
    /// whenever a client attaches, and the attention of an agent the user
    /// has seen no longer names its app.
    pub known_names: AgentNames,

    /// The agents list, rebuilt whenever its inputs change.
    entries: Vec<Entry>,
    /// The inputs changed while the tab was hidden and `entries` has not
    /// been rebuilt since.
    entries_stale: bool,
    /// Displayed status of each entry and when it began.
    status_since: BTreeMap<EntryKey, StatusSpan>,

    /// Theme from ModeUpdate and per-status colours from the attention
    /// snapshot; the palette is derived from both.
    theme: Option<Styling>,
    badge_colors: Vec<(AttentionStatus, [u8; 3])>,
    pub palette: Palette,

    /// Clickable rows from the last render: (row, x_start, x_end, hit).
    /// `row` is pane-content-relative, matching mouse events.
    pub hits: Vec<(usize, usize, usize, Hit)>,
    /// Scroll offsets: rows for sessions, whole entries for agents.
    pub sessions_scroll: usize,
    pub agents_scroll: usize,
    /// Largest useful offsets, from the last render.
    pub sessions_max_scroll: usize,
    pub agents_max_scroll: usize,
    /// Pane rows occupied by each section in the last render.
    pub sessions_area: (usize, usize),
    pub agents_area: (usize, usize),
    /// Mouse wheel scrolls the section most recently hovered.
    pub scroll_target: Section,

    /// Position of the tab the user is looking at, from TabUpdate.
    pub active_tab: Option<usize>,
    /// This plugin instance's own pane id, used to find the tab it lives in.
    pub own_plugin_id: Option<u32>,
    /// The `zellij pipe` invocation whose message was last handled.
    last_cli_pipe: Option<String>,
    /// The user refused the requested permissions; the rail cannot show or
    /// do anything until the plugin is reloaded and they are granted.
    pub permission_denied: bool,
    /// The requested permissions are granted, so host calls that need them
    /// may be made.
    pub permission_granted: bool,
    /// The rail's tab is not on screen; nothing time-based is scheduled.
    pub hidden: bool,
    /// Size of the last rendered frame (rows, cols), used to recognise a
    /// pointer position outside the pane.
    pub frame_size: (usize, usize),

    /// A session-list read is wanted and has not been made yet.
    pub session_list_due: bool,
    /// Earliest time (Unix ms) the next session-list read may be made: one
    /// interval after the last read, or after a session switch, which a read
    /// made at once would not see the effect of yet.
    session_list_ready_at: u64,
    /// Session names in the last attention snapshot, `None` before the
    /// first one; a change means sessions started or ended.
    global_session_names: Option<BTreeSet<String>>,

    /// Keyboard cursor over the agents list, by entry identity so it follows
    /// the entry through re-sorting.
    pub selected: Option<EntryKey>,
    /// Last list index of the cursor, used to land on a neighbour when the
    /// selected entry disappears.
    pub selected_index: usize,
    /// Set when the cursor moves; the next render scrolls it into view.
    pub reveal_selection: bool,
    /// The section the keyboard cursor is in. Only that section's cursor
    /// is drawn and moved; the other keeps its place for when it returns.
    pub cursor_section: Section,
    /// Keyboard cursor over the sessions list, by
    /// name so it follows the session through list changes.
    pub session_cursor: Option<String>,
    /// Last list index of the session cursor, used to land on a neighbour
    /// when its session disappears.
    pub session_cursor_index: usize,
    /// Set when the session cursor moves; the next render scrolls it into
    /// view.
    pub reveal_session: bool,
    /// The last frame drew no sessions (a layout too small for them), so
    /// the cursor cannot be in that section.
    pub sessions_off_screen: bool,
    /// A session the user asked to delete, waiting for a yes until
    /// the given time (Unix ms).
    pub pending_delete: Option<(String, u64)>,
    /// Sessions deleted from this rail, each with the time (Unix ms) until
    /// which it is hidden: Zellij's broadcasts keep listing it until the
    /// next session-list read. The limit lets a new session reuse the name.
    deleted_sessions: BTreeMap<String, u64>,
    /// A failed action's message, shown until the given time (Unix ms).
    pub notice: Option<(String, u64)>,

    /// The open right-click menu, and where the last frame drew it.
    pub menu: Option<Menu>,
    pub menu_area: Option<MenuArea>,

    /// The user asked for the live preview of the cursor's agent. It stays
    /// asked for while it cannot be shown (tab hidden, no room, cursor in
    /// Sessions) and is shown again once it can.
    pub preview_on: bool,
    /// Where the last frame placed the preview, if it had one.
    pub preview_region: Option<PreviewRegion>,
    /// The live view last sent to Zellij and not withdrawn since.
    pub preview_sent: Option<PreviewView>,
    /// Zellij's last report on that live view.
    pub preview_state: Option<MirrorState>,

    /// Entry identities in the order last built.
    display_order: Vec<EntryKey>,
    /// While the pointer moves over the agents section the built order is
    /// kept, so a status change cannot shift rows into a pending click.
    pub hover_frozen: bool,
    hover_until: u64,
    /// Each agents-list entry with the rows it occupied in the last frame.
    pub shown_layout: Vec<(EntryKey, usize)>,
    /// `shown_layout` as it was when the hover freeze began. While the
    /// freeze holds, entries keep these heights and a vanished entry keeps
    /// its place as a blank, so no row under the pointer moves.
    frozen_layout: Vec<(EntryKey, usize)>,
    /// The layout of the last frame, `None` when it drew no agents list
    /// (no frame yet, an empty pane, permissions denied). With
    /// `agents_area`, it tells the view fingerprint what is on screen.
    pub drawn_layout: Option<Layout>,

    /// Time-based content of the last frame, and the earliest pending timer.
    pub animation: Animation,
    wake_at: Option<u64>,
    /// Fingerprint of the view the last render drew.
    drawn: Option<u64>,

    /// Host side effects queued by state changes, drained by the plugin.
    pub pending: Vec<HostAction>,
}

impl Rail {
    // ------------------------------------------------------------ events

    /// Apply an event at time `now_ms`. Returns whether the view changed and
    /// needs a redraw.
    pub fn handle_event(&mut self, event: Event, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        let mut force = false;
        match event {
            Event::PermissionRequestResult(PermissionStatus::Granted) => {
                self.permission_denied = false;
                self.permission_granted = true;
                if !self.selectable {
                    // The rail is glance-and-click; keep it out of focus
                    // cycling so pane navigation skips it.
                    self.pending.push(HostAction::SetSelectable(false));
                }
                self.want_fresh_session_list();
            }
            Event::PermissionRequestResult(PermissionStatus::Denied) => {
                // Stays selectable so the user can focus it to reload.
                self.permission_denied = true;
                self.permission_granted = false;
            }
            Event::GlobalAttentionUpdate(global) => self.set_global_attention(global),
            Event::PaneAttentionChanged(pane_id, attention) => {
                self.update_pane_attention(pane_id, attention)
            }
            Event::TabUpdate(tabs) => self.set_tabs(tabs),
            Event::PaneUpdate(panes) => self.set_panes(panes),
            Event::SessionUpdate(sessions, _) => self.set_sessions(sessions),
            Event::ModeUpdate(mode) => self.set_theme(mode.style.colors),
            Event::Visible(visible) => {
                self.hidden = !visible;
                force = visible;
                if visible {
                    self.want_fresh_session_list();
                } else {
                    // A question the user can no longer see must not be
                    // answered by a later key.
                    self.pending_delete = None;
                    self.close_menu();
                }
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Key(key) => {
                self.close_menu();
                match self.pending_delete.take() {
                    // Any key answers a pending question; only yes confirms,
                    // and every other key does nothing else.
                    Some((name, until)) => {
                        if is_yes(&key) {
                            self.confirm_delete(&name, until);
                        }
                    }
                    None => {
                        if let Some(command) = RailCommand::from_key(&key) {
                            self.run_command(command);
                        }
                    }
                }
            }
            Event::Timer(_) => self.on_timer(),
            Event::LiveViewStateChanged {
                target,
                state,
                input_captured,
                input_released_by,
                resize_allowed,
                view_only,
                ..
            } => self.on_preview_report(PreviewReport {
                target,
                state,
                input_captured,
                input_released_by,
                resize_allowed,
                view_only,
            }),
            _ => {}
        }
        self.finish_event(force)
    }

    /// A named pipe message at time `now_ms`. Returns whether a redraw is
    /// needed.
    pub fn handle_pipe(&mut self, name: &str, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        if let Some(command) = RailCommand::from_pipe_name(name) {
            if self.owns_command(command) {
                self.run_command(command);
            }
        }
        self.finish_event(false)
    }

    /// A named pipe message from `zellij pipe` (or `zellij action pipe`),
    /// whose invocation is identified by `pipe_id`. When the command's stdin
    /// is not a terminal, Zellij delivers its message and then the end of
    /// stdin as a second message under the same id, so only the first
    /// message of each invocation is acted on; otherwise a scripted
    /// `rail-next` would move two rows.
    pub fn handle_cli_pipe(&mut self, name: &str, pipe_id: &str, now_ms: u64) -> bool {
        if self.last_cli_pipe.as_deref() == Some(pipe_id) {
            self.now_ms = now_ms;
            return self.finish_event(false);
        }
        self.last_cli_pipe = Some(pipe_id.to_string());
        self.handle_pipe(name, now_ms)
    }

    /// The result of a host call made for this rail, at time `now_ms`.
    /// Returns whether a redraw is needed.
    pub fn handle_reply(&mut self, reply: HostReply, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        match reply {
            HostReply::SessionDeleted { name, result } => match result {
                Ok(()) => {
                    // Its row and agents go now; a read confirms the list.
                    self.live_sessions.retain(|live| *live != name);
                    self.sessions.retain(|session| session.name != name);
                    self.items.retain(|(session, _)| *session != name);
                    self.deleted_sessions
                        .insert(name, now_ms + DELETED_HIDDEN_MS);
                    self.session_list_due = true;
                    self.reconcile_agent_cache();
                    self.rebuild_entries();
                }
                Err(error) => {
                    self.notice =
                        Some((format!("delete {name} failed: {error}"), now_ms + NOTICE_MS));
                }
            },
            HostReply::Failed(message) => self.notice = Some((message, now_ms + NOTICE_MS)),
        }
        self.finish_event(false)
    }

    /// Work common to every event: host calls and timers it made due, and
    /// whether to redraw. A hidden rail is not drawn, so it skips the view
    /// comparison and the list rebuild it would need.
    fn finish_event(&mut self, force: bool) -> bool {
        self.plan_session_list();
        if !self.hidden {
            self.ensure_entries();
            self.close_stale_menu();
        }
        self.withdraw_invalid_preview();
        self.plan_timers();
        if self.hidden {
            return false;
        }
        force || self.view_changed()
    }

    /// Render a frame at time `now_ms` and record what it showed.
    pub fn frame(&mut self, rows: usize, cols: usize, now_ms: u64) -> String {
        self.now_ms = now_ms;
        self.frame_size = (rows, cols);
        self.ensure_entries();
        let out = crate::render::render(self, rows, cols);
        self.drawn = Some(self.view_fingerprint());
        let wanted = self.wanted_preview();
        self.send_preview(wanted);
        self.plan_timers();
        out
    }

    pub fn view_changed(&self) -> bool {
        self.drawn != Some(self.view_fingerprint())
    }

    /// A cheap digest of everything the rail draws, independent of the pane
    /// size: equal fingerprints mean an identical frame.
    pub fn view_fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.permission_denied.hash(&mut h);
        self.config_errors.hash(&mut h);
        self.attention_disabled.hash(&mut h);
        self.palette.hash(&mut h);
        self.current_session.hash(&mut h);
        self.session_rows().hash(&mut h);
        for entry in &self.entries {
            entry.session.hash(&mut h);
            entry.pane_id.hash(&mut h);
            entry.status.hash(&mut h);
            entry.app.hash(&mut h);
            entry.title.hash(&mut h);
            entry.tab_name.hash(&mut h);
            entry.focused.hash(&mut h);
            entry.attention.is_muted().hash(&mut h);
        }
        self.hash_agent_rows(&mut h);
        self.selected.hash(&mut h);
        self.cursor_section.hash(&mut h);
        self.session_cursor.hash(&mut h);
        self.pending_delete
            .as_ref()
            .map(|(name, _)| name)
            .hash(&mut h);
        self.notice.as_ref().map(|(text, _)| text).hash(&mut h);
        self.preview_allowed().hash(&mut h);
        self.menu.hash(&mut h);
        self.menu_items().hash(&mut h);
        self.sessions_scroll.hash(&mut h);
        self.agents_scroll.hash(&mut h);
        h.finish()
    }

    /// The part of the view fingerprint that depends on the layout: which
    /// agents-list slots are on screen and at how many rows, and the
    /// messages, ages and spinner frame drawn there. The last frame's layout
    /// and the size of its agents section are reused, so a message, age or
    /// spinner frame that layout does not draw, or that belongs to an entry
    /// scrolled out of view, is left out and its change alone does not
    /// redraw. Before any frame everything is hashed.
    fn hash_agent_rows(&self, h: &mut DefaultHasher) {
        let slots = self.agent_slots();
        let messages: Vec<Option<String>> = slots
            .iter()
            .map(|(index, _)| index.map(|i| crate::render::entry_message(&self.entries[i])))
            .collect();
        // Rows drawn of each slot, 0 when it is off screen.
        let natural = |message: &Option<String>| {
            1 + usize::from(message.as_ref().is_some_and(|m| !m.is_empty()))
        };
        let drawn: Vec<usize> = match self.drawn_layout {
            None => {
                // A pin equal to the entry's own height draws the same rows.
                for ((index, pinned), message) in slots.iter().zip(&messages) {
                    let own = index.map(|_| natural(message));
                    pinned.filter(|rows| Some(*rows) != own).hash(h);
                }
                vec![usize::MAX; slots.len()]
            }
            Some(Layout::Full) => {
                // The heights the renderer builds: a pinned height during a
                // hover freeze, else a row plus one for a message.
                let heights: Vec<usize> = slots
                    .iter()
                    .zip(&messages)
                    .map(|((_, pinned), message)| match pinned {
                        Some(rows) => (*rows).max(1),
                        None => natural(message),
                    })
                    .collect();
                let content = self.agents_area.1.saturating_sub(self.agents_area.0 + 1);
                let fit = crate::render::fit_slots(&heights, self.agents_scroll, content);
                fit.scroll.hash(h);
                fit.bar.hash(h);
                fit.drawn
            }
            Some(Layout::Compact | Layout::Strip) => {
                let content = self.agents_area.1.saturating_sub(self.agents_area.0);
                let first = crate::render::one_row_scroll(slots.len(), self.agents_scroll, content);
                (0..slots.len())
                    .map(|slot| usize::from(slot >= first && slot < first + content))
                    .collect()
            }
        };
        let ages = self.drawn_layout != Some(Layout::Strip);
        let mut spinner = false;
        for (((index, _), message), rows) in slots.iter().zip(&messages).zip(&drawn) {
            index.hash(h);
            rows.hash(h);
            let (Some(i), Some(message)) = (index, message) else {
                continue;
            };
            if *rows == 0 {
                continue;
            }
            let entry = &self.entries[*i];
            if *rows > 1 {
                message.hash(h);
            }
            if ages {
                crate::render::age_label(entry.since_ms, self.now_ms).hash(h);
            }
            spinner |= entry.status == AttentionStatus::Working;
        }
        if spinner {
            self.spinner_frame().hash(h);
        }
    }

    pub fn spinner_frame(&self) -> usize {
        ((self.now_ms / SPINNER_STEP_MS) % SPINNER.len() as u64) as usize
    }

    // ------------------------------------------------------------- state

    pub fn configure(&mut self, config: Config) {
        self.selectable = config.selectable;
        self.sessions_percent = config.sessions_percent;
        self.preview_enabled = config.preview;
        self.config_errors = config.errors;
    }

    pub fn set_global_attention(&mut self, global: GlobalAttention) {
        if !self.session_named {
            self.set_current_session(&global.current_session);
        }
        self.attention_disabled = global.attention_disabled;
        // Whatever name a snapshot gives the current session (it lags a
        // rename), what it flags as current belongs to this session. An
        // entry under this session's name that is not flagged current is
        // this session seen as a peer under its new name: a duplicate.
        let current = self.current_session.clone();
        let duplicate = |name: &str| !current.is_empty() && name == current;
        let now = self.now_ms;
        self.deleted_sessions.retain(|_, until| now < *until);
        let deleted = self.deleted_sessions.clone();
        let is_deleted = |name: &str| deleted.contains_key(name);
        self.sessions = global
            .sessions
            .into_iter()
            .filter(|s| s.is_current || !duplicate(&s.name))
            .filter(|s| s.is_current || !is_deleted(&s.name))
            .map(|mut s| {
                if s.is_current && !current.is_empty() {
                    s.name = current.clone();
                }
                s
            })
            .collect();
        self.items = global
            .items
            .into_iter()
            .filter(|item| item.is_current || !duplicate(&item.session))
            .filter(|item| item.is_current || !is_deleted(&item.session))
            .map(|item| {
                let session = if item.is_current && !current.is_empty() {
                    current.clone()
                } else {
                    item.session
                };
                (session, item.item)
            })
            .collect();
        for session in &self.sessions {
            if !session.is_current {
                self.former_names.remove(&session.name);
            }
        }
        let names: BTreeSet<String> = self.sessions.iter().map(|s| s.name.clone()).collect();
        if let Some(previous) = self.global_session_names.take() {
            if previous != names {
                self.session_list_due = true;
            }
            // Other sessions' agents are known only by session name, so a
            // peer's rename would otherwise lose their cached identities.
            if let Some((old, new)) = renamed_peer(&previous, &names, &self.current_session) {
                self.rekey_session(&old, &new);
            }
        }
        self.global_session_names = Some(names);
        if self.badge_colors != global.badge_colors {
            self.badge_colors = global.badge_colors;
            self.refresh_palette();
        }
        self.reconcile_agent_cache();
        self.rebuild_entries();
    }

    /// Adopt `name` as the current session's name. A plugin never moves to
    /// another session, so a different name is a rename: everything keyed
    /// by the old name moves to the new one and the pane inventory stays.
    fn set_current_session(&mut self, name: &str) {
        if name.is_empty() || self.current_session == name {
            return;
        }
        let old = std::mem::replace(&mut self.current_session, name.to_string());
        self.former_names.remove(name);
        if !old.is_empty() {
            self.rekey_session(&old, name);
            self.former_names.insert(old);
        }
    }

    fn rekey_session(&mut self, old: &str, new: &str) {
        let rename = |session: &mut String| {
            if session == old {
                *session = new.to_string();
            }
        };
        let rename_key = |key: &mut EntryKey| rename(&mut key.0);
        self.agent_cache = std::mem::take(&mut self.agent_cache)
            .into_iter()
            .map(|(mut key, app)| {
                rename_key(&mut key);
                (key, app)
            })
            .collect();
        self.status_since = std::mem::take(&mut self.status_since)
            .into_iter()
            .map(|(mut key, since)| {
                rename_key(&mut key);
                (key, since)
            })
            .collect();
        if let Some(key) = &mut self.selected {
            rename_key(key);
        }
        if let Some(name) = &mut self.session_cursor {
            rename(name);
        }
        match self.menu.as_mut().map(|menu| &mut menu.target) {
            Some(MenuTarget::Agent(key)) => rename_key(key),
            Some(MenuTarget::Session(name)) => rename(name),
            Some(MenuTarget::Rail) | None => {}
        }
        for key in &mut self.display_order {
            rename_key(key);
        }
        for (key, _) in self
            .shown_layout
            .iter_mut()
            .chain(self.frozen_layout.iter_mut())
        {
            rename_key(key);
        }
        for (session, _) in &mut self.items {
            rename(session);
        }
        for session in &mut self.sessions {
            rename(&mut session.name);
        }
        if let Some(names) = &mut self.global_session_names {
            if names.remove(old) {
                names.insert(new.to_string());
            }
        }
        for entry in &mut self.entries {
            rename(&mut entry.session);
        }
        for (_, _, _, hit) in &mut self.hits {
            if let Hit::Item { session, .. } = hit {
                rename(session);
            }
        }
        if self.live_sessions.iter().any(|s| s == old) {
            let live: BTreeSet<String> = self
                .live_sessions
                .drain(..)
                .map(|s| if s == old { new.to_string() } else { s })
                .collect();
            self.live_sessions = live.into_iter().collect();
        }
    }

    pub fn set_sessions(&mut self, sessions: Vec<SessionInfo>) {
        // Zellij sends TabUpdate and PaneUpdate only to the plugins of the
        // tab a client is looking at, so a rail in a hidden tab would go on
        // believing its own tab is active and act on every command. The
        // broadcast SessionUpdate reaches every plugin and carries this
        // session's current tabs and panes. The reply to a session-list
        // read holds an older copy from disk instead; it is the one that
        // lists this session's plugins.
        if self.hidden {
            if let Some(current) = sessions
                .iter()
                .find(|s| s.is_current_session && s.plugins.is_empty())
            {
                self.set_tabs(current.tabs.clone());
                self.set_panes(current.panes.clone());
            }
        }
        if let Some(current) = sessions.iter().find(|s| s.is_current_session) {
            self.session_named = true;
            if current.name != self.current_session {
                self.set_current_session(&current.name);
                self.reconcile_agent_cache();
                self.rebuild_entries();
            }
        }
        // Only names are taken from the entries: a session-list read
        // returns this session's entry from disk, without attention and up
        // to a second old, possibly under the name it had before a rename.
        let live: BTreeSet<String> = sessions
            .into_iter()
            .map(|s| s.name)
            .filter(|name| !self.former_names.contains(name))
            .collect();
        // A deleted session stays hidden until an update no longer lists it:
        // from then on the name is free to be reused.
        let now = self.now_ms;
        self.deleted_sessions
            .retain(|name, until| now < *until && live.contains(name));
        self.live_sessions = live
            .into_iter()
            .filter(|name| !self.deleted_sessions.contains_key(name))
            .collect();
    }

    pub fn set_theme(&mut self, styling: Styling) {
        if self.theme != Some(styling) {
            self.theme = Some(styling);
            self.refresh_palette();
        }
    }

    fn refresh_palette(&mut self) {
        let base = match &self.theme {
            Some(styling) => Palette::from_styling(styling),
            None => Palette::ansi(),
        };
        self.palette = base.with_badge_colors(&self.badge_colors);
    }

    pub fn set_tabs(&mut self, tabs: Vec<TabInfo>) {
        self.active_tab = tabs.iter().find(|tab| tab.active).map(|tab| tab.position);
        self.tabs = tabs
            .into_iter()
            .map(|tab| (tab.position, (tab.tab_id, tab.name)))
            .collect();
        self.rebuild_entries();
    }

    pub fn set_panes(&mut self, panes: PaneManifest) {
        self.panes = panes;
        self.reconcile_agent_cache();
        self.rebuild_entries();
    }

    pub fn update_pane_attention(&mut self, pane_id: PaneId, attention: PaneAttention) {
        for (session, item) in &mut self.items {
            if *session == self.current_session && item.pane_id == pane_id {
                item.attention = attention.clone();
            }
        }
        for pane in self.panes.panes.values_mut().flatten() {
            if pane_id_of(pane) == pane_id {
                pane.attention = attention.clone();
            }
        }
        self.rebuild_entries();
    }

    /// The app name to remember for a pane that reports its status: the
    /// name it reports, else the one remembered for it, else a generic one.
    fn agent_name(&self, key: &EntryKey, reported: Option<String>) -> String {
        reported
            .or_else(|| self.agent_cache.get(key).cloned())
            .or_else(|| self.known_names.get(key).cloned())
            .unwrap_or_else(|| GENERIC_AGENT.to_string())
    }

    fn reconcile_agent_cache(&mut self) {
        let mut cache: BTreeMap<EntryKey, String> = BTreeMap::new();
        let mut in_manifest: BTreeSet<PaneId> = BTreeSet::new();
        for pane in self.panes.panes.values().flatten() {
            let id = pane_id_of(pane);
            in_manifest.insert(id);
            if let Some(reported) = pane_reporter(pane) {
                let key = (self.current_session.clone(), id);
                let name = self.agent_name(&key, reported);
                cache.insert(key, name);
            }
        }
        for (session, item) in &self.items {
            let key = (session.clone(), item.pane_id);
            if *session == self.current_session && in_manifest.contains(&item.pane_id) {
                // The inventory already decided whether this pane is an
                // agent; its records outlive the attention's app name.
                continue;
            }
            if let Some(reported) = attention_reporter(&item.attention) {
                let name = self.agent_name(&key, reported);
                cache.insert(key, name);
            } else if let Some(app) = self.agent_cache.get(&key) {
                // An agent that went idle stops naming itself in its
                // attention but stays listed while it has a remembered
                // status; only the cache still knows what it is.
                cache.insert(key, app.clone());
            } else if item.attention.remembered.is_some() {
                // Only a pane that reported its own status has a remembered
                // one, so a known name still belongs to it.
                if let Some(app) = self.known_names.get(&key) {
                    cache.insert(key, app.clone());
                }
            }
        }
        self.agent_cache = cache;
    }

    /// Names learned since the last call, to be saved for rails started
    /// later. A hidden rail leaves this to the one shown.
    pub fn take_new_names(&mut self) -> Option<AgentNames> {
        // Until the session's own name is known its panes have none to be
        // saved under.
        if self.hidden || self.current_session.is_empty() {
            return None;
        }
        let new: AgentNames = self
            .agent_cache
            .iter()
            .filter(|(key, app)| *app != GENERIC_AGENT && self.known_names.get(*key) != Some(*app))
            .map(|(key, app)| (key.clone(), app.clone()))
            .collect();
        if new.is_empty() {
            return None;
        }
        self.known_names.extend(new.clone());
        Some(new)
    }

    // ---------------------------------------------------------- sessions

    /// Every running session: the current one first, then by name. Sessions
    /// that did not answer the attention query carry no attention.
    pub fn session_rows(&self) -> Vec<SessionRow> {
        let mut names: BTreeSet<&str> = self.live_sessions.iter().map(String::as_str).collect();
        names.extend(self.sessions.iter().map(|s| s.name.as_str()));
        if !self.current_session.is_empty() {
            names.insert(self.current_session.as_str());
        }
        let mut rows: Vec<SessionRow> = names
            .into_iter()
            .map(|name| SessionRow {
                name: name.to_string(),
                current: name == self.current_session,
                attention: self.sessions.iter().find(|s| s.name == name).map(|s| {
                    (
                        aggregate(&s.attention.status, &s.attention.counts),
                        s.attention.counts,
                    )
                }),
            })
            .collect();
        rows.sort_by_key(|row| !row.current);
        rows
    }

    // ----------------------------------------------------------- entries

    /// The agents list, sorted by urgency, then most recently active first.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The agents list in drawing order. While the hover freeze holds, the
    /// entries on screen when it began keep their place and height, a
    /// vanished one leaves a blank slot, and new entries go after them.
    pub fn agent_slots(&self) -> Vec<AgentSlot> {
        if !self.hover_frozen || self.frozen_layout.is_empty() {
            return (0..self.entries.len()).map(|i| (Some(i), None)).collect();
        }
        let mut placed = vec![false; self.entries.len()];
        let mut slots: Vec<AgentSlot> = Vec::with_capacity(self.frozen_layout.len());
        for (key, rows) in &self.frozen_layout {
            let index = self.entries.iter().position(|e| entry_key(e) == *key);
            if let Some(i) = index {
                placed[i] = true;
            }
            slots.push((index, Some(*rows)));
        }
        slots.extend(
            (0..self.entries.len())
                .filter(|i| !placed[*i])
                .map(|i| (Some(i), None)),
        );
        slots
    }

    fn unfreeze(&mut self) {
        self.hover_frozen = false;
        self.frozen_layout.clear();
        self.rebuild_entries();
    }

    /// The agents list's inputs changed. A hidden rail only notes when each
    /// displayed status changed and leaves the list to be rebuilt when it
    /// is next needed.
    fn rebuild_entries(&mut self) {
        if self.hidden {
            self.entries_stale = true;
            self.track_status_changes();
        } else {
            self.build_entries();
        }
    }

    /// Bring the agents list up to date if a hidden rail deferred it.
    pub fn ensure_entries(&mut self) {
        if self.entries_stale {
            self.build_entries();
        }
    }

    /// The span of the status `status` of `key`, given the start Zellij
    /// reports for it (0 when unknown).
    fn status_span(&self, key: &EntryKey, status: AttentionStatus, reported: u64) -> StatusSpan {
        let Some(previous) = self.status_since.get(key) else {
            return StatusSpan {
                status,
                since_ms: reported,
                active_ms: reported,
            };
        };
        if previous.status == status {
            return *previous;
        }
        // The status changed while this rail was watching: the reported
        // start is used only if it belongs to this change.
        let since_ms = if reported > previous.since_ms && reported <= self.now_ms {
            reported
        } else {
            self.now_ms
        };
        // Looking at a finished agent turns it idle, which must not move it
        // ahead of agents that finished later.
        let at_rest = |s| matches!(s, AttentionStatus::Done | AttentionStatus::Idle);
        let active_ms = if at_rest(previous.status) && at_rest(status) {
            previous.active_ms
        } else {
            since_ms
        };
        StatusSpan {
            status,
            since_ms,
            active_ms,
        }
    }

    /// Record the start of every pane's displayed status as of this event,
    /// so a status that changes while the list is not rebuilt is aged from
    /// the change and not from the later rebuild.
    fn track_status_changes(&mut self) {
        let mut observed: Vec<(EntryKey, AttentionStatus, u64)> = Vec::new();
        for (session, item) in &self.items {
            let status = display_status(&item.attention);
            let reported = reported_since(&item.attention, status);
            observed.push(((session.clone(), item.pane_id), status, reported));
        }
        let listed: BTreeSet<EntryKey> = observed.iter().map(|(key, _, _)| key.clone()).collect();
        for pane in self.panes.panes.values().flatten() {
            let key = (self.current_session.clone(), pane_id_of(pane));
            if listed.contains(&key) {
                continue;
            }
            let status = display_status(&pane.attention);
            let reported = reported_since(&pane.attention, status);
            observed.push((key, status, reported));
        }
        let since = observed
            .into_iter()
            .map(|(key, status, reported)| {
                let span = self.status_span(&key, status, reported);
                (key, span)
            })
            .collect();
        self.status_since = since;
    }

    fn build_entries(&mut self) {
        self.entries_stale = false;
        let mut entries = self.compute_entries();
        let mut since = BTreeMap::new();
        for entry in &mut entries {
            let key = entry_key(entry);
            let reported = reported_since(&entry.attention, entry.status);
            let span = self.status_span(&key, entry.status, reported);
            entry.since_ms = span.since_ms;
            entry.active_ms = span.active_ms;
            since.insert(key, span);
        }
        entries.sort_by(|a, b| {
            status_rank(&b.status)
                .cmp(&status_rank(&a.status))
                .then_with(|| b.is_agent.cmp(&a.is_agent))
                .then_with(|| b.active_ms.cmp(&a.active_ms))
                .then_with(|| a.app.cmp(&b.app).then_with(|| a.title.cmp(&b.title)))
                .then_with(|| a.session.cmp(&b.session))
                .then_with(|| a.tab_id.cmp(&b.tab_id))
                .then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        if self.hover_frozen && !self.display_order.is_empty() {
            // Entries not on screen yet go after the displayed ones, still
            // in urgency order (the sort is stable).
            entries.sort_by_key(|entry| {
                let key = entry_key(entry);
                self.display_order
                    .iter()
                    .position(|shown| *shown == key)
                    .unwrap_or(usize::MAX)
            });
        }
        self.display_order = entries.iter().map(entry_key).collect();
        self.status_since = since;
        self.entries = entries;
    }

    /// Entries across all sessions: agents (always, any state, and
    /// remembered completions), plus non-agent panes whose attention is
    /// worth acting on (needs you / failed / done). Unsorted, and without
    /// their times.
    fn compute_entries(&self) -> Vec<Entry> {
        // The global snapshot centers on attention. Merge in current-session
        // panes so agents reporting Idle remain discoverable.
        let mut items = self.items.clone();
        let mut focused: Option<PaneId> = None;
        let mut tasks: BTreeMap<PaneId, String> = BTreeMap::new();
        for (position, panes) in &self.panes.panes {
            let (tab_id, tab_name) = self
                .tabs
                .get(position)
                .cloned()
                .unwrap_or((*position, format!("Tab #{}", position + 1)));
            for pane in panes {
                let id = pane_id_of(pane);
                if let Some(task) = reported_task(pane) {
                    tasks.insert(id, task);
                }
                if pane.is_focused
                    && Some(*position) == self.active_tab
                    && !(pane.is_plugin && Some(pane.id) == self.own_plugin_id)
                {
                    focused = Some(id);
                }
                if items
                    .iter()
                    .any(|(session, item)| session == &self.current_session && item.pane_id == id)
                {
                    continue;
                }
                let status = display_status(&pane.attention);
                if pane_reporter(pane).is_some() || is_urgent(&status) {
                    items.push((
                        self.current_session.clone(),
                        AttentionItem {
                            pane_id: id,
                            tab_id,
                            tab_name: tab_name.clone(),
                            pane_title: pane.title.clone(),
                            attention: pane.attention.clone(),
                        },
                    ));
                }
            }
        }

        let mut entries: Vec<Entry> = Vec::new();
        for (session, item) in &items {
            let reporting = attention_reporter(&item.attention);
            let app = reporting
                .clone()
                .flatten()
                .or_else(|| {
                    self.agent_cache
                        .get(&(session.clone(), item.pane_id))
                        .cloned()
                })
                .or_else(|| reporting.map(|_| GENERIC_AGENT.to_string()));
            let is_agent = app.is_some();

            // The remembered completion supplements the live state, never
            // overrides it: an agent that finished earlier and is now
            // working or blocked must show its live state, while a pane
            // that went idle keeps showing what was worth remembering. A
            // muted pane shows as idle, so a muted agent stays listed and a
            // muted non-agent pane is not listed at all.
            let status = display_status(&item.attention);
            if !is_agent && !is_urgent(&status) {
                continue;
            }
            entries.push(Entry {
                session: session.clone(),
                pane_id: item.pane_id,
                is_agent,
                app,
                title: item.pane_title.clone(),
                tab_name: item.tab_name.clone(),
                tab_id: item.tab_id,
                status,
                attention: item.attention.clone(),
                since_ms: 0,
                active_ms: 0,
                focused: *session == self.current_session && Some(item.pane_id) == focused,
                // Program-status records reach the rail only through the
                // current session's pane inventory: Zellij does not share
                // other sessions' records, and an idle agent's attention
                // carries none of its reported text.
                task: if *session == self.current_session {
                    tasks.get(&item.pane_id).cloned().unwrap_or_default()
                } else {
                    String::new()
                },
            });
        }
        entries
    }

    // ------------------------------------------------------------ cursor

    /// The cursor's index in the agents list. If the selected entry
    /// vanished, the cursor moves to the entry now at its last index.
    pub fn resolve_cursor(&mut self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        if let Some(index) = self.entries.iter().position(|e| entry_key(e) == *selected) {
            self.selected_index = index;
            return Some(index);
        }
        if self.entries.is_empty() {
            self.selected = None;
            self.selected_index = 0;
            return None;
        }
        let index = self.selected_index.min(self.entries.len() - 1);
        self.selected = Some(entry_key(&self.entries[index]));
        self.selected_index = index;
        Some(index)
    }

    pub(crate) fn select(&mut self, index: usize) {
        self.selected = Some(entry_key(&self.entries[index]));
        self.selected_index = index;
        self.reveal_selection = true;
    }

    /// Whether this instance should act on `command`, which Zellij delivers
    /// to every rail with the same location and configuration, in every
    /// tab, shown or not. Exactly one rail of the session acts: the one
    /// with the lowest pane id in the tab the user is looking at; when that
    /// tab has no rail, the lowest-id rail of the session, and then only on
    /// commands that need no cursor, since a cursor command needs a cursor
    /// the user can see.
    /// Rails are told apart by plugin location alone, so all of them are
    /// assumed to share one configuration.
    pub fn owns_command(&self, command: RailCommand) -> bool {
        let Some(own_id) = self.own_plugin_id else {
            return false;
        };
        let panes = || {
            self.panes
                .panes
                .iter()
                .flat_map(|(position, panes)| panes.iter().map(move |pane| (*position, pane)))
                .filter(|(_, pane)| pane.is_plugin)
        };
        let Some((_, own)) = panes().find(|(_, pane)| pane.id == own_id) else {
            return false;
        };
        let rails: Vec<(usize, u32)> = panes()
            .filter(|(_, pane)| {
                pane.id == own_id || (own.plugin_url.is_some() && pane.plugin_url == own.plugin_url)
            })
            .map(|(position, pane)| (position, pane.id))
            .collect();
        let in_active_tab = rails
            .iter()
            .filter(|(position, _)| Some(*position) == self.active_tab)
            .map(|(_, id)| *id)
            .min();
        match in_active_tab {
            Some(owner) => owner == own_id,
            None => {
                command.needs_no_cursor() && rails.iter().map(|(_, id)| *id).min() == Some(own_id)
            }
        }
    }

    /// The cursor is in the Sessions section and that section is on screen.
    pub fn cursor_in_sessions(&self) -> bool {
        self.cursor_section == Section::Sessions && !self.sessions_off_screen
    }

    /// The agents-list cursor's index, when the cursor is in that section.
    pub fn agent_cursor(&mut self) -> Option<usize> {
        let cursor = self.resolve_cursor();
        cursor.filter(|_| !self.cursor_in_sessions())
    }

    /// Every session the session cursor can rest on, in the order drawn.
    pub fn session_targets(&self) -> Vec<String> {
        self.session_rows().into_iter().map(|r| r.name).collect()
    }

    /// The session cursor's index in `session_targets`. If its session
    /// vanished, the cursor moves to the session now at its last index.
    pub fn resolve_session_cursor(&mut self) -> Option<usize> {
        let selected = self.session_cursor.as_ref()?;
        let targets = self.session_targets();
        if let Some(index) = targets.iter().position(|name| name == selected) {
            self.session_cursor_index = index;
            return Some(index);
        }
        if targets.is_empty() {
            self.session_cursor = None;
            self.session_cursor_index = 0;
            return None;
        }
        let index = self.session_cursor_index.min(targets.len() - 1);
        self.session_cursor = Some(targets[index].clone());
        self.session_cursor_index = index;
        Some(index)
    }

    fn select_session(&mut self, index: usize) {
        if let Some(name) = self.session_targets().get(index) {
            self.session_cursor = Some(name.clone());
            self.session_cursor_index = index;
            self.reveal_session = true;
        }
    }

    pub fn run_command(&mut self, command: RailCommand) {
        // Any command answers a pending delete question with no.
        self.pending_delete = None;
        self.close_menu();
        self.ensure_entries();
        match command {
            RailCommand::SeenAll => {
                self.pending.push(HostAction::MarkAllSeen);
                return;
            }
            RailCommand::Section => {
                self.toggle_section();
                return;
            }
            RailCommand::Preview => {
                self.toggle_preview();
                return;
            }
            RailCommand::JumpUrgent | RailCommand::NextUrgent => {}
            _ if self.cursor_in_sessions() => {
                self.run_session_command(command);
                return;
            }
            _ => {}
        }
        if self.entries.is_empty() {
            return;
        }
        let cursor = self.resolve_cursor();
        let last = self.entries.len() - 1;
        match command {
            RailCommand::Next => self.select(cursor.map_or(0, |i| (i + 1).min(last))),
            RailCommand::Prev => self.select(cursor.map_or(last, |i| i.saturating_sub(1))),
            RailCommand::Open => {
                if let Some(index) = cursor {
                    self.activate_entry(index);
                }
            }
            RailCommand::JumpUrgent => {
                if let Some(index) = most_urgent(&self.entries) {
                    self.cursor_section = Section::Agents;
                    self.select(index);
                    self.activate_entry(index);
                }
            }
            RailCommand::NextUrgent => {
                let start = cursor
                    .filter(|_| !self.cursor_in_sessions())
                    .or_else(|| self.entries.iter().position(|e| e.focused));
                if let Some(index) = next_urgent(&self.entries, start) {
                    self.cursor_section = Section::Agents;
                    self.select(index);
                    self.activate_entry(index);
                }
            }
            RailCommand::Seen | RailCommand::Mute | RailCommand::Watch => {
                if let Some(index) = cursor {
                    let entry = &self.entries[index];
                    let (session, pane_id) = (entry.session.clone(), entry.pane_id);
                    self.pending.push(match command {
                        RailCommand::Seen => HostAction::MarkSeen { session, pane_id },
                        RailCommand::Mute => HostAction::ToggleMute { session, pane_id },
                        _ => HostAction::ToggleWatch { session, pane_id },
                    });
                }
            }
            RailCommand::Section
            | RailCommand::SeenAll
            | RailCommand::Delete
            | RailCommand::Preview => {}
        }
    }

    // ----------------------------------------------------------- preview

    /// Turn the preview on or off. Turning it on brings the cursor to the
    /// Agents list (onto its first entry if it had none), since the preview
    /// shows the agent under that cursor.
    fn toggle_preview(&mut self) {
        if !self.preview_enabled {
            self.notice = Some((
                "preview is not enabled (preview \"true\")".to_string(),
                self.now_ms + NOTICE_MS,
            ));
            return;
        }
        self.preview_on = !self.preview_on;
        if !self.preview_on {
            return;
        }
        self.cursor_section = Section::Agents;
        match self.resolve_cursor() {
            Some(_) => self.reveal_selection = true,
            None if !self.entries.is_empty() => self.select(0),
            None => {}
        }
    }

    /// The preview may be shown: enabled, asked for, permitted, and the
    /// rail's tab is on screen.
    pub fn preview_allowed(&self) -> bool {
        self.preview_enabled && self.preview_on && self.permission_granted && !self.hidden
    }

    /// The entry the preview should show: the agents cursor's, when the
    /// preview may be shown and the cursor is in the Agents list.
    pub fn preview_entry(&mut self) -> Option<usize> {
        if !self.preview_allowed() {
            return None;
        }
        self.agent_cursor()
    }

    /// The live view the last frame calls for. Only terminal panes can be
    /// viewed live; Zellij refuses plugin panes.
    fn wanted_preview(&self) -> Option<PreviewView> {
        if !self.preview_allowed() {
            return None;
        }
        let region = self.preview_region.as_ref()?;
        // Zellij paints the live view over the rail, so it would cover the
        // menu.
        if let Some(menu) = &self.menu_area {
            if menu.overlaps(region.y, region.rows) {
                return None;
            }
        }
        let (session, pane_id) = &region.key;
        if session.is_empty() || !matches!(pane_id, PaneId::Terminal(_)) {
            return None;
        }
        Some(PreviewView::new(
            session,
            *pane_id,
            region.x,
            region.y,
            region.cols,
            region.rows,
        ))
    }

    /// Ask Zellij for `view` unless it is what was last asked for.
    fn send_preview(&mut self, view: Option<PreviewView>) {
        if self.preview_sent == view {
            return;
        }
        self.preview_sent = view.clone();
        self.preview_state = None;
        self.pending.push(HostAction::SetPreview(view));
    }

    /// Remove the live view as soon as an event leaves nothing it should
    /// show: the preview was turned off or may not be shown, its entry is
    /// gone, or the cursor is no longer in the Agents list. A cursor that
    /// moved to another entry is followed by the next frame instead, which
    /// knows where that entry's preview goes.
    fn withdraw_invalid_preview(&mut self) {
        let Some(sent) = &self.preview_sent else {
            return;
        };
        let target = &sent.live_view().target;
        let key = (target.session.clone(), target.pane_id);
        let valid = self.preview_allowed()
            && self.entries.iter().any(|entry| entry_key(entry) == key)
            && self.agent_cursor().is_some();
        if !valid {
            self.send_preview(None);
        }
    }

    /// Follow Zellij's reports on the live view. Reports about a view the
    /// rail has since replaced or withdrawn are stale and ignored.
    fn on_preview_report(&mut self, report: PreviewReport) {
        let sent = self
            .preview_sent
            .as_ref()
            .map(|view| &view.live_view().target);
        if report.target.as_ref() != sent {
            return;
        }
        if report.target.is_none() {
            self.preview_state = None;
            return;
        }
        if report.resize_allowed || !report.view_only || report.input_captured {
            // The rail only ever asks for a view-only, non-resizing view.
            // A view reported otherwise could resize or type into the
            // agent's pane, so it is removed and the preview turned off.
            self.preview_on = false;
            self.send_preview(None);
            self.notice = Some((
                "preview stopped: Zellij did not keep it view-only".to_string(),
                self.now_ms + NOTICE_MS,
            ));
            return;
        }
        let refused = report.input_released_by == Some(LiveViewRelease::NotAllowed);
        let problem = match report.state {
            MirrorState::Closed(reason) if self.preview_state != Some(report.state) => {
                closed_reason(reason)
            }
            _ => None,
        };
        if let Some(problem) = problem.or(refused.then_some("refused by Zellij")) {
            self.notice = Some((format!("preview: {problem}"), self.now_ms + NOTICE_MS));
        }
        self.preview_state = Some(report.state);
    }

    /// Move the cursor to the other section. The Sessions section is
    /// skipped while the layout does not show it.
    fn toggle_section(&mut self) {
        if self.cursor_in_sessions() {
            self.cursor_section = Section::Agents;
            if self.resolve_cursor().is_some() {
                self.reveal_selection = true;
            }
        } else if !self.sessions_off_screen {
            self.cursor_section = Section::Sessions;
            let index = self.resolve_session_cursor().unwrap_or(0);
            self.select_session(index);
        }
    }

    fn run_session_command(&mut self, command: RailCommand) {
        let targets = self.session_targets();
        if targets.is_empty() {
            return;
        }
        let cursor = self.resolve_session_cursor();
        let last = targets.len() - 1;
        match command {
            RailCommand::Next => self.select_session(cursor.map_or(0, |i| (i + 1).min(last))),
            RailCommand::Prev => self.select_session(cursor.map_or(last, |i| i.saturating_sub(1))),
            RailCommand::Open => {
                if let Some(index) = cursor {
                    let name = targets[index].clone();
                    self.activate(&Hit::Session { name });
                }
            }
            RailCommand::Delete => {
                if let Some(name) = cursor.map(|i| targets[i].clone()) {
                    if self.is_deletable(&name) {
                        self.pending_delete = Some((name, self.now_ms + DELETE_CONFIRM_MS));
                    }
                }
            }
            _ => {}
        }
    }

    /// Any listed session but the rail's own can be deleted.
    pub(crate) fn is_deletable(&self, name: &str) -> bool {
        name != self.current_session && self.session_rows().iter().any(|row| row.name == name)
    }

    /// End `name` and delete its saved state, unless it is gone by now.
    pub(crate) fn delete_session(&mut self, name: &str) {
        if self.is_deletable(name) {
            self.pending
                .push(HostAction::DeleteSession(name.to_string()));
        } else {
            self.notice = Some((
                format!("not deleted: {name} is no longer listed"),
                self.now_ms + NOTICE_MS,
            ));
        }
    }

    /// The user said yes to deleting `name`, asked until `until`. The
    /// session is checked again, since the list may have changed while the
    /// question was shown.
    fn confirm_delete(&mut self, name: &str, until: u64) {
        if self.now_ms >= until || !self.cursor_in_sessions() {
            return;
        }
        self.delete_session(name);
    }

    fn activate_entry(&mut self, index: usize) {
        let entry = &self.entries[index];
        let hit = Hit::Item {
            session: entry.session.clone(),
            pane_id: entry.pane_id,
        };
        self.activate(&hit);
    }

    // ------------------------------------------------------------ timers

    fn on_timer(&mut self) {
        if self.wake_at.is_some_and(|at| self.now_ms + 20 >= at) {
            self.wake_at = None;
        }
        if self.hover_frozen && self.now_ms + 20 >= self.hover_until {
            self.unfreeze();
        }
        if self
            .pending_delete
            .as_ref()
            .is_some_and(|(_, until)| self.now_ms + 20 >= *until)
        {
            self.pending_delete = None;
        }
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, until)| self.now_ms + 20 >= *until)
        {
            self.notice = None;
        }
    }

    /// Arm a timer for the earliest moment something time-based changes:
    /// the end of a hover freeze, the next spinner frame, or the next
    /// elapsed-time label change. Nothing is armed while the rail is hidden
    /// or shows nothing that changes over time.
    pub fn plan_timers(&mut self) {
        let now = self.now_ms;
        if self.wake_at.is_some_and(|at| at + 1000 < now) {
            // That timer's event never arrived; do not wait on it.
            self.wake_at = None;
        }
        let mut next: Option<u64> = None;
        let mut want = |at: u64| next = Some(next.map_or(at, |n: u64| n.min(at)));
        if self.hover_frozen {
            want(self.hover_until);
        }
        if self.session_list_due && self.may_read_session_list() {
            want(self.session_list_ready_at);
        }
        if let Some((_, until)) = &self.pending_delete {
            want(*until);
        }
        if let Some((_, until)) = &self.notice {
            want(*until);
        }
        if !self.hidden && !self.permission_denied {
            if self.animation.spinner {
                want((now / SPINNER_STEP_MS + 1) * SPINNER_STEP_MS);
            }
            if let Some(at) = self.animation.next_label_change {
                want(at);
            }
        }
        let Some(at) = next else {
            return;
        };
        if self.wake_at.is_none_or(|armed| at < armed) {
            let delay = at.saturating_sub(now).max(50);
            self.pending
                .push(HostAction::ArmTimer(delay.min(u64::from(u32::MAX)) as u32));
            self.wake_at = Some(now + delay);
        }
    }

    // ------------------------------------------------------ session list

    /// Only a rail the user can see reads the session list: Zellij
    /// broadcasts the result to every rail of the session, so one read is
    /// enough for all of them.
    fn may_read_session_list(&self) -> bool {
        self.permission_granted && !self.hidden
    }

    /// Ask for a session-list read unless one was made too recently to be
    /// worth repeating: for triggers that mean "the list may be stale"
    /// rather than "the sessions just changed".
    fn want_fresh_session_list(&mut self) {
        if self.now_ms >= self.session_list_ready_at {
            self.session_list_due = true;
        }
    }

    /// Ask for a session-list read once the session the user is switching
    /// to has had time to start.
    fn want_session_list_after_switch(&mut self) {
        self.session_list_due = true;
        self.session_list_ready_at = self
            .session_list_ready_at
            .max(self.now_ms + SESSION_LIST_INTERVAL_MS);
    }

    /// Make the wanted session-list read once this rail may and the minimum
    /// interval has passed; until then a timer for the end of the interval
    /// is kept armed (see `plan_timers`).
    fn plan_session_list(&mut self) {
        if self.session_list_due
            && self.may_read_session_list()
            && self.now_ms >= self.session_list_ready_at
        {
            self.session_list_due = false;
            self.session_list_ready_at = self.now_ms + SESSION_LIST_INTERVAL_MS;
            self.pending.push(HostAction::RefreshSessionList);
        }
    }

    // ------------------------------------------------------------- mouse

    fn in_area(area: (usize, usize), row: usize) -> bool {
        row >= area.0 && row < area.1
    }

    /// Track pointer motion: hovering the agents section holds its order.
    fn note_hover(&mut self, line: isize) {
        let row = line.max(0) as usize;
        if line >= 0 && Self::in_area(self.agents_area, row) {
            if !self.hover_frozen {
                self.hover_frozen = true;
                self.frozen_layout = self.shown_layout.clone();
                if !self.frozen_layout.is_empty() {
                    self.display_order =
                        self.frozen_layout.iter().map(|(k, _)| k.clone()).collect();
                }
            }
            self.hover_until = self.now_ms + HOVER_FREEZE_MS;
        } else if self.hover_frozen {
            self.unfreeze();
        }
    }

    pub fn handle_mouse(&mut self, mouse: Mouse) {
        match mouse {
            Mouse::Hover(line, column) => {
                if self.outside_pane(line, column) {
                    // Zellij reports the pointer leaving the pane as a hover
                    // outside it; the pointer is no longer over any row.
                    self.close_menu();
                    if self.hover_frozen {
                        self.unfreeze();
                    }
                } else if self.menu.is_some() {
                    self.hover_menu(line);
                } else {
                    self.set_scroll_target(line);
                    self.note_hover(line);
                }
            }
            Mouse::RightClick(line, column) => {
                self.pending_delete = None;
                self.open_menu(line, column);
            }
            Mouse::LeftClick(line, _) if self.menu.is_some() => self.click_menu(line),
            Mouse::LeftClick(line, column) => {
                self.pending_delete = None;
                self.set_scroll_target(line);
                let row = line.max(0) as usize;
                if let Some(hit) = self.hit_at(row, column).cloned() {
                    self.activate(&hit);
                }
            }
            Mouse::ScrollUp(count) => {
                self.close_menu();
                self.scroll_target_by(-(count.max(1) as isize));
            }
            Mouse::ScrollDown(count) => {
                self.close_menu();
                self.scroll_target_by(count.max(1) as isize);
            }
            _ => {}
        }
    }

    /// A pointer position beyond the last rendered frame.
    pub(crate) fn outside_pane(&self, line: isize, column: usize) -> bool {
        let (rows, cols) = self.frame_size;
        line < 0 || (rows > 0 && line as usize >= rows) || (cols > 0 && column >= cols)
    }

    fn set_scroll_target(&mut self, line: isize) {
        let row = line.max(0) as usize;
        if Self::in_area(self.agents_area, row) {
            self.scroll_target = Section::Agents;
        } else if Self::in_area(self.sessions_area, row) {
            self.scroll_target = Section::Sessions;
        }
    }

    fn scroll_target_by(&mut self, delta: isize) {
        let (scroll, max) = match self.scroll_target {
            Section::Sessions => (&mut self.sessions_scroll, self.sessions_max_scroll),
            Section::Agents => (&mut self.agents_scroll, self.agents_max_scroll),
        };
        let moved = if delta < 0 {
            scroll.saturating_sub(delta.unsigned_abs())
        } else {
            scroll.saturating_add(delta as usize)
        };
        *scroll = moved.min(max);
    }

    pub(crate) fn hit_at(&self, row: usize, column: usize) -> Option<&Hit> {
        self.hits
            .iter()
            .find(|(y, x0, x1, _)| *y == row && column >= *x0 && column < *x1)
            .map(|(_, _, _, hit)| hit)
    }

    pub(crate) fn activate(&mut self, hit: &Hit) {
        match hit {
            Hit::Item { session, pane_id } => {
                self.pending.push(HostAction::MarkSeen {
                    session: session.clone(),
                    pane_id: *pane_id,
                });
                let focus = if session == &self.current_session {
                    match pane_id {
                        PaneId::Terminal(id) => HostAction::FocusTerminal(*id),
                        PaneId::Plugin(id) => HostAction::FocusPlugin(*id),
                    }
                } else {
                    // Focusing a pane of another session switches to it.
                    self.want_session_list_after_switch();
                    HostAction::FocusSessionPane {
                        session: session.clone(),
                        pane_id: *pane_id,
                    }
                };
                self.pending.push(focus);
            }
            Hit::Session { name } => {
                if name != &self.current_session {
                    self.want_session_list_after_switch();
                    self.pending.push(HostAction::SwitchSession(name.clone()));
                }
            }
        }
    }
}

/// The parts of a `LiveViewStateChanged` event the rail acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewReport {
    pub target: Option<PaneAddress>,
    pub state: MirrorState,
    pub input_captured: bool,
    pub input_released_by: Option<LiveViewRelease>,
    pub resize_allowed: bool,
    pub view_only: bool,
}

/// Why a live view closed, worded for the user, or `None` when the close
/// is the agent going away: its pane closed or its session ended, which the
/// list shows by itself.
fn closed_reason(reason: MirrorClosedReason) -> Option<&'static str> {
    match reason {
        MirrorClosedReason::PaneClosed | MirrorClosedReason::SessionEnding => None,
        MirrorClosedReason::PaneNotFound => Some("pane not found"),
        MirrorClosedReason::Rejected => Some("refused by the pane's session"),
        MirrorClosedReason::VersionMismatch => Some("session runs another Zellij version"),
        MirrorClosedReason::UnsupportedHost => Some("unsupported host"),
        MirrorClosedReason::ConnectionFailed => Some("could not connect"),
        MirrorClosedReason::ConnectionLost => Some("connection lost"),
        MirrorClosedReason::ProtocolError => Some("protocol error"),
        MirrorClosedReason::ContainsViewer => Some("the pane contains this rail"),
    }
}

/// What the program in a pane reported it is doing, from its program-status
/// records: the first message, else the first title, looking at the root
/// record (the program's own) before the records of its subtasks. `None`
/// when no record has either.
fn reported_task(pane: &PaneInfo) -> Option<String> {
    let records = &pane.program_status;
    let root_first = || {
        records
            .iter()
            .filter(|record| record.is_root())
            .chain(records.iter().filter(|record| !record.is_root()))
    };
    let given = |text: &Option<String>| text.clone().filter(|t| !t.trim().is_empty());
    root_first()
        .find_map(|record| given(&record.msg))
        .or_else(|| root_first().find_map(|record| given(&record.title)))
}

/// The other session that was renamed between two attention snapshots'
/// session-name sets, as `(old, new)`: when exactly one name other than
/// `current` left and exactly one arrived, the two are taken to be the same
/// session. Any other difference (sessions starting, ending or failing to
/// answer, several at once) is not read as a rename.
fn renamed_peer(
    previous: &BTreeSet<String>,
    names: &BTreeSet<String>,
    current: &str,
) -> Option<(String, String)> {
    let mut gone = previous.difference(names).filter(|name| *name != current);
    let mut arrived = names.difference(previous).filter(|name| *name != current);
    match (gone.next(), gone.next(), arrived.next(), arrived.next()) {
        (Some(old), None, Some(new), None) => Some((old.clone(), new.clone())),
        _ => None,
    }
}

fn is_urgent(status: &AttentionStatus) -> bool {
    matches!(
        status,
        AttentionStatus::NeedsYou | AttentionStatus::Failed | AttentionStatus::Done
    )
}

/// Highest priority of `status` and all the non-zero counts.
pub fn aggregate(status: &AttentionStatus, counts: &AttentionCounts) -> AttentionStatus {
    if counts.needs_you > 0 {
        return AttentionStatus::NeedsYou;
    }
    if counts.failed > 0 {
        return AttentionStatus::Failed;
    }
    if status_rank(status) >= status_rank(&AttentionStatus::Done) {
        return *status;
    }
    if counts.done > 0 {
        return AttentionStatus::Done;
    }
    if counts.working > 0 {
        return AttentionStatus::Working;
    }
    *status
}

/// When the displayed status `status` of a pane with `attention` began, as
/// reported by Zellij, or 0.
fn reported_since(attention: &PaneAttention, status: AttentionStatus) -> u64 {
    if attention.status == status {
        return attention.since_ms;
    }
    attention
        .remembered
        .as_ref()
        .filter(|remembered| remembered.status == status)
        .map_or(0, |remembered| remembered.since_ms)
}

/// Index of the most urgent entry (needs-you, then failed, then done),
/// earliest in list order on ties. `None` when nothing is urgent.
pub fn most_urgent(entries: &[Entry]) -> Option<usize> {
    let floor = status_rank(&AttentionStatus::Done);
    let mut best: Option<(usize, u8)> = None;
    for (index, entry) in entries.iter().enumerate() {
        let rank = status_rank(&entry.status);
        if rank >= floor && best.is_none_or(|(_, r)| rank > r) {
            best = Some((index, rank));
        }
    }
    best.map(|(index, _)| index)
}

/// Index of the first urgent entry (needs-you, failed or done) after
/// `start` in list order, wrapping around; from the top when there is no
/// `start`. The focused pane is skipped while another urgent entry exists,
/// so the command always moves somewhere new. `None` when nothing is
/// urgent.
pub fn next_urgent(entries: &[Entry], start: Option<usize>) -> Option<usize> {
    let count = entries.len();
    let order: Vec<usize> = match start {
        Some(start) => (1..=count).map(|step| (start + step) % count).collect(),
        None => (0..count).collect(),
    };
    let urgent: Vec<usize> = order
        .into_iter()
        .filter(|i| is_urgent(&entries[*i].status))
        .collect();
    urgent
        .iter()
        .copied()
        .find(|i| !entries[*i].focused)
        .or(urgent.first().copied())
}

/// Smallest change to a whole-entry scroll offset that keeps entry `index`
/// fully visible in `content_height` rows, given each entry's row count.
pub fn reveal_scroll(
    scroll: usize,
    index: usize,
    entry_rows: &[usize],
    content_height: usize,
) -> usize {
    if index >= entry_rows.len() {
        return scroll;
    }
    if index < scroll {
        return index;
    }
    let mut scroll = scroll;
    while scroll < index && entry_rows[scroll..=index].iter().sum::<usize>() > content_height {
        scroll += 1;
    }
    scroll
}

fn pane_id_of(pane: &PaneInfo) -> PaneId {
    if pane.is_plugin {
        PaneId::Plugin(pane.id)
    } else {
        PaneId::Terminal(pane.id)
    }
}

/// Whether a current-session pane is a program reporting its own status
/// (`Some`), with the app name it reports when it gives one. Its records
/// are the lasting evidence: an idle agent keeps its record while its
/// attention stops naming it, and clearing or exiting drops the records.
fn pane_reporter(pane: &PaneInfo) -> Option<Option<String>> {
    let named = pane
        .program_status
        .iter()
        .find(|record| record.is_root())
        .and_then(|record| record.app.clone())
        .or_else(|| {
            pane.program_status
                .iter()
                .find_map(|record| record.app.clone())
        });
    match (named, attention_reporter(&pane.attention)) {
        (Some(name), _) => Some(Some(name)),
        (None, Some(reported)) => Some(reported),
        (None, None) => (!pane.program_status.is_empty()).then_some(None),
    }
}

/// Whether a pane's attention comes from the pane's own status reports
/// (OSC 7501) (`Some`), with the app name when it gives one.
fn attention_reporter(attention: &PaneAttention) -> Option<Option<String>> {
    (matches!(attention.source, Some(AttentionSource::ProgramStatus))
        || attention.detail.app.is_some())
    .then(|| attention.detail.app.clone())
}

/// Priority between the pane's live attention status and its remembered
/// (recently reported) status:
/// 1. A live needs-you/failed state always wins.
/// 2. A remembered blocked/failed record (e.g. a blocked subagent while the
///    root task keeps working) outranks live working/done.
/// 3. Any other live activity (working/done) wins over a stale remembered
///    completion.
/// 4. An idle/quiet pane shows what was worth remembering, if anything —
///    this is what keeps completed agents listed.
///
/// A muted pane is never urgent: whatever the live or remembered status,
/// it shows as idle.
fn display_status(attention: &PaneAttention) -> AttentionStatus {
    if attention.is_muted() {
        return AttentionStatus::Idle;
    }
    let current = attention.status;
    let remembered = attention.remembered.as_ref().map(|r| r.status);
    if matches!(current, AttentionStatus::NeedsYou | AttentionStatus::Failed) {
        return current;
    }
    if let Some(remembered @ (AttentionStatus::NeedsYou | AttentionStatus::Failed)) = remembered {
        return remembered;
    }
    if status_rank(&current) >= status_rank(&AttentionStatus::Working) {
        return current;
    }
    remembered.unwrap_or(current)
}
