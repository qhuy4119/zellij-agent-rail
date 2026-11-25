//! Rendering for the attention rail.
//!
//! ```text
//!  Sessions
//!  ● larder               ◆2     current session: soft band, bold name
//!  ◐ kilnworks            ◆1
//!  · dotfiles                    running, attention unknown
//!  exited
//!  ↺ old-project                 click to resurrect
//! ──────────────────────────────
//!  Agents                     3
//!  ✻ claude   #2        4m ●    one row per agent
//!    permission?                 second muted row when there is a message
//!  π pi       larder    now ◐
//!  ⊙ codex    #1         2h ✓
//!
//!  ↵ jump · j/k move
//! ```
//!
//! Colour marks only status and app identity; everything secondary uses one
//! muted colour, and DIM is reserved for empty-state messages. The rightmost
//! column of each section is a thin scrollbar, drawn only when the section
//! overflows. Every row with a target registers a full-width hit region at
//! its pane-content row.
//!
//! Small panes degrade: below `MIN_FULL_ROWS` rows the rail lists agents one
//! row each with no sections, and below `NARROW_COLS` columns it becomes a
//! strip of status glyphs.

use std::collections::BTreeMap;

use zellij_tile::prelude::*;

use crate::model::{reveal_scroll, Entry, Hit, Rail, SessionRow};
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
    rows: Vec<Row>,
    spins: bool,
    label_change: Option<u64>,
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

/// The message shown under an entry. It always describes the displayed
/// status: when that status comes from the remembered record rather than
/// the live one, the live text and detail (progress, exit code, blocked
/// kind) belong to a different state and are not used.
pub(crate) fn entry_message(entry: &Entry) -> String {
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
    if rows == 0 || cols == 0 {
        return String::new();
    }
    if rail.permission_denied {
        return render_permission_denied(&rail.palette, rows, cols);
    }
    if cols < NARROW_COLS {
        return render_strip(rail, rows, cols);
    }
    if rows < MIN_FULL_ROWS {
        return render_compact(rail, rows, cols);
    }
    render_full(rail, rows, cols)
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
            .map(|o| if o.is_empty() { pane.clone() } else { format!("{o} {pane}") })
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
    right.push(sp(
        status_glyph(entry.status, frame),
        palette.status(entry.status),
    ));

    let fixed = 3 + layout.name_col + 1 + spans_width(&right);
    let room = width.saturating_sub(fixed);
    let pane = layout
        .is_duplicate(entry)
        .then(|| pane_tag(entry.pane_id));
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
        rows,
        spins: entry.status == AttentionStatus::Working,
        label_change: next_label_change(entry.since_ms, now_ms),
    }
}

