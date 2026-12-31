//! Rendering for the attention rail.
//!
//! ```text
//!  Sessions
//!  ● larder               ◆2     current session: soft band, bold name
//!  ◐ kilnworks            ◆1
//!  · dotfiles                    running, attention unknown
//!  · scratch       delete? y/n   while a delete waits for its answer
//! ──────────────────────────────
//!  Agents                     3
//!  ✻ claude   #2        4m ●    one row per agent
//!    permission?                 second muted row when there is a message
//!  π pi       larder    now ◐
//!  ⊙ codex    #1         2h ✓
//!    watching                    a watched pane with nothing else to say
//!  Preview ✻ claude #2 p1        with the preview on: the cursor's agent
//!                                rows Zellij paints the live view over
//!  ↵ jump · j/k · ⇥ · s/m/w
//! ```
//!
//! The keyboard cursor is a band over a row of the section it is in; the
//! other section's cursor is not drawn. Problems (configuration errors, a
//! failed action) take the bottom row in the needs-you colour. Only the
//! full layout has room for the preview; it records where it put it in
//! `Rail::preview_region`.
//!
//! Colour marks only status and app identity; everything secondary uses one
//! muted colour, and DIM is reserved for empty-state messages. The rightmost
//! column of each section is a thin scrollbar, drawn only when the section
//! overflows. Every row with a target registers a full-width hit region at
//! its pane-content row.
//!
//! An open right-click menu replaces whole rows of the finished frame, next
//! to the row that was clicked (`overlay_menu`).
//!
//! Small panes degrade: below `MIN_FULL_ROWS` rows the rail lists agents one
//! row each with no sections, and below `NARROW_COLS` columns it becomes a
//! strip of status glyphs.

use std::collections::BTreeMap;

use zellij_tile::prelude::*;

use crate::menu::{MenuAction, MenuArea, MenuTarget};
use crate::model::{
    entry_key, reveal_scroll, Entry, EntryKey, Hit, Layout, PreviewRegion, Rail, Section,
    SessionRow,
};
use crate::palette::Palette;
use crate::status::*;

const RESET: &str = "\u{1b}[0m";
/// Fewer rows than this get the one-row-per-agent layout.
pub const MIN_FULL_ROWS: usize = 8;
/// Fewer columns than this get the glyph strip.
pub const NARROW_COLS: usize = 12;
/// The hint footer is shown only in panes at least this tall.
const FOOTER_MIN_ROWS: usize = 16;
/// Share of the body height given to the Sessions section by default.
const DEFAULT_SESSIONS_PERCENT: usize = 55;
/// Share of the body height given to the preview, header included.
const PREVIEW_PERCENT: usize = 40;
/// Fewest rows of live view worth showing; a pane that cannot spare them
/// has no preview.
const PREVIEW_MIN_VIEW_ROWS: usize = 4;
/// Rows the full layout's lists need: the Sessions header and a row, the
/// rule, the Agents header and two rows.
const LISTS_MIN_ROWS: usize = 6;

// ----------------------------------------------------------------- spans

/// A run of text in one style. An empty `fg` keeps the terminal default.
#[derive(Clone)]
struct Span {
    text: String,
    fg: String,
    bold: bool,
    dim: bool,
}

fn sp(text: impl Into<String>, fg: &str) -> Span {
    Span {
        text: text.into(),
        fg: fg.to_string(),
        bold: false,
        dim: false,
    }
}

fn bold(text: impl Into<String>, fg: &str) -> Span {
    Span {
        bold: true,
        ..sp(text, fg)
    }
}

fn dim(text: impl Into<String>) -> Span {
    Span {
        dim: true,
        ..sp(text, "")
    }
}

fn gap(n: usize) -> Span {
    sp(" ".repeat(n), "")
}

fn sgr(bg: Option<&str>, fg: &str, bold: bool, dim: bool) -> String {
    let mut out = String::from("\u{1b}[0");
    for param in [bg.unwrap_or(""), fg] {
        if !param.is_empty() {
            out.push(';');
            out.push_str(param);
        }
    }
    if bold {
        out.push_str(";1");
    }
    if dim {
        out.push_str(";2");
    }
    out.push('m');
    out
}

fn spans_width(spans: &[Span]) -> usize {
    spans
        .iter()
        .map(|s| graphemes::display_width(&s.text))
        .sum()
}

/// Paint spans into exactly `width` columns on background `bg`. `left` is
/// truncated with an ellipsis to leave room for `right`; `right` is dropped
/// when it would not leave at least one column for `left`.
fn paint(left: &[Span], right: &[Span], width: usize, bg: Option<&str>) -> String {
    let mut right_w = spans_width(right);
    let right = if right_w + 1 > width {
        right_w = 0;
        &[][..]
    } else {
        right
    };
    let budget = width - right_w;
    let mut out = String::new();
    let mut used = 0;
    for span in left {
        if span.text.is_empty() {
            continue;
        }
        let w = graphemes::display_width(&span.text);
        if used + w > budget {
            let room = budget - used;
            let cut = graphemes::truncate_end(&span.text, room, "…");
            if room > 0 && !cut.is_empty() {
                out.push_str(&sgr(bg, &span.fg, span.bold, span.dim));
                out.push_str(&cut);
                used += graphemes::display_width(&cut);
            }
            break;
        }
        out.push_str(&sgr(bg, &span.fg, span.bold, span.dim));
        out.push_str(&span.text);
        used += w;
    }
    if used < budget {
        out.push_str(&sgr(bg, "", false, false));
        out.push_str(&" ".repeat(budget - used));
    }
    for span in right {
        out.push_str(&sgr(bg, &span.fg, span.bold, span.dim));
        out.push_str(&span.text);
    }
    out.push_str(RESET);
    out
}

/// One painted row of a section, without its scrollbar column.
#[derive(Clone)]
struct Row {
    text: String,
    bg: Option<String>,
    hit: Option<Hit>,
}

