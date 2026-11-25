//! State for the attention rail.
//!
//! Everything here is push-fed by Zellij events:
//! - `GlobalAttentionUpdate` gives attention items and counts for every
//!   session that answered Zellij's cross-session attention query, including
//!   remembered statuses.
//! - `SessionUpdate` lists every running session (whether or not it answered
//!   that query) and the exited sessions that can be resurrected.
//! - `TabUpdate` and `PaneUpdate` provide the current session's full pane
//!   inventory, including agents that are currently idle.
//! - `PaneAttentionChanged` refreshes a single pane's attention in place.
//! - `ModeUpdate` carries the theme the palette is derived from.
//!
//! No polling, no subprocesses, no blocking host calls on any event path.
//! The agents list is rebuilt only when an event changes its inputs, and an
//! event reports a redraw only when what would be drawn actually changed
//! (there is one rail per tab, so redundant redraws multiply).
//!
//! Agent identity outlives a single snapshot: a pane that reported its own
//! status (OSC 7501) is remembered in `agent_cache` keyed by
//! `(session, pane_id)`, so an agent that finishes — current attention back
//! to Idle, completion kept in `attention.remembered` — still shows as that
//! agent with its done state instead of vanishing from the list.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::time::Duration;

use zellij_tile::prelude::*;

use crate::host::HostAction;
use crate::palette::Palette;
use crate::status::{status_rank, SPINNER};

/// How long the agents list keeps its displayed order after the last mouse
/// movement over it, so a row cannot move under a pointer that is about to
/// click it.
const HOVER_FREEZE_MS: u64 = 1500;

/// The working glyph advances once per this many milliseconds.
pub const SPINNER_STEP_MS: u64 = 1000;

/// A clickable region produced during render, consumed on the next mouse
/// event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    /// A running or resurrectable session; switching to it attaches to (or
    /// resurrects) it.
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
    /// The pane has focus in the tab the user is looking at.
    pub focused: bool,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollTarget {
    Sessions,
    #[default]
    Agents,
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

/// Commands accepted from pipes (e.g. a `MessagePlugin` keybind) and, for
/// the cursor ones, from keys while the rail pane is focused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailCommand {
    /// Focus the most urgent entry: needs-you, then failed, then done.
    JumpUrgent,
    Next,
    Prev,
    Open,
}

impl RailCommand {
    pub fn from_pipe_name(name: &str) -> Option<RailCommand> {
        match name {
            "jump-urgent" => Some(RailCommand::JumpUrgent),
            "rail-next" => Some(RailCommand::Next),
            "rail-prev" => Some(RailCommand::Prev),
            "rail-open" => Some(RailCommand::Open),
            _ => None,
        }
    }

    pub fn from_key(key: &KeyWithModifier) -> Option<RailCommand> {
        if !key.has_no_modifiers() {
            return None;
        }
        match key.bare_key {
            BareKey::Char('j') | BareKey::Down => Some(RailCommand::Next),
            BareKey::Char('k') | BareKey::Up => Some(RailCommand::Prev),
            BareKey::Enter => Some(RailCommand::Open),
            _ => None,
        }
    }
}

