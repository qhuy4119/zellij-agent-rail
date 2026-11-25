//! Rendering for the attention rail.
//!
//! Structure follows herdr's sidebar: sessions occupy the upper area and the
//! two-line agent list is anchored in a dedicated lower area.
//!
//! ```text
//! ╭─ zellij ──────────────────╮
//! │ ◉ 2 need · ✗ 1 fail       │
//! │                           │
//! │ Sessions                  │
//! │▌▸ unflappable-duck current│
//! │▌  · 2 need · 1 run        │
//! │                           │
//! │       (session area)      │
//! │───────────────────────────│
//! │ Agents (2)                 │
//! │ ▸ unflappable-duck · #1   │
//! │   pi · review api         │
//! │ ✓ polished-foxglove · #2  │
//! │   claude                  │
//! │       (agent area)        │
//! ╰─ click: jump · scroll ────╯
//! ```
//!
//! Status glyphs use the terminal palette; the current-session rows carry an
//! accent bar in the left gutter rather than a background fill, so the marker
//! reads on dark and light themes alike. Every row registers a full-width hit
//! region at its pane-content row.
//!
//! When the pane is too small for the box, the rail degrades to one row per
//! agent with no chrome; inside the box, an entry that does not fit in the
//! remaining rows of its panel collapses to a single row instead of vanishing.

use std::collections::BTreeMap;

use zellij_tile::prelude::*;

use crate::model::{Entry, Hit, Rail};
use crate::status::*;

/// Rows rendered before the body (top border, counts, spacer). Mouse events
/// are pane-content-relative, so hit rows must account for these.
pub const BODY_OFFSET: usize = 3;
/// Gutter marker for the current session's rows. A foreground-only accent
/// stays legible whatever the terminal background is.
const CURRENT_MARK: &str = "▌";
/// Reverse video marks the keyboard cursor; it follows the terminal theme.
const CURSOR_ROW_STYLE: &str = "\u{1b}[7m";

/// One styled piece of a line. `text` is plain; `style` is prepended and
/// RESET appended only if the piece is actually rendered.
struct Seg {
    text: String,
    style: &'static str,
}

type Line = (String, Option<Hit>);

/// A logical list entry may occupy more than one row; scrolling never splits
/// it. `compact` is the one-row form used when the full rows do not fit.
struct PanelEntry {
    rows: Vec<Line>,
    compact: Line,
}

fn seg(text: impl Into<String>) -> Seg {
    Seg {
        text: text.into(),
        style: "",
    }
}

fn styled(text: impl Into<String>, style: &'static str) -> Seg {
    Seg {
        text: text.into(),
        style,
    }
}

fn seg_width(parts: &[Seg]) -> usize {
    parts
        .iter()
        .map(|s| graphemes::display_width(&s.text))
        .sum()
}

/// Compose segments into exactly `width` display columns: truncates the tail
/// (with an ellipsis on the last kept segment) and pads with spaces.
fn compose(parts: Vec<Seg>, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for part in &parts {
        let w = graphemes::display_width(&part.text);
        if used + w > width {
            let budget = width.saturating_sub(used);
            if budget > 0 {
                let cut = graphemes::truncate_end(&part.text, budget, "…").into_owned();
                if !cut.is_empty() {
                    out.push_str(part.style);
                    out.push_str(&cut);
                    out.push_str(RESET);
                    used += graphemes::display_width(&cut);
                }
            }
            break;
        }
        if !part.text.is_empty() {
            out.push_str(part.style);
            out.push_str(&part.text);
            out.push_str(RESET);
        }
        used += w;
    }
    if used < width {
        out.push_str(&" ".repeat(width - used));
    }
    out
}

/// Compose with the last segment right-aligned instead of padded.
fn compose_lr(left: Vec<Seg>, right: Vec<Seg>, width: usize) -> String {
    let right_w = seg_width(&right);
    if right_w >= width {
        return compose(right, width);
    }
    let mut line = compose(left, width - right_w);
    for part in &right {
        if !part.text.is_empty() {
            line.push_str(part.style);
            line.push_str(&part.text);
            line.push_str(RESET);
        }
    }
    line
}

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