impl Row {
    fn plain(text: String) -> Row {
        Row {
            text,
            bg: None,
            hit: None,
        }
    }
}

/// An agent entry may occupy more than one row; scrolling never splits it,
/// and when its full form does not fit it collapses to its first row.
struct PanelEntry {
    /// The entry drawn, or `None` for a blank slot (an empty-state note, or
    /// an entry that vanished during a hover freeze).
    key: Option<EntryKey>,
    rows: Vec<Row>,
    spins: bool,
    label_change: Option<u64>,
}

impl PanelEntry {
    /// The blank, unclickable slot left by an entry that vanished during a
    /// hover freeze, so the rows below it stay put and a pane that is gone
    /// cannot be activated.
    fn placeholder(rows: usize, width: usize) -> PanelEntry {
        PanelEntry {
            key: None,
            rows: vec![Row::plain(paint(&[], &[], width, None)); rows.max(1)],
            spins: false,
            label_change: None,
        }
    }

    /// Hold the entry at `rows` rows during a hover freeze: a row it gained
    /// is dropped, a row it lost becomes a blank row of the same entry.
    fn pin(&mut self, rows: usize, width: usize) {
        self.rows.truncate(rows.max(1));
        while self.rows.len() < rows {
            let first = &self.rows[0];
            let pad = Row {
                text: paint(&[], &[], width, first.bg.as_deref()),
                bg: first.bg.clone(),
                hit: first.hit.clone(),
            };
            self.rows.push(pad);
        }
    }
}

/// Arrange per-entry panels (in entry order) into drawing slots, following
/// `Rail::agent_slots`. Also returns the slot holding the keyboard cursor.
fn into_slots(
    rail: &mut Rail,
    panels: Vec<PanelEntry>,
    width: usize,
) -> (Vec<PanelEntry>, Option<usize>) {
    let cursor = rail.agent_cursor();
    let slots = rail.agent_slots();
    let cursor_slot = cursor.and_then(|c| slots.iter().position(|(i, _)| *i == Some(c)));
    let mut panels: Vec<Option<PanelEntry>> = panels.into_iter().map(Some).collect();
    let arranged = slots
        .into_iter()
        .map(
            |(index, pinned)| match index.and_then(|i| panels[i].take()) {
                Some(mut panel) => {
                    if let Some(rows) = pinned {
                        panel.pin(rows, width);
                    }
                    panel
                }
                None => PanelEntry::placeholder(pinned.unwrap_or(1), width),
            },
        )
        .collect();
    (arranged, cursor_slot)
}

/// The configuration problems and a failed action's message as one line in
/// the needs-you colour, or `None` when there is nothing to report.
fn error_line(rail: &Rail, width: usize) -> Option<String> {
    let messages: Vec<&str> = rail
        .config_errors
        .iter()
        .map(String::as_str)
        .chain(rail.notice.as_ref().map(|(text, _)| text.as_str()))
        .collect();
    if messages.is_empty() {
        return None;
    }
    let text = display_text(&messages.join(" · "));
    Some(paint(
        &[gap(1), sp(text, &rail.palette.needs)],
        &[],
        width,
        None,
    ))
}

/// The glyph in an agent's status column and its colour. A muted agent
/// shows the mute mark instead of a status.
fn entry_glyph<'a>(entry: &Entry, palette: &'a Palette, frame: usize) -> (&'static str, &'a str) {
    if entry.attention.is_muted() {
        (MUTED_GLYPH, palette.muted.as_str())
    } else {
        (
            status_glyph(entry.status, frame),
            palette.status(entry.status),
        )
    }
}

/// What to say in place of an empty agents list.
fn empty_agents_note(rail: &Rail, short: bool) -> &'static str {
    match (rail.attention_disabled, short) {
        (true, _) => "attention disabled",
        (false, true) => "no agents",
        (false, false) => "no agents reporting",
    }
}

// ------------------------------------------------------------ text helpers