fn agent_entries(rail: &mut Rail, width: usize) -> Vec<PanelEntry> {
    let cursor = rail.resolve_cursor();
    let palette = &rail.palette;
    let frame = rail.spinner_frame();
    let entries = rail.entries();
    let layout = AgentLayout::new(entries, width);
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let band = if cursor == Some(index) {
                Some(palette.cursor.as_str())
            } else if entry.focused {
                palette.band.as_deref()
            } else {
                None
            };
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

fn session_row(session: &SessionRow, palette: &Palette, width: usize) -> Row {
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
    if let Some((_, counts)) = session.attention {
        let active = counts.needs_you + counts.failed + counts.done + counts.working;
        if active > 0 {
            right.push(gap(1));
            right.push(sp(
                format!("◆{active}"),
                palette.status(counts.highest_counted()),
            ));
        }
    }
    let bg = if session.current {
        palette.band.clone()
    } else {
        None
    };
    Row {
        text: paint(&left, &right, width, bg.as_deref()),
        bg,
        hit: (!session.current).then(|| Hit::Session {
            name: session.name.clone(),
        }),
    }
}

fn session_section_rows(rail: &Rail, width: usize) -> Vec<Row> {
    let palette = &rail.palette;
    let mut rows: Vec<Row> = rail
        .session_rows()
        .iter()
        .map(|s| session_row(s, palette, width))
        .collect();
    if rows.is_empty() {
        rows.push(Row::plain(paint(
            &[gap(3), dim("waiting for sessions")],
            &[],
            width,
            None,
        )));
    }
    if !rail.resurrectable.is_empty() {
        rows.push(Row::plain(paint(
            &[gap(1), sp("exited", &palette.muted)],
            &[],
            width,
            None,
        )));
        for name in &rail.resurrectable {
            rows.push(Row {
                text: paint(
                    &[
                        gap(1),
                        sp("↺", &palette.muted),
                        gap(1),
                        sp(display_text(name), &palette.muted),
                    ],
                    &[],
                    width,
                    None,
                ),
                bg: None,
                hit: Some(Hit::Session { name: name.clone() }),
            });
        }
    }
    rows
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

fn bar_cell(bar: Option<(usize, usize)>, row: usize, bg: Option<&str>, palette: &Palette) -> String {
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
fn max_entry_scroll(entries: &[PanelEntry], content_height: usize) -> usize {
    let mut remaining: usize = entries.iter().map(|entry| entry.rows.len()).sum();
    let mut scroll = 0;
    while remaining > content_height && scroll + 1 < entries.len() {
        remaining -= entries[scroll].rows.len();
        scroll += 1;
    }
    scroll
}

fn render_full(rail: &mut Rail, rows: usize, cols: usize) -> String {
    let palette = rail.palette.clone();
    let width = cols - 1; // the last column holds the scrollbar
    let footer = rows >= FOOTER_MIN_ROWS;
    let body = rows - usize::from(footer);

    let session_rows = session_section_rows(rail, width);
    let mut agents = agent_entries(rail, width);
    let known_agents = rail.entries().iter().filter(|e| e.is_agent).count();
    let cursor = rail.resolve_cursor();
    if agents.is_empty() {
        agents.push(PanelEntry {
            rows: vec![Row::plain(paint(
                &[gap(3), dim("no agents reporting")],
                &[],
                width,
                None,
            ))],
            spins: false,
            label_change: None,
        });
    }

    // A fixed split keeps the Agents header at the same row however many
    // sessions exist, so the agent list stays where the eye expects it.
    // Agents always keep at least a header and two rows.
    let percent = rail.sessions_percent.unwrap_or(DEFAULT_SESSIONS_PERCENT);
    let sessions_h = (body * percent / 100).min(body - 4).max(2);
    let agents_h = body - sessions_h - 1;

    let mut lines: Vec<String> = Vec::with_capacity(rows);
    let mut hits = Vec::new();

    // Sessions.
    lines.push(header("Sessions", None, &palette, cols));
    let content = sessions_h - 1;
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

    lines.push(paint(&[sp("─".repeat(cols), &palette.rule)], &[], cols, None));

    // Agents.
    let agents_top = lines.len();
    lines.push(header("Agents", Some(known_agents), &palette, cols));
    let content = agents_h - 1;
    if let Some(index) = cursor {
        if std::mem::take(&mut rail.reveal_selection) {
            let entry_rows: Vec<usize> = agents.iter().map(|e| e.rows.len()).collect();
            rail.agents_scroll = reveal_scroll(rail.agents_scroll, index, &entry_rows, content);
        }
    }
    rail.agents_max_scroll = max_entry_scroll(&agents, content);
    rail.agents_scroll = rail.agents_scroll.min(rail.agents_max_scroll);
    let total: usize = agents.iter().map(|e| e.rows.len()).sum();
    let offset: usize = agents[..rail.agents_scroll]
        .iter()
        .map(|e| e.rows.len())
        .sum();
    let bar = scrollbar(total, content, offset);
    let mut used = 0;
    for entry in agents.iter().skip(rail.agents_scroll) {
        let remaining = content - used;
        if remaining == 0 {
            break;
        }
        let shown: &[Row] = if entry.rows.len() <= remaining {
            &entry.rows
        } else {
            &entry.rows[..1]
        };
        note_animation(rail, entry);
        for row in shown {
            let y = lines.len();
            if let Some(hit) = &row.hit {
                hits.push((y, 0, cols, hit.clone()));
            }
            lines.push(format!(
                "{}{}",
                row.text,
                bar_cell(bar, used, row.bg.as_deref(), &palette)
            ));
            used += 1;
        }
    }
    while used < content {
        lines.push(format!(
            "{}{}",
            paint(&[], &[], width, None),
            bar_cell(bar, used, None, &palette)
        ));
        used += 1;
    }
    rail.agents_area = (agents_top, agents_top + agents_h);

    if footer {
        let hint = if rail.selectable {
            "↵ jump · j/k move"
        } else {
            "click to jump · scroll"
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
    let agents = agent_entries(rail, cols);
    rail.scroll_target = crate::model::ScrollTarget::Agents;
    rail.agents_area = (0, rows);
    rail.agents_max_scroll = agents.len().saturating_sub(rows);
    rail.agents_scroll = rail.agents_scroll.min(rail.agents_max_scroll);

    let mut lines: Vec<String> = Vec::with_capacity(rows);
    if agents.is_empty() {
        lines.push(paint(&[gap(1), dim("no agents")], &[], cols, None));
    }
    let skip = rail.agents_scroll;
    for entry in agents.iter().skip(skip).take(rows) {
        note_animation(rail, entry);
        let row = &entry.rows[0];
        if let Some(hit) = &row.hit {
            rail.hits.push((lines.len(), 0, cols, hit.clone()));
        }
        lines.push(row.text.clone());
    }
    while lines.len() < rows {
        lines.push(" ".repeat(cols));
    }
    lines.join("\n")
}

/// A strip of glyphs for very narrow panes: a numbered status glyph per
/// session, a rule, then an app icon and status glyph per agent.
fn render_strip(rail: &mut Rail, rows: usize, cols: usize) -> String {
    let palette = rail.palette.clone();
    let frame = rail.spinner_frame();
    let sessions = rail.session_rows();
    let session_h = if rows >= 3 {
        sessions.len().min((rows / 3).max(1))
    } else {
        0
    };
    let rule = usize::from(session_h > 0);
    let agents_h = rows - session_h - rule;

    let mut lines: Vec<String> = Vec::with_capacity(rows);
    let mut hits = Vec::new();
    for (index, session) in sessions.iter().take(session_h).enumerate() {
        let (glyph, color) = match session.attention {
            Some((status, _)) => (status_glyph(status, 0), palette.status(status)),
            None => (UNKNOWN_GLYPH, palette.muted.as_str()),
        };
        let bg = if session.current {
            palette.band.clone()
        } else {
            None
        };
        if !session.current {
            hits.push((
                lines.len(),
                0,
                cols,
                Hit::Session {
                    name: session.name.clone(),
                },
            ));
        }
        lines.push(paint(
            &[sp(format!("{:>2}", index + 1), &palette.muted), sp(glyph, color)],
            &[],
            cols,
            bg.as_deref(),
        ));
    }
    rail.sessions_area = (0, session_h);
    if rule > 0 {
        lines.push(paint(&[sp("─".repeat(cols), &palette.rule)], &[], cols, None));
    }

    let agents_top = lines.len();
    let count = rail.entries().len();
    rail.agents_area = (agents_top, rows);
    rail.agents_max_scroll = count.saturating_sub(agents_h);
    rail.agents_scroll = rail.agents_scroll.min(rail.agents_max_scroll);
    let mut spins = false;
    for entry in rail.entries().iter().skip(rail.agents_scroll).take(agents_h) {
        let kind = AppKind::of(entry.app.as_deref());
        spins |= entry.status == AttentionStatus::Working;
        hits.push((
            lines.len(),
            0,
            cols,
            Hit::Item {
                session: entry.session.clone(),
                pane_id: entry.pane_id,
            },
        ));
        lines.push(paint(
            &[
                gap(1),
                sp(kind.icon(), palette.app(kind)),
                sp(
                    status_glyph(entry.status, frame),
                    palette.status(entry.status),
                ),
            ],
            &[],
            cols,
            None,
        ));
    }
    rail.animation.spinner = spins;
    while lines.len() < rows {
        lines.push(" ".repeat(cols));
    }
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