/// A copy of `entry` with every displayed string passed through
/// `display_text`. Hits keep using the original entry, since the session
/// name must reach Zellij unaltered to switch to it.
fn display_entry(entry: &Entry) -> Entry {
    let mut shown = entry.clone();
    shown.session = display_text(&entry.session);
    shown.app = entry.app.as_deref().map(display_text);
    shown.title = display_text(&entry.title);
    shown.tab_name = display_text(&entry.tab_name);
    shown.attention.text = display_text(&entry.attention.text);
    if let Some(remembered) = shown.attention.remembered.as_mut() {
        remembered.text = display_text(&remembered.text);
    }
    shown
}

/// Short tag telling apart panes that share an identity. Terminal and plugin
/// pane ids are separate number spaces, so the tags must differ in form.
pub(crate) fn pane_tag(pane_id: PaneId) -> String {
    match pane_id {
        PaneId::Terminal(id) => format!("p{id}"),
        PaneId::Plugin(id) => format!("plugin {id}"),
    }
}

/// Highest priority of `status` and all the non-zero counts.
fn aggregate(status: &AttentionStatus, counts: &AttentionCounts) -> AttentionStatus {
    if counts.needs_you > 0 {
        return AttentionStatus::NeedsYou;
    }
    if counts.failed > 0 {
        return AttentionStatus::Failed;
    }
    if status_rank(status) >= status_rank(&AttentionStatus::Done) {
        return status.clone();
    }
    if counts.done > 0 {
        return AttentionStatus::Done;
    }
    if counts.working > 0 {
        return AttentionStatus::Working;
    }
    status.clone()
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

// ---------------------------------------------------------------------------

pub fn render(rail: &mut Rail, rows: usize, cols: usize) -> String {
    rail.hits.clear();

    if rail.permission_denied {
        return render_permission_denied(rows, cols);
    }

    if rows == 0 || cols < 3 {
        rail.agents_panel_start = 0;
        return String::new();
    }
    if rows < 9 || cols < 12 {
        return render_compact(rail, rows, cols);
    }

    let inner = cols.saturating_sub(2); // between the box borders
    let mut session_entries: Vec<PanelEntry> = Vec::new();

    // ---- SESSIONS (top panel) ----
    let current_attention = rail
        .sessions
        .iter()
        .find(|s| s.name == rail.current_session)
        .map(|s| s.attention.clone());
    let current_name = display_text(&rail.current_session);

    let (glyph, color) = status_glyph(&match &current_attention {
        Some(a) => aggregate(&a.status, &a.counts),
        None => AttentionStatus::Idle,
    });
    let current_counts = current_attention
        .as_ref()
        .map(|a| session_counts_right(&a.counts))
        .unwrap_or_default();
    let current = Row::new((glyph, color), current_name.clone(), None)
        .gutter(styled(CURRENT_MARK, C_ACCENT))
        .style(BOLD)
        .right("current");
    let mut current_rows = vec![row_line(current, inner)];
    if !current_counts.is_empty() {
        let counts_line = compose(
            vec![
                styled(CURRENT_MARK, C_ACCENT),
                seg("  "),
                styled(format!("· {current_counts}"), DIM),
            ],
            inner,
        );
        current_rows.push((counts_line, None));
    }
    let current_compact = compact_session_line(
        styled(CURRENT_MARK, C_ACCENT),
        (glyph, color),
        &current_name,
        if current_counts.is_empty() {
            "current"
        } else {
            &current_counts
        },
        inner,
    );
    session_entries.push(PanelEntry {
        rows: current_rows,
        compact: (current_compact, None),
    });

    // Each other Zellij session has a state row and dim secondary counts.
    for session in rail
        .sessions
        .iter()
        .filter(|s| s.name != rail.current_session)
    {
        let (glyph, color) = status_glyph(&aggregate(
            &session.attention.status,
            &session.attention.counts,
        ));
        let hit = Hit::Session {
            name: session.name.clone(),
        };
        let name = display_text(&session.name);
        let row = Row::new((glyph, color), name.clone(), Some(hit.clone())).style(BOLD);
        let mut rows = vec![row_line(row, inner)];
        let counts = session_counts_right(&session.attention.counts);
        if !counts.is_empty() {
            rows.push((
                compose(vec![seg("   "), styled(format!("· {counts}"), DIM)], inner),
                Some(hit.clone()),
            ));
        }
        let compact = compact_session_line(seg(" "), (glyph, color), &name, &counts, inner);
        session_entries.push(PanelEntry {
            rows,
            compact: (compact, Some(hit)),
        });
    }

    // ---- AGENTS (bottom panel) ----
    let (entries, cursor) = rail.entries_for_render();
    let agents = AgentList::build(entries);
    let mut agent_entries: Vec<PanelEntry> = Vec::new();
    if agents.items.is_empty() {
        let line = compose(vec![seg("   "), styled("no agents reporting", DIM)], inner);
        agent_entries.push(PanelEntry {
            rows: vec![(line.clone(), None)],
            compact: (line, None),
        });
    }

    for (shown, hit) in &agents.items {
        let (glyph, color) = status_glyph(&shown.status);
        let identity = entry_identity(shown);
        let duplicate = agents.is_duplicate(shown);
        let tag = pane_tag(shown.pane_id);
        let put_pane_tag_in_context = duplicate
            && 3 + graphemes::display_width(&identity) + 3 + graphemes::display_width(&tag)
                > inner;
        let label_identity = if duplicate && !put_pane_tag_in_context {
            format!("{identity} · {tag}")
        } else {
            identity.clone()
        };

        let message = entry_message(shown);
        let label = if message.is_empty() {
            label_identity
        } else {
            format!("{label_identity} · {message}")
        };

        let context = agent_context(shown, put_pane_tag_in_context, inner);
        let context_row = Row::new((glyph, color), context, Some(hit.clone())).style(DIM);
        let context_line = row_line(context_row, inner);
        let label_line = compose(vec![seg("   "), styled(label.clone(), BOLD)], inner);

        // One-row form: the identity leads, the location trails and is the
        // first thing truncated.
        let mut compact = vec![
            seg(" "),
            styled(glyph, color),
            seg(" "),
            styled(label, BOLD),
        ];
        let short_context = tab_context(&shown.tab_name).unwrap_or_else(|| shown.session.clone());
        let short_context = if duplicate && put_pane_tag_in_context {
            format!("{short_context} · {tag}")
        } else {
            short_context
        };
        if !short_context.is_empty() {
            compact.push(styled(format!(" · {short_context}"), DIM));
        }
        agent_entries.push(PanelEntry {
            rows: vec![context_line, (label_line, Some(hit.clone()))],
            compact: (compose(compact, inner), Some(hit.clone())),
        });
    }

    if let Some(index) = cursor {
        if let Some(entry) = agent_entries.get_mut(index) {
            for (line, _) in &mut entry.rows {
                *line = cursor_row(line);
            }
        }
    }

    // Keep the same top/bottom balance as the reference sidebars. The agents
    // panel gets the lower 45%; the divider is part of the fixed body.
    let body_rows = rows.saturating_sub(BODY_OFFSET + 1); // top chrome + footer
    let (sessions_height, divider_rows, agents_height) = panel_heights(body_rows);
    if let Some(index) = cursor {
        if std::mem::take(&mut rail.reveal_selection) {
            let entry_rows: Vec<usize> = agent_entries.iter().map(|e| e.rows.len()).collect();
            rail.agents_scroll = crate::model::reveal_scroll(
                rail.agents_scroll,
                index,
                &entry_rows,
                agents_height.saturating_sub(1), // minus the panel header
            );
        }
    }
    let agents_top = BODY_OFFSET + sessions_height + divider_rows;
    rail.agents_panel_start = agents_top;

    let mut out = String::new();
    let mut hits = Vec::new();

    out.push_str(&boxed_top(cols, "zellij"));
    out.push('\n');

    let mut counts_segs = vec![seg(" ")];
    counts_segs.extend(counts_segments(&rail.counts));
    push_boxed_line(&mut out, &compose(counts_segs, inner), inner);
    push_boxed_line(&mut out, &" ".repeat(inner), inner);

    draw_panel(
        &mut out,
        &session_entries,
        "Sessions",
        None,
        &mut rail.sessions_scroll,
        BODY_OFFSET,
        sessions_height,
        inner,
        cols,
        &mut hits,
    );

    for _ in 0..divider_rows {
        let divider = compose(vec![styled("─".repeat(inner), DIM)], inner);
        push_boxed_line(&mut out, &divider, inner);
    }

    draw_panel(
        &mut out,
        &agent_entries,
        "Agents",
        Some(agents.known_agents),
        &mut rail.agents_scroll,
        agents_top,
        agents_height,
        inner,
        cols,
        &mut hits,
    );

    rail.hits = hits;
    out.push_str(&boxed_bottom(cols, "click: jump · scroll"));
    out
}

/// Sidebar entries prepared for display: each display-safe entry paired with
/// the hit built from the original, plus the duplicate-identity index.
struct AgentList {
    items: Vec<(Entry, Hit)>,
    known_agents: usize,
    identity_counts: BTreeMap<(String, String, String), usize>,
}

impl AgentList {
    fn build(entries: Vec<Entry>) -> AgentList {
        let known_agents = entries.iter().filter(|e| e.is_agent).count();
        let items: Vec<(Entry, Hit)> = entries
            .iter()
            .map(|entry| {
                let hit = Hit::Item {
                    session: entry.session.clone(),
                    pane_id: entry.pane_id,
                };
                (display_entry(entry), hit)
            })
            .collect();
        let mut identity_counts = BTreeMap::new();
        for (shown, _) in &items {
            *identity_counts.entry(identity_key(shown)).or_insert(0) += 1;
        }
        AgentList {
            items,
            known_agents,
            identity_counts,
        }
    }

    fn is_duplicate(&self, shown: &Entry) -> bool {
        self.identity_counts
            .get(&identity_key(shown))
            .copied()
            .unwrap_or(0)
            > 1
    }
}

fn identity_key(shown: &Entry) -> (String, String, String) {
    (
        entry_identity(shown),
        shown.session.clone(),
        shown.tab_name.clone(),
    )
}

/// Chrome-less layout for panes too small for the box: one row per agent,
/// glyph and identity only, honoring the agents scroll offset.
fn render_compact(rail: &mut Rail, rows: usize, cols: usize) -> String {
    let (entries, _) = rail.entries_for_render();
    let agents = AgentList::build(entries);
    rail.agents_panel_start = 0;
    rail.scroll_target = crate::model::ScrollTarget::Agents;

    let max_scroll = agents.items.len().saturating_sub(rows);
    rail.agents_scroll = rail.agents_scroll.min(max_scroll);

    let mut lines: Vec<String> = Vec::with_capacity(rows);
    if agents.items.is_empty() {
        lines.push(compose(vec![styled("· no agents", DIM)], cols));
    }
    for (shown, hit) in agents.items.iter().skip(rail.agents_scroll).take(rows) {
        let (glyph, color) = status_glyph(&shown.status);
        let mut identity = entry_identity(shown);
        if agents.is_duplicate(shown) {
            identity = format!("{identity} · {}", pane_tag(shown.pane_id));
        }
        let mut parts = vec![styled(glyph, color), seg(" "), styled(identity, BOLD)];
        let message = entry_message(shown);
        if !message.is_empty() {
            parts.push(styled(format!(" · {message}"), DIM));
        }
        rail.hits.push((lines.len(), 0, cols, hit.clone()));
        lines.push(compose(parts, cols));
    }
    while lines.len() < rows {
        lines.push(" ".repeat(cols));
    }
    lines.join("\n")
}

fn panel_heights(body_rows: usize) -> (usize, usize, usize) {
    let divider = usize::from(body_rows >= 5);
    let panel_rows = body_rows.saturating_sub(divider);
    // A sessions panel needs a header plus at least one row to show anything;
    // below that, all rows go to the agents.
    if panel_rows <= 4 {
        return (0, 0, body_rows);
    }

    let sessions = ((panel_rows * 11 + 19) / 20).clamp(2, panel_rows - 3);
    (sessions, divider, panel_rows - sessions)
}

#[allow(clippy::too_many_arguments)]
fn draw_panel(
    out: &mut String,
    entries: &[PanelEntry],
    title: &str,
    count: Option<usize>,
    scroll: &mut usize,
    top: usize,
    height: usize,
    inner: usize,
    cols: usize,
    hits: &mut Vec<(usize, usize, usize, Hit)>,
) {
    if height == 0 {
        return;
    }

    let header = section_header(title, count, inner);
    push_boxed_line(out, &header, inner);
    let content_height = height.saturating_sub(1);
    let max_scroll = max_entry_scroll(entries, content_height);
    *scroll = (*scroll).min(max_scroll);

    let mut used_rows = 0;
    for entry in entries.iter().skip(*scroll) {
        let remaining = content_height - used_rows;
        if remaining == 0 {
            break;
        }
        let lines: &[Line] = if entry.rows.len() <= remaining {
            &entry.rows
        } else {
            std::slice::from_ref(&entry.compact)
        };
        for (line, hit) in lines {
            push_boxed_line(out, line, inner);
            if let Some(hit) = hit {
                hits.push((top + 1 + used_rows, 0, cols, hit.clone()));
            }
            used_rows += 1;
        }
    }
    while used_rows < content_height {
        push_boxed_line(out, &" ".repeat(inner), inner);
        used_rows += 1;
    }
}

/// Smallest offset at which the tail of the list fits at full height. The
/// last entry always stays reachable, collapsed to one row if necessary.
fn max_entry_scroll(entries: &[PanelEntry], content_height: usize) -> usize {
    let mut remaining: usize = entries.iter().map(|entry| entry.rows.len()).sum();
    let mut scroll = 0;
    while remaining > content_height && scroll + 1 < entries.len() {
        remaining = remaining.saturating_sub(entries[scroll].rows.len());
        scroll += 1;
    }
    scroll
}

fn push_boxed_line(out: &mut String, line: &str, inner: usize) {
    out.push('│');
    out.push_str(line);
    let used = graphemes::display_width(line);
    out.push_str(&" ".repeat(inner.saturating_sub(used)));
    out.push('│');
    out.push('\n');
}

/// One-row session entry: name first, counts trailing so they truncate first.
fn compact_session_line(
    gutter: Seg,
    glyph: (&'static str, &'static str),
    name: &str,
    trailing: &str,
    inner: usize,
) -> String {
    let mut parts = vec![
        gutter,
        styled(glyph.0, glyph.1),
        seg(" "),
        styled(name, BOLD),
    ];
    if !trailing.is_empty() {
        parts.push(styled(format!(" · {trailing}"), DIM));
    }
    compose(parts, inner)
}

/// Mark the keyboard cursor row, keeping the mark through the
/// segment-level resets emitted by `compose`.
fn cursor_row(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    out.push_str(CURSOR_ROW_STYLE);
    out.push_str(&line.replace(RESET, &format!("{RESET}{CURSOR_ROW_STYLE}")));
    out.push_str(RESET);
    out
}

/// Without its permissions the rail receives no state, so it explains how
/// to recover instead of rendering an empty-looking list.
fn render_permission_denied(rows: usize, cols: usize) -> String {
    if rows == 0 || cols < 6 {
        return String::new();
    }
    let inner = cols - 2;
    let message = "permissions denied — focus this pane and reload the plugin to grant them";
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in message.split(' ') {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if graphemes::display_width(&candidate) + 1 > inner && !current.is_empty() {
            lines.push(std::mem::replace(&mut current, word.to_string()));
        } else {
            current = candidate;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }

    let mut out = boxed_top(cols, "zellij");
    let body_rows = rows.saturating_sub(2);
    for i in 0..body_rows {
        out.push('\n');
        let text = match i.checked_sub(1).and_then(|n| lines.get(n)) {
            Some(text) => compose(vec![seg(" "), styled(text.clone(), C_FAILED)], inner),
            None => " ".repeat(inner),
        };
        out.push('│');
        out.push_str(&text);
        out.push('│');
    }
    if rows >= 2 {
        out.push('\n');
        out.push_str(&boxed_bottom(cols, "permissions denied"));
    }
    out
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

/// The message shown beside an entry's identity. It always describes the
/// displayed status: when that status comes from the remembered record
/// rather than the live one, the live text and detail (progress, exit code,
/// blocked kind) belong to a different state and are not used.
fn entry_message(entry: &Entry) -> String {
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
    if !text.is_empty() && text != status_label(&entry.status) {
        text
    } else {
        attention_hint(&entry.status, live)
    }
}

fn agent_context(entry: &Entry, include_pane_id: bool, inner: usize) -> String {
    let max_context = inner.saturating_sub(3); // indent, state glyph, space
    let mut session = entry.session.clone();
    let mut tab = tab_context(&entry.tab_name);
    let pane = include_pane_id.then(|| pane_tag(entry.pane_id));

    let context_width = |session: &str, tab: &Option<String>, pane: &Option<String>| {
        let mut parts = Vec::new();
        if !session.is_empty() {
            parts.push(session.to_string());
        }
        if let Some(tab) = tab {
            parts.push(tab.clone());
        }
        if let Some(pane) = pane {
            parts.push(pane.clone());
        }
        graphemes::display_width(&parts.join(" · "))
    };

    // Preserve session context and the duplicate tag. A long tab name is the
    // first thing to shorten when the dim location row runs out of room.
    if context_width(&session, &tab, &pane) > max_context && pane.is_some() {
        tab = None;
    }
    if context_width(&session, &tab, &pane) > max_context {
        if let Some(tab_text) = tab.as_mut() {
            let session_width = if session.is_empty() {
                0
            } else {
                graphemes::display_width(&session) + 3
            };
            let pane_width = pane
                .as_ref()
                .map(|pane| 3 + graphemes::display_width(pane))
                .unwrap_or(0);
            let budget = max_context.saturating_sub(session_width + pane_width);
            if budget == 0 {
                tab = None;
            } else {
                *tab_text = graphemes::truncate_end(tab_text, budget, "…").into_owned();
            }
        }
    }
    if context_width(&session, &tab, &pane) > max_context && !session.is_empty() {
        let suffix_width = tab
            .as_ref()
            .map(|tab| 3 + graphemes::display_width(tab))
            .unwrap_or(0)
            + pane
                .as_ref()
                .map(|pane| 3 + graphemes::display_width(pane))
                .unwrap_or(0);
        session = graphemes::truncate_end(&session, max_context.saturating_sub(suffix_width), "…")
            .into_owned();
    }

    let mut parts = Vec::new();
    if !session.is_empty() {
        parts.push(session);
    }
    if let Some(tab) = tab {
        parts.push(tab);
    }
    if let Some(pane) = pane {
        parts.push(pane);
    }
    parts.join(" · ")
}

/// `╭─ title ───────────╮`, exactly `cols` wide.
fn boxed_top(cols: usize, title: &str) -> String {
    let title_w = graphemes::display_width(title);
    // overhead: "╭─ " (3) + " " (1) + "╮" (1) = 5
    let dots = cols.saturating_sub(title_w + 5);
    compose(
        vec![
            seg("╭─ "),
            styled(title, C_ACCENT),
            styled(format!(" {}╮", "─".repeat(dots)), DIM),
        ],
        cols,
    )
}

/// `╰─ hint ───────────╯`, exactly `cols` wide.
fn boxed_bottom(cols: usize, hint: &str) -> String {
    let budget = cols.saturating_sub(5);
    let hint_fit = if graphemes::display_width(hint) > budget {
        graphemes::truncate_end(hint, budget, "…").into_owned()
    } else {
        hint.to_string()
    };
    let fit_w = graphemes::display_width(&hint_fit);
    // overhead: "╰─ " (3) + " " + "╯" (1) = 5
    let dots = ((cols as isize) - ((fit_w + 5) as isize)).max(0) as usize;
    compose(
        vec![
            seg("╰─ "),
            styled(hint_fit, DIM),
            styled(format!(" {}╯", "─".repeat(dots)), DIM),
        ],
        cols,
    )
}

/// One body row.
struct Row {
    gutter: Seg,
    glyph: (&'static str, &'static str), // (char, color)
    title: String,
    title_style: &'static str,
    right: Vec<Seg>,
    hit: Option<Hit>,
}

impl Row {
    fn new(glyph: (&'static str, &'static str), title: impl Into<String>, hit: Option<Hit>) -> Row {
        Row {
            gutter: seg(" "),
            glyph,
            title: title.into(),
            title_style: "",
            right: Vec::new(),
            hit,
        }
    }

    /// Replace the one-column left gutter (blank by default).
    fn gutter(mut self, gutter: Seg) -> Row {
        self.gutter = gutter;
        self
    }

    fn style(mut self, style: &'static str) -> Row {
        self.title_style = style;
        self
    }

    fn right(mut self, text: impl Into<String>) -> Row {
        self.right = vec![styled(text, DIM)];
        self
    }
}

/// Compose a Row into a full-width line plus its hit.
fn row_line(row: Row, inner: usize) -> Line {
    let left = vec![
        row.gutter,
        styled(row.glyph.0, row.glyph.1),
        seg(" "),
        styled(row.title, row.title_style),
    ];
    (compose_lr(left, row.right, inner), row.hit)
}

fn section_header(label: &str, count: Option<usize>, inner: usize) -> String {
    let mut label_full = label.to_string();
    if let Some(count) = count {
        label_full.push_str(&format!(" ({count})"));
    }
    compose(vec![seg(" "), styled(label_full, BOLD)], inner)
}

/// What a status adds to an entry's label, e.g. "permission?". `live` is the
/// pane's live attention when it is what `status` reflects; its detail then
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

fn counts_segments(c: &AttentionCounts) -> Vec<Seg> {
    let mut parts: Vec<Seg> = Vec::new();
    if c.needs_you > 0 {
        parts.push(styled(format!("◉ {} need", c.needs_you), C_NEEDS));
    }
    if c.failed > 0 {
        parts.push(styled(format!("✗ {} fail", c.failed), C_FAILED));
    }
    if c.working > 0 {
        parts.push(styled(format!("▸ {} run", c.working), C_WORK));
    }
    if c.done > 0 {
        parts.push(styled(format!("✓ {} done", c.done), C_DONE));
    }
    if c.new_output > 0 {
        parts.push(styled(format!("✚ {}", c.new_output), C_NEW_OUT));
    }
    if parts.is_empty() {
        return vec![styled("all quiet", DIM)];
    }
    let mut out: Vec<Seg> = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(styled(" · ", ""));
        }
        out.push(part);
    }
    out
}

fn session_counts_right(c: &AttentionCounts) -> String {
    let mut parts: Vec<String> = Vec::new();
    if c.needs_you > 0 {
        parts.push(format!("{} need", c.needs_you));
    }
    if c.failed > 0 {
        parts.push(format!("{} fail", c.failed));
    }
    if c.working > 0 {
        parts.push(format!("{} run", c.working));
    }
    if c.done > 0 {
        parts.push(format!("{} done", c.done));
    }
    parts.join(" · ")
}