/// Make externally supplied text (session, tab, pane and app names, status
/// messages) safe to place in a fixed-width cell. Line and tab breaks become
/// spaces so words stay apart; every other control or invisible formatting
/// character is dropped, so no label can move the cursor, emit its own
/// escape sequence, or desynchronize the measured width from what the
/// terminal draws.
pub(crate) fn display_text(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| {
            if (c.is_control() && c.is_whitespace()) || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    sanitize_display_text(&spaced)
}

/// Short tag telling apart panes that share an identity. Terminal and plugin
/// pane ids are separate number spaces, so the tags must differ in form.
pub(crate) fn pane_tag(pane_id: PaneId) -> String {
    match pane_id {
        PaneId::Terminal(id) => format!("p{id}"),
        PaneId::Plugin(id) => format!("plugin {id}"),
    }
}

/// Compact Zellij's auto-generated tab names without losing the location.
fn tab_context(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if let Some(rest) = trimmed.strip_prefix("Tab #") {
        return (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
            .then(|| format!("#{rest}"));
    }
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("#{trimmed}"));
    }
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Time since `since_ms`, coarsely: "now" under a minute, then minutes,
/// hours, days. Empty when the start is unknown.
pub(crate) fn age_label(since_ms: u64, now_ms: u64) -> String {
    if since_ms == 0 {
        return String::new();
    }
    let secs = now_ms.saturating_sub(since_ms) / 1000;
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// When `age_label(since_ms, ·)` next changes, after `now_ms`.
pub(crate) fn next_label_change(since_ms: u64, now_ms: u64) -> Option<u64> {
    if since_ms == 0 {
        return None;
    }
    let age = now_ms.saturating_sub(since_ms);
    let unit = if age < 3_600_000 {
        60_000
    } else if age < 86_400_000 {
        3_600_000
    } else {
        86_400_000
    };
    Some(since_ms + (age / unit + 1) * unit)
}

fn entry_identity(entry: &Entry) -> String {
    entry
        .app
        .clone()
        .or_else(|| {
            let title = entry.title.trim();
            (!title.is_empty()).then(|| title.to_string())
        })
        .unwrap_or_else(|| "pane".to_string())
}

/// The message shown under an entry: what its status says, else the task
/// the program last reported, else "watching" when a Zellij watch is armed
/// on the pane. The task tells apart several idle agents of one app, whose
/// status says nothing.
pub(crate) fn entry_message(entry: &Entry) -> String {
    let message = status_message(entry);
    if !message.is_empty() {
        return message;
    }
    let task = display_text(&entry.task).trim().to_string();
    if !task.is_empty() {
        task
    } else if entry.attention.watched {
        "watching".to_string()
    } else {
        String::new()
    }
}

/// The message describing an entry's displayed status. When that status
/// comes from the remembered record rather than the live one, the live text
/// and detail (progress, exit code, blocked kind) belong to a different
/// state and are not used.
fn status_message(entry: &Entry) -> String {
    let live = (entry.attention.status == entry.status).then_some(&entry.attention);
    let text = match live {
        Some(attention) => attention.text.clone(),
        None => entry
            .attention
            .remembered
            .as_ref()
            .filter(|remembered| remembered.status == entry.status)
            .map(|remembered| remembered.text.clone())
            .unwrap_or_default(),
    };
    let text = display_text(&text).trim().to_string();
    if !text.is_empty() && text != status_label(&entry.status) {
        text
    } else {
        attention_hint(&entry.status, live)
    }
}

/// What a status adds to an entry, e.g. "permission?". `live` is the pane's
/// live attention when it is what `status` reflects; its detail then
/// refines the hint. Progress is only ever shown for a working status.
fn attention_hint(status: &AttentionStatus, live: Option<&PaneAttention>) -> String {
    let detail = live.map(|attention| &attention.detail);
    match status {
        AttentionStatus::NeedsYou => match detail.and_then(|d| d.kind.as_ref()) {
            Some(BlockedKind::Permission) => "permission?".to_string(),
            Some(BlockedKind::Question) => "question?".to_string(),
            Some(BlockedKind::Auth) => "login?".to_string(),
            None => "needs you".to_string(),
        },
        AttentionStatus::Failed => detail
            .and_then(|d| d.exit_code)
            .map(|c| format!("exit {c}"))
            .unwrap_or_else(|| "failed".to_string()),
        AttentionStatus::Working => detail
            .and_then(|d| d.progress)
            .map(|p| format!("{p}%"))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

// ------------------------------------------------------------------ entry

pub fn render(rail: &mut Rail, rows: usize, cols: usize) -> String {
    rail.hits.clear();
    rail.animation = Default::default();
    rail.sessions_area = (0, 0);
    rail.agents_area = (0, 0);
    // Each layout sets the limits of the sections it scrolls; a section it
    // does not scroll has nothing to scroll.
    rail.sessions_max_scroll = 0;
    rail.agents_max_scroll = 0;
    rail.shown_layout.clear();
    rail.drawn_layout = None;
    // Layouts that draw sessions say so before placing any cursor.
    rail.sessions_off_screen = true;
    // Only the full layout has room for a preview.
    rail.preview_region = None;
    let out = if rows == 0 || cols == 0 {
        String::new()
    } else if rail.permission_denied {
        render_permission_denied(&rail.palette, rows, cols)
    } else if cols < NARROW_COLS {
        render_strip(rail, rows, cols)
    } else if rows < MIN_FULL_ROWS {
        render_compact(rail, rows, cols)
    } else {
        render_full(rail, rows, cols)
    };
    // Offsets are part of the view fingerprint: one beyond what this frame
    // can scroll would let the wheel change it without changing the frame.
    rail.sessions_scroll = rail.sessions_scroll.min(rail.sessions_max_scroll);
    rail.agents_scroll = rail.agents_scroll.min(rail.agents_max_scroll);
    overlay_menu(rail, out, rows, cols)
}

/// What the menu is about, for its top border.
fn menu_title(rail: &Rail, target: &MenuTarget, confirming: bool) -> String {
    match target {
        MenuTarget::Agent(key) => rail.menu_entry(key).map_or(String::new(), |entry| {
            let location = location_options(entry, &rail.current_session, None)
                .into_iter()
                .next()
                .unwrap_or_default();
            format!("{} {location}", display_text(&entry_identity(entry)))
                .trim()
                .to_string()
        }),
        MenuTarget::Session(name) if confirming => {
            let verb = if *name == rail.current_session {
                "close"
            } else {
                "delete"
            };
            format!("{verb} {}?", display_text(name))
        }
        MenuTarget::Session(name) => display_text(name),
        MenuTarget::Rail => "all agents".to_string(),
    }
}

/// Draw the open menu over `out`: below the clicked row, else above it, so
/// the row stays visible, else at the bottom. A pane too small for the menu
/// closes it.
fn overlay_menu(rail: &mut Rail, out: String, rows: usize, cols: usize) -> String {
    rail.menu_area = None;
    let Some(menu) = rail.menu.clone() else {
        return out;
    };
    let items = rail.menu_items();
    let height = items.len() + 2;
    if items.is_empty() || rail.permission_denied || cols < NARROW_COLS || rows < height {
        rail.menu = None;
        return out;
    }
    let below = menu.anchor + 1;
    let top = if below + height <= rows {
        below
    } else if menu.anchor >= height && menu.anchor < rows {
        menu.anchor - height
    } else {
        rows - height
    };

    let palette = &rail.palette;
    let rule = palette.rule.as_str();
    let inner = cols - 2;
    let title = menu_title(rail, &menu.target, menu.confirming);
    let title = graphemes::truncate_end(&title, inner - 3, "…");
    let fill = inner - 3 - graphemes::display_width(&title);
    let mut drawn = vec![paint(
        &[
            sp("╭─ ", rule),
            bold(title, &palette.muted),
            sp(format!(" {}╮", "─".repeat(fill)), rule),
        ],
        &[],
        cols,
        None,
    )];
    for (index, (action, label)) in items.iter().enumerate() {
        let color = match action {
            MenuAction::AskEnd | MenuAction::End => &palette.needs,
            _ => &palette.text,
        };
        let bg = (menu.hovered == Some(index)).then_some(palette.cursor.as_str());
        drawn.push(format!(
            "{}{}{}",
            paint(&[sp("│", rule)], &[], 1, None),
            paint(&[gap(1), sp(*label, color)], &[], inner, bg),
            paint(&[sp("│", rule)], &[], 1, None),
        ));
    }
    drawn.push(paint(
        &[sp(format!("╰{}╯", "─".repeat(inner)), rule)],
        &[],
        cols,
        None,
    ));

    let mut lines: Vec<String> = out.split('\n').map(str::to_string).collect();
    lines.splice(top..top + height, drawn);
    rail.menu_area = Some(MenuArea {
        top,
        rows: height,
        items: items.into_iter().map(|(action, _)| action).collect(),
    });
    lines.join("\n")
}

// ----------------------------------------------------------------- agents

/// Column layout shared by all agent rows of a frame.
struct AgentLayout {
    name_col: usize,
    identity_counts: BTreeMap<(String, String, String), usize>,
}

impl AgentLayout {
    fn new(entries: &[Entry], width: usize) -> AgentLayout {
        let cap = (width * 2 / 5).clamp(4, 14);
        let widest = entries
            .iter()
            .map(|e| graphemes::display_width(&display_text(&entry_identity(e))))
            .max()
            .unwrap_or(0);
        let mut identity_counts = BTreeMap::new();
        for entry in entries {
            *identity_counts.entry(identity_key(entry)).or_insert(0) += 1;
        }
        AgentLayout {
            name_col: widest.min(cap),
            identity_counts,
        }
    }

    fn is_duplicate(&self, entry: &Entry) -> bool {
        self.identity_counts
            .get(&identity_key(entry))
            .is_some_and(|count| *count > 1)
    }
}

fn identity_key(entry: &Entry) -> (String, String, String) {
    (
        entry_identity(entry),
        entry.session.clone(),
        entry.tab_name.clone(),
    )
}

/// Text fitted to exactly `width` columns: truncated with an ellipsis or
/// padded with spaces.
fn fit(text: &str, width: usize) -> String {
    let cut = graphemes::truncate_end(text, width, "…");
    let pad = width.saturating_sub(graphemes::display_width(&cut));
    format!("{cut}{}", " ".repeat(pad))
}

/// Where an entry lives, longest form first: the tab for the current
/// session, the session (then its tab) for others.
fn location_options(entry: &Entry, current_session: &str, pane: Option<String>) -> Vec<String> {
    let tab = tab_context(&display_text(&entry.tab_name));
    let session = display_text(&entry.session);
    let mut options = Vec::new();
    if entry.session == current_session {
        options.push(tab.unwrap_or_default());
    } else {
        if let Some(tab) = tab {
            options.push(format!("{session} · {tab}"));
        }
        options.push(session);
    }
    if let Some(pane) = pane {
        options = options
            .into_iter()
            .map(|o| {
                if o.is_empty() {
                    pane.clone()
                } else {
                    format!("{o} {pane}")
                }
            })
            .collect();
    }
    options
}

#[allow(clippy::too_many_arguments)]
fn agent_entry(
    entry: &Entry,
    layout: &AgentLayout,
    palette: &Palette,
    current_session: &str,
    band: Option<&str>,
    frame: usize,
    now_ms: u64,
    width: usize,
) -> PanelEntry {
    let kind = AppKind::of(entry.app.as_deref());
    let app_color = palette.app(kind);
    let name_color = if kind == AppKind::Pane {
        palette.text.as_str()
    } else {
        app_color
    };
    let name = fit(&display_text(&entry_identity(entry)), layout.name_col);
    let age = age_label(entry.since_ms, now_ms);

    let mut right = vec![gap(1)];
    if !age.is_empty() {
        right.push(sp(age.clone(), &palette.muted));
        right.push(gap(1));
    }
    let (glyph, glyph_color) = entry_glyph(entry, palette, frame);
    right.push(sp(glyph, glyph_color));

    let fixed = 3 + layout.name_col + 1 + spans_width(&right);
    let room = width.saturating_sub(fixed);
    let pane = layout.is_duplicate(entry).then(|| pane_tag(entry.pane_id));
    let options = location_options(entry, current_session, pane);
    let location = options
        .iter()
        .find(|o| graphemes::display_width(o) <= room)
        .or(options.last())
        .cloned()
        .unwrap_or_default();

    let name_span = Span {
        bold: entry.focused,
        ..sp(name, name_color)
    };
    let left = vec![
        gap(1),
        sp(kind.icon(), app_color),
        gap(1),
        name_span,
        gap(1),
        sp(location, &palette.muted),
    ];
    let hit = Some(Hit::Item {
        session: entry.session.clone(),
        pane_id: entry.pane_id,
    });
    let mut rows = vec![Row {
        text: paint(&left, &right, width, band),
        bg: band.map(str::to_string),
        hit: hit.clone(),
    }];
    let message = entry_message(entry);
    if !message.is_empty() {
        rows.push(Row {
            text: paint(&[gap(3), sp(message, &palette.muted)], &[], width, band),
            bg: band.map(str::to_string),
            hit,
        });
    }
    PanelEntry {
        key: Some(entry_key(entry)),
        rows,
        spins: entry.status == AttentionStatus::Working,
        label_change: next_label_change(entry.since_ms, now_ms),
    }
}

/// Background of an agent row: the keyboard cursor, else the focused pane's
/// band, else none.
fn entry_band<'a>(palette: &'a Palette, is_cursor: bool, entry: &Entry) -> Option<&'a str> {
    if is_cursor {
        Some(palette.cursor.as_str())
    } else if entry.focused {
        palette.band.as_deref()
    } else {
        None
    }
}

/// The agents list in drawing order (see `Rail::agent_slots`), and the
/// slot holding the keyboard cursor.
fn agent_panels(rail: &mut Rail, width: usize) -> (Vec<PanelEntry>, Option<usize>) {
    let panels = agent_entries(rail, width);
    into_slots(rail, panels, width)
}

fn agent_entries(rail: &mut Rail, width: usize) -> Vec<PanelEntry> {
    let cursor = rail.agent_cursor();
    let palette = &rail.palette;
    let frame = rail.spinner_frame();
    let entries = rail.entries();
    let layout = AgentLayout::new(entries, width);
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let band = entry_band(palette, cursor == Some(index), entry);
            agent_entry(
                entry,
                &layout,
                palette,
                &rail.current_session,
                band,
                frame,
                rail.now_ms,
                width,
            )
        })
        .collect()
}