/// Identity of an agents-list entry; stable across re-sorting.
pub type EntryKey = (String, PaneId);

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

    /// The session this rail runs in.
    pub current_session: String,
    /// Every attention item of every answering session, with its session.
    pub items: Vec<(String, AttentionItem)>,
    /// Sessions that answered the attention query, with their aggregates.
    pub sessions: Vec<GlobalSessionAttention>,
    /// Every running session, from SessionUpdate.
    pub live_sessions: Vec<String>,
    /// Exited sessions that can be resurrected, most recent first.
    pub resurrectable: Vec<String>,
    /// Current-session tabs (position → (tab id, name)) and panes.
    /// PaneUpdate includes idle panes omitted from the attention snapshot.
    pub tabs: BTreeMap<usize, (usize, String)>,
    pub panes: PaneManifest,
    /// Panes that have ever reported their own status, keyed by
    /// (session, pane id): the app name they reported. Reconciled against
    /// attention items and the current session's pane inventory.
    pub agent_cache: BTreeMap<(String, PaneId), String>,

    /// The agents list, rebuilt whenever its inputs change.
    entries: Vec<Entry>,
    /// Displayed status of each entry and when it began.
    status_since: BTreeMap<EntryKey, (AttentionStatus, u64)>,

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
    pub scroll_target: ScrollTarget,

    /// Position of the tab the user is looking at, from TabUpdate.
    pub active_tab: Option<usize>,
    /// This plugin instance's own pane id, used to find the tab it lives in.
    pub own_plugin_id: Option<u32>,
    /// The user refused the requested permissions; the rail cannot show or
    /// do anything until the plugin is reloaded and they are granted.
    pub permission_denied: bool,
    /// The rail's tab is not on screen; nothing time-based is scheduled.
    pub hidden: bool,

    /// Keyboard cursor over the agents list, by entry identity so it follows
    /// the entry through re-sorting.
    pub selected: Option<EntryKey>,
    /// Last list index of the cursor, used to land on a neighbour when the
    /// selected entry disappears.
    pub selected_index: usize,
    /// Set when the cursor moves; the next render scrolls it into view.
    pub reveal_selection: bool,

    /// Entry identities in the order last built.
    display_order: Vec<EntryKey>,
    /// While the pointer moves over the agents section the built order is
    /// kept, so a status change cannot shift rows into a pending click.
    pub hover_frozen: bool,
    hover_until: u64,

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
                if !self.selectable {
                    // The rail is glance-and-click; keep it out of focus
                    // cycling so pane navigation skips it.
                    self.pending.push(HostAction::SetSelectable(false));
                }
            }
            Event::PermissionRequestResult(PermissionStatus::Denied) => {
                // Stays selectable so the user can focus it to reload.
                self.permission_denied = true;
            }
            Event::GlobalAttentionUpdate(global) => self.set_global_attention(global),
            Event::PaneAttentionChanged(pane_id, attention) => {
                self.update_pane_attention(pane_id, attention)
            }
            Event::TabUpdate(tabs) => self.set_tabs(tabs),
            Event::PaneUpdate(panes) => self.set_panes(panes),
            Event::SessionUpdate(sessions, resurrectable) => {
                self.set_sessions(sessions, resurrectable)
            }
            Event::ModeUpdate(mode) => self.set_theme(mode.style.colors),
            Event::Visible(visible) => {
                self.hidden = !visible;
                force = visible;
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Key(key) => {
                if let Some(command) = RailCommand::from_key(&key) {
                    self.run_command(command);
                }
            }
            Event::Timer(_) => self.on_timer(),
            _ => {}
        }
        self.plan_timers();
        force || self.view_changed()
    }

    /// A named pipe message at time `now_ms`. Returns whether a redraw is
    /// needed.
    pub fn handle_pipe(&mut self, name: &str, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        if let Some(command) = RailCommand::from_pipe_name(name) {
            if self.owns_shared_commands() {
                self.run_command(command);
            }
        }
        self.plan_timers();
        self.view_changed()
    }

    /// Render a frame at time `now_ms` and record what it showed.
    pub fn frame(&mut self, rows: usize, cols: usize, now_ms: u64) -> String {
        self.now_ms = now_ms;
        let out = crate::render::render(self, rows, cols);
        self.drawn = Some(self.view_fingerprint());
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
        self.palette.hash(&mut h);
        self.current_session.hash(&mut h);
        self.session_rows().hash(&mut h);
        self.resurrectable.hash(&mut h);
        let frame = self.spinner_frame();
        for entry in &self.entries {
            entry.session.hash(&mut h);
            entry.pane_id.hash(&mut h);
            entry.status.hash(&mut h);
            entry.app.hash(&mut h);
            entry.title.hash(&mut h);
            entry.tab_name.hash(&mut h);
            entry.focused.hash(&mut h);
            crate::render::entry_message(entry).hash(&mut h);
            crate::render::age_label(entry.since_ms, self.now_ms).hash(&mut h);
            if entry.status == AttentionStatus::Working {
                frame.hash(&mut h);
            }
        }
        self.selected.hash(&mut h);
        self.sessions_scroll.hash(&mut h);
        self.agents_scroll.hash(&mut h);
        h.finish()
    }

    pub fn spinner_frame(&self) -> usize {
        ((self.now_ms / SPINNER_STEP_MS) % SPINNER.len() as u64) as usize
    }

    // ------------------------------------------------------------- state

    pub fn set_global_attention(&mut self, global: GlobalAttention) {
        self.set_current_session(&global.current_session);
        self.sessions = global.sessions;
        self.items = global
            .items
            .into_iter()
            .map(|item| (item.session, item.item))
            .collect();
        if self.badge_colors != global.badge_colors {
            self.badge_colors = global.badge_colors;
            self.refresh_palette();
        }
        self.reconcile_agent_cache();
        self.rebuild_entries();
    }

    fn set_current_session(&mut self, name: &str) {
        if name.is_empty() || self.current_session == name {
            return;
        }
        if !self.current_session.is_empty() {
            // PaneUpdate/TabUpdate describe only the active session; never
            // attribute the previous session's panes to the new one.
            self.panes = PaneManifest::default();
            self.tabs.clear();
            self.active_tab = None;
        }
        self.current_session = name.to_string();
    }

    pub fn set_sessions(&mut self, sessions: Vec<SessionInfo>, resurrectable: Vec<(String, Duration)>) {
        if let Some(current) = sessions.iter().find(|s| s.is_current_session) {
            if self.current_session.is_empty() {
                self.set_current_session(&current.name);
                self.rebuild_entries();
            }
        }
        let live: BTreeSet<String> = sessions.into_iter().map(|s| s.name).collect();
        let mut exited: Vec<(String, Duration)> = resurrectable
            .into_iter()
            .filter(|(name, _)| !live.contains(name))
            .collect();
        exited.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        self.live_sessions = live.into_iter().collect();
        self.resurrectable = exited.into_iter().map(|(name, _)| name).collect();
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
        for (id, app) in self.current_reporters() {
            self.agent_cache
                .insert((self.current_session.clone(), id), app);
        }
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

    fn current_reporters(&self) -> Vec<(PaneId, String)> {
        self.panes
            .panes
            .values()
            .flatten()
            .filter_map(|pane| pane_reporter_app(pane).map(|app| (pane_id_of(pane), app)))
            .collect()
    }

    fn reconcile_agent_cache(&mut self) {
        let mut live: BTreeMap<(String, PaneId), String> = BTreeMap::new();
        for (session, item) in &self.items {
            if let Some(app) = reporter_app(&item.attention) {
                live.insert((session.clone(), item.pane_id), app);
            }
        }
        for (id, app) in self.current_reporters() {
            live.insert((self.current_session.clone(), id), app);
        }
        for (key, app) in &self.agent_cache {
            let still_exists = self
                .items
                .iter()
                .any(|(session, item)| session == &key.0 && item.pane_id == key.1)
                || (key.0 == self.current_session
                    && self
                        .panes
                        .panes
                        .values()
                        .flatten()
                        .any(|pane| pane_id_of(pane) == key.1));
            if still_exists && !live.contains_key(key) {
                live.insert(key.clone(), app.clone());
            }
        }
        self.agent_cache = live;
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

    /// The agents list, sorted by urgency.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    fn rebuild_entries(&mut self) {
        let mut entries = self.compute_entries();
        let now = self.now_ms;
        let mut since = BTreeMap::new();
        for entry in &mut entries {
            let key = entry_key(entry);
            let reported = reported_since(entry);
            let start = match self.status_since.get(&key) {
                Some((status, start)) if *status == entry.status => *start,
                // The status changed while this rail was watching: the
                // reported start is used only if it belongs to this change.
                Some((_, previous)) => {
                    if reported > *previous && reported <= now {
                        reported
                    } else {
                        now
                    }
                }
                None => reported,
            };
            entry.since_ms = start;
            since.insert(key, (entry.status, start));
        }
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
    /// worth acting on (needs you / failed / done). Sorted by urgency.
    fn compute_entries(&self) -> Vec<Entry> {
        // The global snapshot centers on attention. Merge in current-session
        // panes so agents reporting Idle remain discoverable.
        let mut items = self.items.clone();
        let mut focused: Option<PaneId> = None;
        for (position, panes) in &self.panes.panes {
            let (tab_id, tab_name) = self
                .tabs
                .get(position)
                .cloned()
                .unwrap_or((*position, format!("Tab #{}", position + 1)));
            for pane in panes {
                let id = pane_id_of(pane);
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
                let app = pane_reporter_app(pane).or_else(|| {
                    self.agent_cache
                        .get(&(self.current_session.clone(), id))
                        .cloned()
                });
                let status = display_status(
                    &pane.attention.status,
                    pane.attention.remembered.as_ref().map(|r| r.status),
                );
                if app.is_some() || is_urgent(&status) {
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
            let cached_app = self.agent_cache.get(&(session.clone(), item.pane_id));
            let app = reporter_app(&item.attention).or_else(|| cached_app.cloned());
            let is_agent = app.is_some();

            // The remembered completion supplements the live state, never
            // overrides it: an agent that finished earlier and is now
            // working or blocked must show its live state, while a pane
            // that went idle keeps showing what was worth remembering.
            let status = display_status(
                &item.attention.status,
                item.attention.remembered.as_ref().map(|r| r.status),
            );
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
                focused: *session == self.current_session && Some(item.pane_id) == focused,
            });
        }
        entries.sort_by(|a, b| {
            status_rank(&b.status)
                .cmp(&status_rank(&a.status))
                .then_with(|| b.is_agent.cmp(&a.is_agent))
                .then_with(|| a.app.cmp(&b.app).then_with(|| a.title.cmp(&b.title)))
                .then_with(|| a.session.cmp(&b.session))
                .then_with(|| a.tab_id.cmp(&b.tab_id))
                .then_with(|| a.pane_id.cmp(&b.pane_id))
        });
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

    fn select(&mut self, index: usize) {
        self.selected = Some(entry_key(&self.entries[index]));
        self.selected_index = index;
        self.reveal_selection = true;
    }

    /// Whether this instance should act on a command delivered to every
    /// rail instance (one per tab): only the instance in the tab the user is
    /// looking at does.
    pub fn owns_shared_commands(&self) -> bool {
        let Some(own_id) = self.own_plugin_id else {
            return false;
        };
        let own_tab = self
            .panes
            .panes
            .iter()
            .find(|(_, panes)| panes.iter().any(|p| p.is_plugin && p.id == own_id))
            .map(|(position, _)| *position);
        own_tab.is_some() && own_tab == self.active_tab
    }

    pub fn run_command(&mut self, command: RailCommand) {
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
                    self.select(index);
                    self.activate_entry(index);
                }
            }
        }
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
            self.hover_frozen = false;
            self.rebuild_entries();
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

    // ------------------------------------------------------------- mouse

    fn in_area(area: (usize, usize), row: usize) -> bool {
        row >= area.0 && row < area.1
    }

    /// Track pointer motion: hovering the agents section holds its order.
    fn note_hover(&mut self, line: isize) {
        let row = line.max(0) as usize;
        if line >= 0 && Self::in_area(self.agents_area, row) {
            self.hover_frozen = true;
            self.hover_until = self.now_ms + HOVER_FREEZE_MS;
        } else if std::mem::take(&mut self.hover_frozen) {
            self.rebuild_entries();
        }
    }

    pub fn handle_mouse(&mut self, mouse: Mouse) {
        match mouse {
            Mouse::Hover(line, _) => {
                self.set_scroll_target(line);
                self.note_hover(line);
            }
            Mouse::LeftClick(line, column) => {
                self.set_scroll_target(line);
                let row = line.max(0) as usize;
                if let Some(hit) = self.hit_at(row, column).cloned() {
                    self.activate(&hit);
                }
            }
            Mouse::ScrollUp(count) => self.scroll_target_by(-(count.max(1) as isize)),
            Mouse::ScrollDown(count) => self.scroll_target_by(count.max(1) as isize),
            _ => {}
        }
    }

    fn set_scroll_target(&mut self, line: isize) {
        let row = line.max(0) as usize;
        if Self::in_area(self.agents_area, row) {
            self.scroll_target = ScrollTarget::Agents;
        } else if Self::in_area(self.sessions_area, row) {
            self.scroll_target = ScrollTarget::Sessions;
        }
    }

    fn scroll_target_by(&mut self, delta: isize) {
        let (scroll, max) = match self.scroll_target {
            ScrollTarget::Sessions => (&mut self.sessions_scroll, self.sessions_max_scroll),
            ScrollTarget::Agents => (&mut self.agents_scroll, self.agents_max_scroll),
        };
        let moved = if delta < 0 {
            scroll.saturating_sub(delta.unsigned_abs())
        } else {
            scroll.saturating_add(delta as usize)
        };
        *scroll = moved.min(max);
    }

    fn hit_at(&self, row: usize, column: usize) -> Option<&Hit> {
        self.hits
            .iter()
            .find(|(y, x0, x1, _)| *y == row && column >= *x0 && column < *x1)
            .map(|(_, _, _, hit)| hit)
    }

    fn activate(&mut self, hit: &Hit) {
        match hit {
            Hit::Item { session, pane_id } => {
                self.pending.push(HostAction::MarkSeen {
                    session: session.clone(),
                    pane_id: *pane_id,
                });
                self.pending.push(if session == &self.current_session {
                    match pane_id {
                        PaneId::Terminal(id) => HostAction::FocusTerminal(*id),
                        PaneId::Plugin(id) => HostAction::FocusPlugin(*id),
                    }
                } else {
                    HostAction::FocusSessionPane {
                        session: session.clone(),
                        pane_id: *pane_id,
                    }
                });
            }
            Hit::Session { name } => {
                if name != &self.current_session {
                    self.pending.push(HostAction::SwitchSession(name.clone()));
                }
            }
        }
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

/// When the displayed status began, as reported by Zellij, or 0.
fn reported_since(entry: &Entry) -> u64 {
    if entry.attention.status == entry.status {
        return entry.attention.since_ms;
    }
    entry
        .attention
        .remembered
        .as_ref()
        .filter(|remembered| remembered.status == entry.status)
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

/// The app name a current pane reports through PaneUpdate, if any.
fn pane_reporter_app(pane: &PaneInfo) -> Option<String> {
    pane.program_status
        .iter()
        .find(|record| record.is_root())
        .and_then(|record| record.app.clone())
        .or_else(|| {
            pane.program_status
                .iter()
                .find_map(|record| record.app.clone())
        })
        .or_else(|| reporter_app(&pane.attention))
        .or_else(|| (!pane.program_status.is_empty()).then(|| "agent".to_string()))
}

/// The app name a pane is currently reporting (OSC 7501), if any.
fn reporter_app(attention: &PaneAttention) -> Option<String> {
    if matches!(attention.source, Some(AttentionSource::ProgramStatus))
        || attention.detail.app.is_some()
    {
        Some(
            attention
                .detail
                .app
                .clone()
                .unwrap_or_else(|| "agent".into()),
        )
    } else {
        None
    }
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
fn display_status(
    current: &AttentionStatus,
    remembered: Option<AttentionStatus>,
) -> AttentionStatus {
    if matches!(current, AttentionStatus::NeedsYou | AttentionStatus::Failed) {
        return *current;
    }
    if let Some(remembered @ (AttentionStatus::NeedsYou | AttentionStatus::Failed)) = remembered {
        return remembered;
    }
    if status_rank(current) >= status_rank(&AttentionStatus::Working) {
        return *current;
    }
    remembered.unwrap_or(*current)
}