fn note_animation(rail: &mut Rail, entry: &PanelEntry) {
    rail.animation.spinner |= entry.spins;
    if let Some(at) = entry.label_change {
        let next = &mut rail.animation.next_label_change;
        *next = Some(next.map_or(at, |n| n.min(at)));
    }
}

// --------------------------------------------------------------- sessions

/// Background of a session row: the keyboard cursor, else the current
/// session's band, else none.
fn session_band(palette: &Palette, is_cursor: bool, current: bool) -> Option<String> {
    if is_cursor {
        Some(palette.cursor.clone())
    } else if current {
        palette.band.clone()
    } else {
        None
    }
}

/// Whether the delete question is pending for session `name`.
fn asks_delete(rail: &Rail, name: &str) -> bool {
    rail.pending_delete
        .as_ref()
        .is_some_and(|(pending, _)| pending == name)
}

fn session_row(
    session: &SessionRow,
    palette: &Palette,
    width: usize,
    is_cursor: bool,
    asks_delete: bool,
) -> Row {
    let (glyph, color) = match session.attention {
        Some((status, _)) => (status_glyph(status, 0), palette.status(status)),
        None => (UNKNOWN_GLYPH, palette.muted.as_str()),
    };
    let name = Span {
        bold: session.current,
        ..sp(display_text(&session.name), &palette.text)
    };
    let left = vec![gap(1), sp(glyph, color), gap(1), name];
    let mut right = Vec::new();
    if asks_delete {
        right.extend([gap(1), sp("delete? y/n", &palette.needs)]);
    } else if let Some((_, counts)) = session.attention {
        let active = counts.needs_you + counts.failed + counts.done + counts.working;
        if active > 0 {
            right.push(gap(1));
            right.push(sp(
                format!("◆{active}"),
                palette.status(counts.highest_counted()),
            ));
        }
    }
    let bg = session_band(palette, is_cursor, session.current);
    Row {
        text: paint(&left, &right, width, bg.as_deref()),
        bg,
        hit: Some(Hit::Session {
            name: session.name.clone(),
        }),
    }
}

/// The Sessions section's rows, and the row holding the session cursor
/// (`cursor` is its index in the list).
fn session_section_rows(
    rail: &Rail,
    width: usize,
    cursor: Option<usize>,
) -> (Vec<Row>, Option<usize>) {
    let palette = &rail.palette;
    let running = rail.session_rows();
    let mut cursor_row = None;
    let mut rows: Vec<Row> = running
        .iter()
        .enumerate()
        .map(|(index, s)| {
            let is_cursor = cursor == Some(index);
            if is_cursor {
                cursor_row = Some(index);
            }
            session_row(s, palette, width, is_cursor, asks_delete(rail, &s.name))
        })
        .collect();
    if rows.is_empty() {
        rows.push(Row::plain(paint(
            &[gap(3), dim("waiting for sessions")],
            &[],
            width,
            None,
        )));
    }
    (rows, cursor_row)
}

/// The session cursor's index, when the cursor is in the Sessions section
/// and this frame shows it. Call only after the layout has decided whether
/// it shows sessions.
fn session_cursor(rail: &mut Rail) -> Option<usize> {
    let cursor = rail.resolve_session_cursor();
    cursor.filter(|_| rail.cursor_in_sessions())
}

/// Scroll a one-row-per-session list so a session cursor that just moved
/// is visible in `content` rows.
fn reveal_session_row(rail: &mut Rail, cursor_row: Option<usize>, total: usize, content: usize) {
    if let Some(row) = cursor_row {
        if std::mem::take(&mut rail.reveal_session) {
            rail.sessions_scroll =
                reveal_scroll(rail.sessions_scroll, row, &vec![1; total], content);
        }
    }
}

// ------------------------------------------------------------ full layout

/// Thumb position and length of a scrollbar over `visible` of `total` rows
/// starting at `offset`, or `None` when everything fits.
fn scrollbar(total: usize, visible: usize, offset: usize) -> Option<(usize, usize)> {
    if visible == 0 || total <= visible {
        return None;
    }
    let len = (visible * visible / total).max(1);
    let max_offset = total - visible;
    let top = (offset.min(max_offset) * (visible - len) + max_offset / 2) / max_offset;
    Some((top, len))
}

fn bar_cell(
    bar: Option<(usize, usize)>,
    row: usize,
    bg: Option<&str>,
    palette: &Palette,
) -> String {
    let (glyph, fg) = match bar {
        None => (" ", ""),
        Some((top, len)) if row >= top && row < top + len => ("▕", palette.muted.as_str()),
        Some(_) => ("▕", palette.rule.as_str()),
    };
    format!("{}{glyph}{RESET}", sgr(bg, fg, false, false))
}

fn header(title: &str, count: Option<usize>, palette: &Palette, width: usize) -> String {
    let left = [gap(1), bold(title, &palette.muted)];
    let right: Vec<Span> = count
        .map(|n| vec![gap(1), sp(n.to_string(), &palette.muted), gap(1)])
        .unwrap_or_default();
    paint(&left, &right, width, None)
}

/// Smallest offset at which the tail of the list fits at full height. The
/// last entry always stays reachable, collapsed to one row if necessary.
fn max_entry_scroll(heights: &[usize], content_height: usize) -> usize {
    let mut remaining: usize = heights.iter().sum();
    let mut scroll = 0;
    while remaining > content_height && scroll + 1 < heights.len() {
        remaining -= heights[scroll];
        scroll += 1;
    }
    scroll
}

/// Where the full layout puts the agents list's slots in its rows.
pub(crate) struct SlotFit {
    /// The scroll offset (in whole slots), limited to `max_scroll`.
    pub scroll: usize,
    pub max_scroll: usize,
    /// Rows drawn of each slot: all of them, only the first for the slot
    /// that does not fit whole, none for a slot off screen.
    pub drawn: Vec<usize>,
    /// The scrollbar thumb, `None` when everything fits.
    pub bar: Option<(usize, usize)>,
}

/// Fit slots of the given heights (each at least 1) into `content` rows,
/// starting at slot `scroll`. The renderer draws from this, and the view
/// fingerprint uses it to know what the full layout shows.
pub(crate) fn fit_slots(heights: &[usize], scroll: usize, content: usize) -> SlotFit {
    let max_scroll = max_entry_scroll(heights, content);
    let scroll = scroll.min(max_scroll);
    let total: usize = heights.iter().sum();
    let offset: usize = heights[..scroll.min(heights.len())].iter().sum();
    let mut used = 0;
    let drawn = heights
        .iter()
        .enumerate()
        .map(|(slot, &rows)| {
            let remaining = content.saturating_sub(used);
            if slot < scroll || remaining == 0 {
                return 0;
            }
            let shown = if rows <= remaining { rows } else { 1 };
            used += shown;
            shown
        })
        .collect();
    SlotFit {
        scroll,
        max_scroll,
        drawn,
        bar: scrollbar(total, content, offset),
    }
}

/// Rows of the preview, header included, in a full-layout body of `body`
/// rows, or 0 when that would leave the lists less than they need.
fn preview_height(body: usize) -> usize {
    let rows = (body * PREVIEW_PERCENT / 100).max(1 + PREVIEW_MIN_VIEW_ROWS);
    if body >= rows + LISTS_MIN_ROWS {
        rows
    } else {
        0
    }
}

/// The line above the live view, naming the previewed agent and where it
/// is, down to its pane.
fn preview_header(entry: &Entry, current_session: &str, palette: &Palette, width: usize) -> String {
    let kind = AppKind::of(entry.app.as_deref());
    let name_color = if kind == AppKind::Pane {
        palette.text.as_str()
    } else {
        palette.app(kind)
    };
    let location = location_options(entry, current_session, Some(pane_tag(entry.pane_id)))
        .into_iter()
        .next()
        .unwrap_or_default();
    let left = [
        gap(1),
        bold("Preview", &palette.muted),
        gap(1),
        sp(kind.icon(), palette.app(kind)),
        gap(1),
        sp(display_text(&entry_identity(entry)), name_color),
        gap(1),
        sp(location, &palette.muted),
    ];
    paint(&left, &[], width, None)
}

fn render_full(rail: &mut Rail, rows: usize, cols: usize) -> String {
    let palette = rail.palette.clone();
    let width = cols - 1; // the last column holds the scrollbar
                          // A problem to report takes the footer row, in panes too short for
                          // the hint as well, so it is seen whatever the pane height.
    let error = error_line(rail, cols);
    let footer = rows >= FOOTER_MIN_ROWS || error.is_some();
    let body = rows - usize::from(footer);

    rail.sessions_off_screen = false;
    let cursor = session_cursor(rail);
    let (session_rows, session_cursor_row) = session_section_rows(rail, width, cursor);
    let (mut agents, cursor) = agent_panels(rail, width);
    let known_agents = rail.entries().iter().filter(|e| e.is_agent).count();
    if agents.is_empty() {
        agents.push(PanelEntry {
            key: None,
            rows: vec![Row::plain(paint(
                &[gap(3), dim(empty_agents_note(rail, false))],
                &[],
                width,
                None,
            ))],
            spins: false,
            label_change: None,
        });
    }

    // The preview, when shown, takes the bottom of the body; the lists
    // share what is left.
    let preview = rail.preview_entry();
    let preview_h = preview.map_or(0, |_| preview_height(body));
    let lists = body - preview_h;

    // A fixed split keeps the Agents header at the same row however many
    // sessions exist, so the agent list stays where the eye expects it.
    // Agents always keep at least a header and two rows.
    let percent = rail.sessions_percent.unwrap_or(DEFAULT_SESSIONS_PERCENT);
    let sessions_h = (lists * percent / 100).min(lists - 4).max(2);
    let agents_h = lists - sessions_h - 1;

    let mut lines: Vec<String> = Vec::with_capacity(rows);
    let mut hits = Vec::new();

    // Sessions.
    lines.push(header("Sessions", None, &palette, cols));
    let content = sessions_h - 1;
    reveal_session_row(rail, session_cursor_row, session_rows.len(), content);
    rail.sessions_max_scroll = session_rows.len().saturating_sub(content);
    rail.sessions_scroll = rail.sessions_scroll.min(rail.sessions_max_scroll);
    let bar = scrollbar(session_rows.len(), content, rail.sessions_scroll);
    for i in 0..content {
        let y = lines.len();
        match session_rows.get(rail.sessions_scroll + i) {
            Some(row) => {
                if let Some(hit) = &row.hit {
                    hits.push((y, 0, cols, hit.clone()));
                }
                lines.push(format!(
                    "{}{}",
                    row.text,
                    bar_cell(bar, i, row.bg.as_deref(), &palette)
                ));
            }
            None => lines.push(format!(
                "{}{}",
                paint(&[], &[], width, None),
                bar_cell(bar, i, None, &palette)
            )),
        }
    }
    rail.sessions_area = (0, sessions_h);

    lines.push(paint(
        &[sp("─".repeat(cols), &palette.rule)],
        &[],
        cols,
        None,
    ));

    // Agents.
    let agents_top = lines.len();
    lines.push(header("Agents", Some(known_agents), &palette, cols));
    let content = agents_h - 1;
    let heights: Vec<usize> = agents.iter().map(|e| e.rows.len()).collect();
    if let Some(index) = cursor {
        if std::mem::take(&mut rail.reveal_selection) {
            rail.agents_scroll = reveal_scroll(rail.agents_scroll, index, &heights, content);
        }
    }
    let fit = fit_slots(&heights, rail.agents_scroll, content);
    rail.agents_max_scroll = fit.max_scroll;
    rail.agents_scroll = fit.scroll;
    rail.drawn_layout = Some(Layout::Full);
    let mut used = 0;
    let mut shown_layout = Vec::with_capacity(agents.len());
    for (slot, entry) in agents.iter().enumerate() {
        let shown = fit.drawn[slot];
        if shown > 0 {
            note_animation(rail, entry);
            for row in &entry.rows[..shown] {
                let y = lines.len();
                if let Some(hit) = &row.hit {
                    hits.push((y, 0, cols, hit.clone()));
                }
                lines.push(format!(
                    "{}{}",
                    row.text,
                    bar_cell(fit.bar, used, row.bg.as_deref(), &palette)
                ));
                used += 1;
            }
        }
        // An entry off screen keeps its full height for a hover freeze.
        let drawn = if shown > 0 { shown } else { entry.rows.len() };
        if let Some(key) = &entry.key {
            shown_layout.push((key.clone(), drawn));
        }
    }
    rail.shown_layout = shown_layout;
    while used < content {
        lines.push(format!(
            "{}{}",
            paint(&[], &[], width, None),
            bar_cell(fit.bar, used, None, &palette)
        ));
        used += 1;
    }
    rail.agents_area = (agents_top, agents_top + agents_h);

    if let Some(index) = preview.filter(|_| preview_h > 0) {
        let entry = rail.entries()[index].clone();
        let top = lines.len();
        lines.push(preview_header(
            &entry,
            &rail.current_session,
            &palette,
            cols,
        ));
        // Zellij draws the live view over the rows below the header; the
        // rail leaves them blank. A plugin pane cannot be viewed live, so
        // its first row says so instead.
        let view_rows = preview_h - 1;
        for row in 0..view_rows {
            let note = (row == 0 && matches!(entry.pane_id, PaneId::Plugin(_)))
                .then(|| dim("no preview: plugin pane"));
            lines.push(paint(
                &[gap(1), note.unwrap_or_else(|| gap(0))],
                &[],
                cols,
                None,
            ));
        }
        rail.preview_region = Some(PreviewRegion {
            key: entry_key(&entry),
            x: 0,
            y: top + 1,
            cols,
            rows: view_rows,
        });
    }

    if let Some(error) = error {
        lines.push(error);
    } else if footer {
        let hint = match (rail.selectable, rail.cursor_in_sessions()) {
            (false, _) => "click to jump · right: menu",
            (true, false) if rail.preview_enabled => "↵ jump · j/k · ⇥ · s/m/w/p",
            (true, false) => "↵ jump · j/k · ⇥ · s/m/w",
            (true, true) => "↵ switch · j/k · ⇥ · d delete",
        };
        lines.push(paint(&[gap(1), sp(hint, &palette.muted)], &[], cols, None));
    }

    rail.hits = hits;
    lines.join("\n")
}

// ---------------------------------------------------------- small layouts

/// One row per agent with no sections, for panes too short for the full
/// layout.
fn render_compact(rail: &mut Rail, rows: usize, cols: usize) -> String {
    let error = error_line(rail, cols).filter(|_| rows >= 2);
    let content = rows - usize::from(error.is_some());
    let (agents, cursor) = agent_panels(rail, cols);
    rail.scroll_target = Section::Agents;
    rail.drawn_layout = Some(Layout::Compact);

    let mut lines: Vec<String> = Vec::with_capacity(rows);
    let mut hits = Vec::new();
    one_row_agents(rail, &agents, cursor, content, cols, &mut lines, &mut hits);
    if agents.is_empty() {
        lines.push(paint(
            &[gap(1), dim(empty_agents_note(rail, true))],
            &[],
            cols,
            None,
        ));
    }
    while lines.len() < content {
        lines.push(" ".repeat(cols));
    }
    lines.extend(error);
    rail.hits = hits;
    lines.join("\n")
}

/// The first slot a one-row-per-slot list of `slots` slots shows in
/// `content` rows, given the wanted offset `scroll`. The renderer draws
/// from this, and the view fingerprint uses it to know what is on screen.
pub(crate) fn one_row_scroll(slots: usize, scroll: usize, content: usize) -> usize {
    scroll.min(slots.saturating_sub(content))
}

/// Draw the agents list one row per slot into the next `content` lines,
/// scrolled so a cursor that just moved is visible. Sets the section's
/// area, scroll limit and drawn layout.
fn one_row_agents(
    rail: &mut Rail,
    agents: &[PanelEntry],
    cursor: Option<usize>,
    content: usize,
    cols: usize,
    lines: &mut Vec<String>,
    hits: &mut Vec<(usize, usize, usize, Hit)>,
) {
    let top = lines.len();
    rail.agents_area = (top, top + content);
    if let Some(index) = cursor {
        if std::mem::take(&mut rail.reveal_selection) {
            let entry_rows = vec![1; agents.len()];
            rail.agents_scroll = reveal_scroll(rail.agents_scroll, index, &entry_rows, content);
        }
    }
    rail.agents_max_scroll = agents.len().saturating_sub(content);
    rail.agents_scroll = one_row_scroll(agents.len(), rail.agents_scroll, content);
    let skip = rail.agents_scroll;
    for entry in agents.iter().skip(skip).take(content) {
        note_animation(rail, entry);
        let row = &entry.rows[0];
        if let Some(hit) = &row.hit {
            hits.push((lines.len(), 0, cols, hit.clone()));
        }
        lines.push(row.text.clone());
    }
    rail.shown_layout = agents
        .iter()
        .filter_map(|entry| entry.key.clone().map(|key| (key, 1)))
        .collect();
}

/// Session rows of the glyph strip: a numbered status glyph per running
/// session, or `y/n` while its deletion waits for an answer. One row per
/// session, so `cursor` is also the cursor's row.
fn strip_session_rows(
    rail: &Rail,
    palette: &Palette,
    cols: usize,
    cursor: Option<usize>,
) -> Vec<Row> {
    rail.session_rows()
        .iter()
        .enumerate()
        .map(|(index, session)| {
            let (glyph, color) = match session.attention {
                _ if asks_delete(rail, &session.name) => ("y/n", palette.needs.as_str()),
                Some((status, _)) => (status_glyph(status, 0), palette.status(status)),
                None => (UNKNOWN_GLYPH, palette.muted.as_str()),
            };
            let bg = session_band(palette, cursor == Some(index), session.current);
            Row {
                text: paint(
                    &[
                        sp(format!("{:>2}", index + 1), &palette.muted),
                        sp(glyph, color),
                    ],
                    &[],
                    cols,
                    bg.as_deref(),
                ),
                bg,
                hit: Some(Hit::Session {
                    name: session.name.clone(),
                }),
            }
        })
        .collect()
}

/// A strip of glyphs for very narrow panes: the session glyphs, a rule,
/// then an app icon and status glyph per agent.
fn render_strip(rail: &mut Rail, rows: usize, cols: usize) -> String {
    let palette = rail.palette.clone();
    let frame = rail.spinner_frame();
    let error = error_line(rail, cols).filter(|_| rows >= 2);
    let body = rows - usize::from(error.is_some());

    let session_count = rail.session_targets().len();
    let session_h = if body >= 3 {
        session_count.min((body / 3).max(1))
    } else {
        0
    };
    rail.sessions_off_screen = session_h == 0;
    let cursor = session_cursor(rail);
    let sessions = strip_session_rows(rail, &palette, cols, cursor);
    if session_h > 0 {
        reveal_session_row(rail, cursor, sessions.len(), session_h);
        rail.sessions_max_scroll = sessions.len() - session_h;
    }
    rail.sessions_scroll = rail.sessions_scroll.min(rail.sessions_max_scroll);
    let rule = usize::from(session_h > 0);
    let agents_h = body - session_h - rule;

    let mut lines: Vec<String> = Vec::with_capacity(rows);
    let mut hits = Vec::new();
    for row in sessions.iter().skip(rail.sessions_scroll).take(session_h) {
        if let Some(hit) = &row.hit {
            hits.push((lines.len(), 0, cols, hit.clone()));
        }
        lines.push(row.text.clone());
    }
    rail.sessions_area = (0, session_h);
    if rule > 0 {
        lines.push(paint(
            &[sp("─".repeat(cols), &palette.rule)],
            &[],
            cols,
            None,
        ));
    }

    let cursor = rail.agent_cursor();
    let panels: Vec<PanelEntry> = rail
        .entries()
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let band = entry_band(&palette, cursor == Some(index), entry);
            let kind = AppKind::of(entry.app.as_deref());
            let (glyph, glyph_color) = entry_glyph(entry, &palette, frame);
            PanelEntry {
                key: Some(entry_key(entry)),
                rows: vec![Row {
                    text: paint(
                        &[
                            gap(1),
                            sp(kind.icon(), palette.app(kind)),
                            sp(glyph, glyph_color),
                        ],
                        &[],
                        cols,
                        band,
                    ),
                    bg: band.map(str::to_string),
                    hit: Some(Hit::Item {
                        session: entry.session.clone(),
                        pane_id: entry.pane_id,
                    }),
                }],
                spins: entry.status == AttentionStatus::Working,
                label_change: None,
            }
        })
        .collect();
    let (agents, cursor_slot) = into_slots(rail, panels, cols);
    rail.drawn_layout = Some(Layout::Strip);
    one_row_agents(
        rail,
        &agents,
        cursor_slot,
        agents_h,
        cols,
        &mut lines,
        &mut hits,
    );
    while lines.len() < body {
        lines.push(" ".repeat(cols));
    }
    lines.extend(error);
    rail.hits = hits;
    lines.join("\n")
}

/// Without its permissions the rail receives no state, so it explains how
/// to recover instead of rendering an empty-looking list.
fn render_permission_denied(palette: &Palette, rows: usize, cols: usize) -> String {
    let message = "permissions denied — focus this pane and reload the plugin to grant them";
    let room = cols.saturating_sub(2).max(1);
    let mut wrapped: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in message.split(' ') {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if graphemes::display_width(&candidate) > room && !current.is_empty() {
            wrapped.push(std::mem::replace(&mut current, word.to_string()));
        } else {
            current = candidate;
        }
    }
    if !current.is_empty() {
        wrapped.push(current);
    }
    (0..rows)
        .map(|i| match i.checked_sub(1).and_then(|n| wrapped.get(n)) {
            Some(text) => paint(&[gap(1), sp(text.clone(), &palette.needs)], &[], cols, None),
            None => " ".repeat(cols),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
