//! Tests for the attention rail.
//!
//! These run on the host target (`cargo test`): zellij-tile's shim is a
//! no-op outside wasm32, so state, events and rendering are exercised
//! directly through `Rail`.

use std::collections::BTreeMap;
use std::time::Duration;

use zellij_tile::prelude::*;

use crate::host::{
    attached_clients, delete_plan, format_names, parse_names, ready_session, DeletePlan,
    HostAction, HostReply, PreviewView,
};
use crate::model::{
    most_urgent, next_urgent, reveal_scroll, Config, Entry, Hit, Rail, RailCommand, Section,
    DELETED_HIDDEN_MS, DELETE_CONFIRM_MS, NOTICE_MS, SESSION_LIST_INTERVAL_MS,
};
use crate::palette::{luminance, rgb_of, Palette};
use crate::render;

/// A fixed wall-clock time, so ages and spinner frames are deterministic.
const NOW: u64 = 1_700_000_000_000;

// ---------------------------------------------------------------- fixtures

fn attention(
    status: AttentionStatus,
    source: Option<AttentionSource>,
    app: Option<&str>,
    text: &str,
) -> PaneAttention {
    let mut attention = PaneAttention {
        status,
        source,
        text: text.to_string(),
        ..PaneAttention::default()
    };
    if let Some(app) = app {
        attention.detail.app = Some(app.to_string());
    }
    attention
}

fn agent_attention(status: AttentionStatus, app: &str) -> PaneAttention {
    attention(status, Some(AttentionSource::ProgramStatus), Some(app), "")
}

fn remembered_done() -> PaneAttention {
    PaneAttention {
        status: AttentionStatus::Idle,
        remembered: Some(RememberedStatus {
            status: AttentionStatus::Done,
            text: String::new(),
            since_ms: 1,
        }),
        ..PaneAttention::default()
    }
}

fn item(pane: u32, tab: &str, title: &str, attention: PaneAttention) -> (String, AttentionItem) {
    let it = AttentionItem {
        pane_id: PaneId::Terminal(pane),
        tab_id: 1,
        tab_name: tab.to_string(),
        pane_title: title.to_string(),
        attention,
    };
    ("main".to_string(), it)
}

fn agent(pane: u32, app: &str, status: AttentionStatus) -> (String, AttentionItem) {
    item(
        pane,
        "Tab #1",
        &format!("t{pane}"),
        agent_attention(status, app),
    )
}

fn in_session(session: &str, (_, mut it): (String, AttentionItem)) -> (String, AttentionItem) {
    it.tab_id = 1;
    (session.to_string(), it)
}

fn session_attention(counts: AttentionCounts) -> SessionAttention {
    SessionAttention {
        status: counts.highest_counted(),
        counts,
        ..SessionAttention::default()
    }
}

fn global(items: Vec<(String, AttentionItem)>) -> GlobalAttention {
    global_in("main", items)
}

/// A snapshot as published by session `current`: its items and aggregate
/// are flagged current.
fn global_in(current: &str, items: Vec<(String, AttentionItem)>) -> GlobalAttention {
    let mut sessions: Vec<String> = vec![current.to_string()];
    for (session, _) in &items {
        if !sessions.contains(session) {
            sessions.push(session.clone());
        }
    }
    let mut g = GlobalAttention {
        current_session: current.to_string(),
        ..GlobalAttention::default()
    };
    g.sessions = sessions
        .iter()
        .map(|name| {
            let mut counts = AttentionCounts::default();
            for (session, it) in &items {
                if session == name {
                    counts.add(&it.attention);
                }
            }
            GlobalSessionAttention {
                name: name.clone(),
                is_current: name == current,
                attention: session_attention(counts),
            }
        })
        .collect();
    g.items = items
        .into_iter()
        .map(|(session, item)| GlobalAttentionItem {
            is_current: session == current,
            session,
            item,
        })
        .collect();
    g
}

fn rail_with(items: Vec<(String, AttentionItem)>) -> Rail {
    let mut rail = Rail::default();
    rail.handle_event(Event::GlobalAttentionUpdate(global(items)), NOW);
    rail
}

fn session_info(name: &str, current: bool) -> SessionInfo {
    SessionInfo {
        name: name.to_string(),
        is_current_session: current,
        ..SessionInfo::default()
    }
}

/// Strip SGR/escape sequences.
fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn display_width(s: &str) -> usize {
    graphemes::display_width(&strip_ansi(s))
}

fn frame(rail: &mut Rail, rows: usize, cols: usize) -> Vec<String> {
    let out = rail.frame(rows, cols, rail.now_ms.max(NOW));
    out.split('\n').map(str::to_string).collect()
}

fn plain(lines: &[String]) -> Vec<String> {
    lines.iter().map(|l| strip_ansi(l)).collect()
}

fn assert_exact(lines: &[String], rows: usize, cols: usize) {
    assert_eq!(lines.len(), rows, "{rows}x{cols}: exactly `rows` lines");
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(
            display_width(line),
            cols,
            "{rows}x{cols}: line {i} must be exactly `cols` wide: {:?}",
            strip_ansi(line)
        );
    }
}

/// A representative rail: three running sessions (one never answered the
/// attention query), an exited one, and agents in several states.
fn sample_rail() -> Rail {
    let mut blocked = agent_attention(AttentionStatus::NeedsYou, "claude");
    blocked.detail.kind = Some(BlockedKind::Permission);
    blocked.since_ms = NOW - 4 * 60_000;
    let mut working = attention(
        AttentionStatus::Working,
        Some(AttentionSource::ProgramStatus),
        Some("pi"),
        "refactoring the parser",
    );
    working.since_ms = NOW - 30_000;
    let mut done = agent_attention(AttentionStatus::Done, "codex");
    done.since_ms = NOW - 2 * 3_600_000;
    let mut failed = attention(AttentionStatus::Failed, None, None, "");
    failed.detail.exit_code = Some(101);
    failed.since_ms = NOW - 12 * 60_000;
    let mut opencode = agent_attention(AttentionStatus::Idle, "opencode");
    opencode.since_ms = NOW - 3 * 86_400_000;
    let mut rail = rail_with(vec![
        item(1, "Tab #2", "claude", blocked),
        item(2, "Tab #1", "pi", working),
        in_session("kilnworks", item(3, "review", "codex", done)),
        item(4, "Tab #1", "cargo test", failed),
        in_session("kilnworks", item(5, "Tab #1", "oc", opencode)),
    ]);
    rail.handle_event(
        Event::SessionUpdate(
            vec![
                session_info("main", true),
                session_info("kilnworks", false),
                session_info("dotfiles", false),
            ],
            vec![("old-project".to_string(), Duration::from_secs(3600))],
        ),
        NOW,
    );
    rail
}

// ------------------------------------------------------------------ layout

/// Every layout fills exactly `rows` lines of exactly `cols` columns.
#[test]
fn render_fills_exact_rows_and_cols() {
    let mut rail = sample_rail();
    for (rows, cols) in [
        (24, 30),
        (39, 30),
        (16, 40),
        (8, 30),
        (7, 30),
        (3, 20),
        (24, 11),
        (24, 4),
        (2, 3),
        (1, 1),
    ] {
        let lines = frame(&mut rail, rows, cols);
        assert_exact(&lines, rows, cols);
    }
    let mut themed = sample_rail();
    themed.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    assert_exact(&frame(&mut themed, 24, 30), 24, 30);
}

/// The full layout: sessions on top, a rule, agents below, no box and no
/// summary line.
#[test]
fn full_layout_has_two_sections_and_no_chrome() {
    let mut rail = sample_rail();
    let lines = plain(&frame(&mut rail, 24, 30));
    assert_eq!(lines[0].trim(), "Sessions");
    let rule = lines
        .iter()
        .position(|l| l.chars().all(|c| c == '─'))
        .expect("a full-width rule");
    assert!(lines[rule + 1].trim_start().starts_with("Agents"));
    assert!(
        lines[rule + 1].trim_end().ends_with('4'),
        "agent count: {}",
        lines[rule + 1]
    );
    for line in &lines {
        assert!(!line.contains('╭') && !line.contains('│') && !line.contains('╰'));
    }
    assert!(
        lines[23].contains("click to jump"),
        "footer hint: {:?}",
        lines[23]
    );
}

/// Prints the 30×24 frame (`cargo test mock -- --nocapture`).
#[test]
fn mock_30x24() {
    let mut rail = sample_rail();
    let lines = plain(&frame(&mut rail, 24, 30));
    println!("┌{}┐", "─".repeat(30));
    for line in &lines {
        println!("│{line}│");
    }
    println!("└{}┘", "─".repeat(30));
}

/// Agent rows: icon and name, muted location, age and status glyph at the
/// right edge; a second row only when there is a message.
#[test]
fn agent_rows_show_identity_location_age_and_status() {
    let mut rail = sample_rail();
    let lines = plain(&frame(&mut rail, 24, 30));
    let row = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("{needle} rendered: {lines:#?}"))
    };
    let claude = row("✻ claude");
    assert!(lines[claude].contains("#2"), "{}", lines[claude]);
    assert!(
        lines[claude].trim_end().ends_with("4m ●"),
        "{}",
        lines[claude]
    );
    assert_eq!(lines[claude + 1].trim(), "permission?");

    let pi = row("π pi");
    assert!(lines[pi].trim_end().ends_with("now ◐"), "{}", lines[pi]);
    assert_eq!(lines[pi + 1].trim(), "refactoring the parser");

    let codex = row("⊙ codex");
    assert!(lines[codex].contains("kilnworks"), "foreign session shown");
    assert!(lines[codex].trim_end().ends_with("2h ✓"));
    assert!(
        !lines[codex + 1].starts_with("   "),
        "no message row for codex"
    );

    let failed = row("• cargo test");
    assert!(lines[failed].trim_end().ends_with("12m ×"));
    assert_eq!(lines[failed + 1].trim(), "exit 101");
}

/// Clicks resolve to the target shown on the clicked row.
#[test]
fn hits_land_on_rows_showing_their_target() {
    let mut rail = sample_rail();
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(!rail.hits.is_empty());
    for (row, x0, x1, hit) in &rail.hits {
        assert_eq!((*x0, *x1), (0, 30));
        let line = &lines[*row];
        match hit {
            Hit::Session { name } => assert!(line.contains(name.as_str()), "{row}: {line}"),
            Hit::Item { pane_id, .. } => {
                let entry = rail
                    .entries()
                    .iter()
                    .find(|e| e.pane_id == *pane_id)
                    .unwrap();
                let full = entry.app.clone().unwrap_or(entry.title.clone());
                let name: String = full.chars().take(6).collect();
                let above = &lines[row - 1];
                assert!(
                    line.contains(&name) || above.contains(&name),
                    "{row}: {line} for {name}"
                );
            }
        }
    }
    let dotfiles = lines.iter().position(|l| l.contains("dotfiles")).unwrap();
    rail.handle_event(Event::Mouse(Mouse::LeftClick(dotfiles as isize, 3)), NOW);
    assert_eq!(
        rail.pending.last(),
        Some(&HostAction::SwitchSession("dotfiles".into()))
    );

    let main = lines.iter().position(|l| l.contains("main")).unwrap();
    rail.pending.clear();
    rail.handle_event(Event::Mouse(Mouse::LeftClick(main as isize, 3)), NOW);
    assert!(
        rail.pending.is_empty(),
        "clicking the current session does nothing"
    );
}

/// Too short for sections: one row per agent. Too narrow: a glyph strip.
#[test]
fn small_panes_degrade() {
    let mut rail = sample_rail();
    let lines = plain(&frame(&mut rail, 5, 30));
    assert!(lines[0].contains("claude"), "most urgent first: {lines:?}");
    assert!(!lines.iter().any(|l| l.contains("Sessions")));
    assert_eq!(rail.hits.len(), 5);

    let lines = plain(&frame(&mut rail, 12, 6));
    assert_eq!(lines[0], " 1●   ", "numbered session glyphs");
    assert!(lines.iter().any(|l| l == "──────"));
    assert!(lines.iter().any(|l| l.starts_with(" ✻●")), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with(" π◐")));
}

/// The current session sits first on a background band with a bold name;
/// others are plain text.
#[test]
fn current_session_has_band_and_bold_name() {
    let mut rail = sample_rail();
    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    let band = rail.palette.band.clone().unwrap();
    let lines = frame(&mut rail, 24, 30);
    assert!(strip_ansi(&lines[1]).contains("main"));
    assert!(lines[1].contains(&band), "current row banded");
    assert!(lines[1].contains(";1m"), "current name bold");
    let other = lines
        .iter()
        .position(|l| strip_ansi(l).contains("dotfiles"))
        .unwrap();
    assert!(!lines[other].contains(&band));
    assert!(!lines[other].contains(";1m"));
}

/// The keyboard cursor uses a stronger band than the current row and is
/// scrolled into view.
#[test]
fn cursor_band_is_rendered_and_revealed() {
    let items = (1..=12)
        .map(|pane| agent(pane, &format!("agent{pane:02}"), AttentionStatus::Working))
        .collect();
    let mut rail = rail_with(items);
    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    frame(&mut rail, 12, 30);
    rail.run_command(RailCommand::Prev);
    let lines = frame(&mut rail, 12, 30);
    let cursor = rail.palette.cursor.clone();
    assert_ne!(Some(cursor.clone()), rail.palette.band);
    let row = lines
        .iter()
        .position(|l| strip_ansi(l).contains("agent12"))
        .expect("last entry scrolled into view");
    assert!(lines[row].contains(&cursor));
    assert_eq!(lines.iter().filter(|l| l.contains(&cursor)).count(), 1);
    assert!(rail.agents_scroll > 0);
    assert!(
        !lines.iter().any(|l| l.contains("\u{1b}[7m")),
        "no reverse video"
    );
}

/// A section that overflows draws a thin scrollbar in its last column.
#[test]
fn scrollbar_only_on_overflow() {
    let items = (1..=20)
        .map(|pane| agent(pane, "pi", AttentionStatus::Idle))
        .collect();
    let mut rail = rail_with(items);
    let lines = plain(&frame(&mut rail, 24, 30));
    let (top, bottom) = rail.agents_area;
    assert!(
        (top + 1..bottom).all(|r| lines[r].ends_with('▕')),
        "{lines:#?}"
    );
    assert!((1..rail.sessions_area.1).all(|r| !lines[r].ends_with('▕')));

    rail.handle_event(Event::Mouse(Mouse::Hover(top as isize + 2, 3)), NOW);
    rail.handle_event(Event::Mouse(Mouse::ScrollDown(100)), NOW);
    assert_eq!(rail.agents_scroll, rail.agents_max_scroll, "clamped");
}

// ---------------------------------------------------------------- sessions

/// Sessions come from SessionUpdate, merged by name with attention data;
/// sessions without attention data show the unknown dot.
#[test]
fn sessions_merge_from_session_update() {
    let mut rail = rail_with(vec![in_session(
        "kilnworks",
        agent(1, "pi", AttentionStatus::Working),
    )]);
    rail.handle_event(
        Event::SessionUpdate(
            vec![
                session_info("zeta", false),
                session_info("main", true),
                session_info("kilnworks", false),
            ],
            vec![],
        ),
        NOW,
    );
    let rows = rail.session_rows();
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["main", "kilnworks", "zeta"]);
    assert!(rows[1].attention.is_some());
    assert!(rows[2].attention.is_none(), "zeta never answered");

    let lines = plain(&frame(&mut rail, 24, 30));
    let zeta = lines.iter().find(|l| l.contains("zeta")).unwrap();
    assert!(zeta.starts_with(" · zeta"), "{zeta}");
    let kiln = lines.iter().find(|l| l.contains("kilnworks")).unwrap();
    assert!(kiln.starts_with(" ◐ kilnworks"), "{kiln}");
    assert!(kiln.trim_end().ends_with("◆1"), "{kiln}");
}

/// The current session is known from SessionUpdate alone.
#[test]
fn session_update_alone_names_the_current_session() {
    let mut rail = Rail::default();
    rail.handle_event(
        Event::SessionUpdate(vec![session_info("solo", true)], vec![]),
        NOW,
    );
    assert_eq!(rail.current_session, "solo");
    assert!(rail.session_rows()[0].current);
}

/// Exited sessions are not listed in any layout.
#[test]
fn exited_sessions_are_not_listed() {
    let mut rail = sample_rail();
    assert_eq!(rail.session_targets(), ["main", "dotfiles", "kilnworks"]);
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(!lines
        .iter()
        .any(|l| l.contains("old-project") || l.contains("exited")));
    let lines = plain(&frame(&mut rail, 24, 6));
    assert!(!lines.iter().any(|l| l.contains('↺')));
}

// ----------------------------------------------------------------- palette

/// Without a ModeUpdate the rail uses the 16-colour palette; a theme
/// replaces it with theme-derived colours and visible bands.
#[test]
fn palette_falls_back_to_ansi_until_a_theme_arrives() {
    let mut rail = sample_rail();
    assert_eq!(rail.palette, Palette::ansi());
    let lines = frame(&mut rail, 24, 30);
    assert!(
        lines.iter().any(|l| l.contains(";91m")),
        "ANSI red for needs-you"
    );

    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    assert!(rail.palette.text.starts_with("38;2;"));
    assert!(rail.palette.band.as_deref().unwrap().starts_with("48;2;"));
    let lines = frame(&mut rail, 24, 30);
    assert!(!lines.iter().any(|l| l.contains(";91m")));
}

fn bg_rgb(param: &str) -> (u8, u8, u8) {
    let parts: Vec<u8> = param
        .trim_start_matches("48;2;")
        .split(';')
        .map(|p| p.parse().unwrap())
        .collect();
    (parts[0], parts[1], parts[2])
}

/// Bands blend from the theme background toward its foreground, so they are
/// lighter on dark themes, darker on light ones, and the cursor band is a
/// step stronger than the current-row band.
#[test]
fn bands_follow_dark_and_light_themes() {
    for (fg, bg) in [
        ((220, 220, 220), (20, 20, 30)),
        ((30, 30, 30), (250, 250, 245)),
    ] {
        let mut styling = Styling::default();
        styling.text_unselected.base = PaletteColor::Rgb(fg);
        styling.text_unselected.background = PaletteColor::Rgb(bg);
        let palette = Palette::from_styling(&styling);
        let band = bg_rgb(palette.band.as_deref().unwrap());
        let cursor = bg_rgb(&palette.cursor);
        let l_bg = luminance(rgb_of(PaletteColor::Rgb(bg)));
        let (l_band, l_cursor) = (luminance(band), luminance(cursor));
        assert!((l_band - l_bg).abs() >= 0.04, "band visible");
        assert!(
            (l_cursor - l_band).abs() >= 0.04,
            "cursor stronger than band"
        );
        if l_bg < 0.5 {
            assert!(l_bg < l_band && l_band < l_cursor);
        } else {
            assert!(l_bg > l_band && l_band > l_cursor);
        }
    }
}

/// Status colours configured for Zellij's attention badges win.
#[test]
fn badge_colors_override_status_colours() {
    let mut g = global(vec![]);
    g.badge_colors = vec![(AttentionStatus::Failed, [1, 2, 3])];
    let mut rail = Rail::default();
    rail.handle_event(Event::GlobalAttentionUpdate(g), NOW);
    assert_eq!(rail.palette.failed, "38;2;1;2;3");
    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    assert_eq!(
        rail.palette.failed, "38;2;1;2;3",
        "kept across theme changes"
    );
}

// ---------------------------------------------------- timers and redraws

fn armed(rail: &Rail) -> Vec<u32> {
    rail.pending
        .iter()
        .filter_map(|a| match a {
            HostAction::ArmTimer(ms) => Some(*ms),
            _ => None,
        })
        .collect()
}

/// A timer is armed only while something on screen changes with time: one
/// second for a visible working glyph, the next minute boundary for an age
/// label, nothing at all otherwise or while the tab is hidden.
#[test]
fn timers_are_scheduled_only_when_needed() {
    // Nothing time-based: an agent with no known start, not working.
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Done)]);
    frame(&mut rail, 24, 30);
    assert!(armed(&rail).is_empty(), "{:?}", rail.pending);

    // A working agent spins: the next whole second.
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Working)]);
    rail.now_ms = NOW + 250;
    frame(&mut rail, 24, 30);
    assert_eq!(armed(&rail), [750]);
    assert!(rail.animation.spinner);

    // The timer fires: the frame advances, so a redraw is due, and the next
    // frame's timer is armed exactly once.
    rail.pending.clear();
    assert!(rail.handle_event(Event::Timer(0.75), NOW + 1000));
    rail.now_ms = NOW + 1000;
    frame(&mut rail, 24, 30);
    assert_eq!(armed(&rail), [1000]);

    // Hidden tab: no timers at all.
    rail.pending.clear();
    rail.handle_event(Event::Visible(false), NOW + 1500);
    rail.handle_event(Event::Timer(1.0), NOW + 2000);
    assert!(armed(&rail).is_empty());
    assert!(
        rail.handle_event(Event::Visible(true), NOW + 2100),
        "shown: redraw"
    );

    // The agent stops working: once redrawn, no spinner timer.
    let mut idle = agent_attention(AttentionStatus::Idle, "pi");
    idle.since_ms = 0;
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![item(1, "Tab #1", "t1", idle)])),
        NOW + 3000,
    );
    rail.now_ms = NOW + 3000;
    frame(&mut rail, 24, 30);
    assert!(!rail.animation.spinner);
    // The spinner timer armed before the change still fires once; after it,
    // only the age label of the status change needs waking up for.
    rail.pending.clear();
    rail.handle_event(Event::Timer(0.9), NOW + 3000);
    assert_eq!(armed(&rail).len(), 1, "{:?}", rail.pending);
    assert!(
        armed(&rail)[0] >= 59_000,
        "minute granularity: {:?}",
        armed(&rail)
    );
}

/// update() reports a redraw only when the drawn content changes.
#[test]
fn no_op_events_do_not_redraw() {
    let items = vec![agent(1, "pi", AttentionStatus::Done)];
    let mut rail = rail_with(items.clone());
    let sessions = || vec![session_info("main", true), session_info("other", false)];
    rail.handle_event(Event::SessionUpdate(sessions(), vec![]), NOW);
    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    frame(&mut rail, 24, 30);

    assert!(!rail.handle_event(Event::GlobalAttentionUpdate(global(items.clone())), NOW));
    assert!(!rail.handle_event(Event::SessionUpdate(sessions(), vec![]), NOW));
    assert!(
        !rail.handle_event(
            Event::SessionUpdate(sessions(), vec![("gone".into(), Duration::from_secs(5))]),
            NOW
        ),
        "exited sessions are not shown"
    );
    assert!(
        !rail.handle_event(
            Event::SessionUpdate(sessions(), vec![("gone".into(), Duration::from_secs(9))]),
            NOW
        ),
        "only the exit age changed"
    );
    let mode = ModeInfo {
        mode: InputMode::Pane,
        ..ModeInfo::default()
    };
    assert!(
        !rail.handle_event(Event::ModeUpdate(mode), NOW),
        "same theme"
    );
    assert!(!rail.handle_event(Event::Mouse(Mouse::Hover(2, 2)), NOW));
    assert!(!rail.handle_event(Event::Timer(1.0), NOW));
    assert!(!rail.handle_event(Event::InputReceived, NOW));

    assert!(rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![agent(1, "pi", AttentionStatus::NeedsYou)])),
        NOW
    ));
    frame(&mut rail, 24, 30);
    assert!(rail.handle_event(
        Event::SessionUpdate(
            vec![session_info("main", true), session_info("new", false)],
            vec![]
        ),
        NOW
    ));
}

/// Apply `event` at `now` to a rail drawn at `rows` x `cols`, check that it
/// reports a redraw exactly when the next frame differs from the frame
/// before it, and return whether it did.
fn redraws(rail: &mut Rail, rows: usize, cols: usize, event: Event, now: u64) -> bool {
    let before = rail.frame(rows, cols, rail.now_ms);
    let redraw = rail.handle_event(event, now);
    let after = rail.frame(rows, cols, now);
    assert_eq!(
        redraw,
        before != after,
        "{rows}x{cols}: a redraw is reported exactly when the frame changes"
    );
    redraw
}

/// Agents whose message row is `text` for pane `changed` and "busy" for
/// the others, named agent1.. so they sort by pane.
fn working_with_messages(count: u32, changed: u32, text: &str) -> GlobalAttention {
    global(
        (1..=count)
            .map(|pane| {
                let message = if pane == changed { text } else { "busy" };
                let attention = attention(
                    AttentionStatus::Working,
                    Some(AttentionSource::ProgramStatus),
                    Some(&format!("agent{pane}")),
                    message,
                );
                item(pane, "Tab #1", "t", attention)
            })
            .collect(),
    )
}

/// A message is drawn only on an entry's second row, which only the full
/// layout has, and only when the entry fits whole: its change redraws
/// there and nowhere else.
#[test]
fn a_message_redraws_only_where_it_is_drawn() {
    for (rows, cols, visible) in [(5, 30, false), (12, 8, false), (24, 30, true)] {
        let mut rail = Rail::default();
        rail.handle_event(
            Event::GlobalAttentionUpdate(working_with_messages(3, 1, "reading")),
            NOW,
        );
        frame(&mut rail, rows, cols);
        let changed = Event::GlobalAttentionUpdate(working_with_messages(3, 1, "writing"));
        assert_eq!(
            redraws(&mut rail, rows, cols, changed, NOW),
            visible,
            "{rows}x{cols}"
        );
    }

    // Full layout: the fifth entry is collapsed to its first row and the
    // sixth is below the section, so neither message is drawn.
    let mut rail = Rail::default();
    rail.handle_event(
        Event::GlobalAttentionUpdate(working_with_messages(6, 0, "")),
        NOW,
    );
    frame(&mut rail, 24, 30);
    let on_screen: Vec<usize> = rail.shown_layout.iter().map(|(_, rows)| *rows).collect();
    assert_eq!(on_screen, [2, 2, 2, 2, 1, 2]);
    for (pane, visible) in [(5, false), (6, false), (4, true)] {
        let changed = Event::GlobalAttentionUpdate(working_with_messages(6, pane, "other"));
        assert_eq!(
            redraws(&mut rail, 24, 30, changed, NOW),
            visible,
            "pane {pane}"
        );
        rail.handle_event(
            Event::GlobalAttentionUpdate(working_with_messages(6, 0, "")),
            NOW,
        );
    }
}

/// The strip draws no ages, so an age label turning over redraws only the
/// layouts that show it.
#[test]
fn an_age_redraws_only_where_it_is_drawn() {
    let mut done = agent_attention(AttentionStatus::Done, "pi");
    done.since_ms = NOW - 30_000;
    for (rows, cols, visible) in [(12, 8, false), (5, 30, true), (24, 30, true)] {
        let mut rail = rail_with(vec![item(1, "Tab #1", "t", done.clone())]);
        frame(&mut rail, rows, cols);
        assert_eq!(
            redraws(&mut rail, rows, cols, Event::Timer(40.0), NOW + 40_000),
            visible,
            "{rows}x{cols}: now → 1m"
        );
    }
}

/// An entry scrolled out of view shows neither its age nor its spinner:
/// time passing redraws only once it is scrolled into view.
#[test]
fn entries_out_of_view_do_not_redraw_with_time() {
    let mut items: Vec<(String, AttentionItem)> = (1..=10)
        .map(|pane| {
            // Finished after the aged entry, so listed above it.
            let mut newer = agent(pane, &format!("a{pane:02}"), AttentionStatus::Done);
            newer.1.attention.since_ms = NOW;
            newer
        })
        .collect();
    let mut aged = agent_attention(AttentionStatus::Done, "zz");
    aged.since_ms = NOW - 30_000;
    items.push(item(11, "Tab #1", "t", aged));
    items.push(agent(12, "pi", AttentionStatus::Working));
    let mut rail = rail_with(items);
    frame(&mut rail, 24, 30);
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(!lines.iter().any(|l| l.contains("zz") || l.contains("pi")));

    for step in 1..=3 {
        assert!(
            !redraws(&mut rail, 24, 30, Event::Timer(1.0), NOW + step * 1000),
            "spinner frame {step}"
        );
    }
    assert!(!redraws(
        &mut rail,
        24,
        30,
        Event::Timer(40.0),
        NOW + 40_000
    ));

    rail.scroll_target = Section::Agents;
    assert!(redraws(
        &mut rail,
        24,
        30,
        Event::Mouse(Mouse::ScrollDown(10)),
        NOW + 40_000
    ));
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines.iter().any(|l| l.contains("zz") && l.contains("1m")));
    assert!(lines.iter().any(|l| l.contains("pi")));
    assert!(redraws(&mut rail, 24, 30, Event::Timer(1.0), NOW + 41_000));
    assert!(redraws(&mut rail, 24, 30, Event::Timer(80.0), NOW + 90_000));
}

/// The hover freeze pins each entry at the rows it was drawn at. The
/// one-row layouts draw every entry at one row whatever its pin, so the
/// freeze starting and ending changes nothing there; in the full layout a
/// pin on an entry collapsed to one row changes the scrollbar, and only
/// then is a redraw reported.
#[test]
fn hover_freeze_redraws_only_when_the_frame_changes() {
    let finished = |count: u32| {
        global(
            (1..=count)
                .map(|pane| {
                    let attention = attention(
                        AttentionStatus::Done,
                        Some(AttentionSource::ProgramStatus),
                        Some(&format!("agent{pane}")),
                        "finished the task",
                    );
                    item(pane, "Tab #1", "t", attention)
                })
                .collect(),
        )
    };
    let freeze_and_settle = |count: u32, rows: usize, cols: usize, scroll: usize| {
        let mut rail = Rail::default();
        rail.handle_event(Event::GlobalAttentionUpdate(finished(count)), NOW);
        rail.agents_scroll = scroll;
        frame(&mut rail, rows, cols);
        let over_agents = rail.agents_area.0 as isize + 1;
        let start = redraws(
            &mut rail,
            rows,
            cols,
            Event::Mouse(Mouse::Hover(over_agents, 3)),
            NOW,
        );
        assert!(rail.hover_frozen, "{rows}x{cols}");
        let end = redraws(&mut rail, rows, cols, Event::Timer(2.0), NOW + 2000);
        assert!(!rail.hover_frozen, "{rows}x{cols}");
        (start, end)
    };

    assert_eq!(freeze_and_settle(3, 5, 30, 0), (false, false), "compact");
    assert_eq!(freeze_and_settle(3, 12, 8, 0), (false, false), "strip");
    // Full: the fifth entry is collapsed. Pinned at one row, the list fits
    // and the scrollbar goes; scrolled by one, the thumb stays the same.
    assert_eq!(freeze_and_settle(5, 24, 30, 0), (true, true), "full");
    assert_eq!(
        freeze_and_settle(8, 24, 30, 1),
        (false, false),
        "full, scrolled"
    );
}

/// The age shown is the time since the displayed status last changed: the
/// reported start on first sight, then the moment a change is observed.
#[test]
fn elapsed_time_tracks_status_changes() {
    let mut working = agent_attention(AttentionStatus::Working, "pi");
    working.since_ms = NOW - 5 * 60_000;
    let mut rail = rail_with(vec![item(1, "Tab #1", "t", working.clone())]);
    assert_eq!(rail.entries()[0].since_ms, NOW - 5 * 60_000);

    // Progress reports refresh since_ms without changing status.
    working.since_ms = NOW - 1000;
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![item(1, "Tab #1", "t", working)])),
        NOW,
    );
    assert_eq!(
        rail.entries()[0].since_ms,
        NOW - 5 * 60_000,
        "same status keeps its start"
    );

    // A change without a reported start is stamped when observed.
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![agent(1, "pi", AttentionStatus::Done)])),
        NOW + 10_000,
    );
    assert_eq!(rail.entries()[0].since_ms, NOW + 10_000);
    assert_eq!(
        render::age_label(NOW + 10_000, NOW + 10_000 + 4 * 60_000 + 5),
        "4m"
    );
    assert_eq!(render::age_label(NOW, NOW + 3 * 3_600_000), "3h");
    assert_eq!(render::age_label(0, NOW), "");
    assert_eq!(
        render::next_label_change(NOW, NOW + 90_000),
        Some(NOW + 120_000)
    );
}

/// The working glyph animates with time.
#[test]
fn working_glyph_spins() {
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Working)]);
    let mut glyphs = Vec::new();
    for step in 0..4 {
        rail.now_ms = NOW + step * 1000;
        let lines = plain(&frame(&mut rail, 24, 30));
        let row = lines.iter().find(|l| l.contains("π pi")).unwrap().clone();
        glyphs.push(row.trim_end().chars().last().unwrap());
    }
    glyphs.sort();
    glyphs.dedup();
    assert_eq!(glyphs.len(), 4, "four distinct frames");
}

// ------------------------------------------------------------------- model

/// A completed pane keeps its remembered done state and stays listed; an
/// agent that stops reporting keeps its identity through the cache.
#[test]
fn completions_and_identities_survive_snapshots() {
    let mut rail = rail_with(vec![
        agent(1, "pi", AttentionStatus::Working),
        item(2, "Tab #1", "t2", remembered_done()),
    ]);
    let entries = rail.entries();
    assert_eq!(entries.len(), 2);
    let done = entries
        .iter()
        .find(|e| e.pane_id == PaneId::Terminal(2))
        .unwrap();
    assert_eq!(done.status, AttentionStatus::Done);
    assert!(!done.is_agent, "no invented identity for it");

    rail.set_global_attention(global(vec![
        item(1, "Tab #1", "t1", PaneAttention::default()),
        item(2, "Tab #1", "t2", remembered_done()),
    ]));
    let pi = rail
        .entries()
        .iter()
        .find(|e| e.pane_id == PaneId::Terminal(1))
        .expect("pane 1 still listed (agent via cache)");
    assert!(pi.is_agent);
    assert_eq!(pi.app.as_deref(), Some("pi"));

    rail.set_global_attention(global(vec![item(2, "Tab #1", "t2", remembered_done())]));
    assert!(!rail
        .entries()
        .iter()
        .any(|e| e.pane_id == PaneId::Terminal(1)));
}

/// Idle agents are missing from GlobalAttentionUpdate, so PaneUpdate must
/// supply the current pane inventory and its retained OSC program status.
#[test]
fn idle_agents_from_pane_updates_stay_visible() {
    let mut rail = rail_with(vec![]);
    rail.set_tabs(vec![TabInfo {
        position: 0,
        tab_id: 1,
        name: "Tab #1".to_string(),
        active: true,
        ..TabInfo::default()
    }]);
    let mut idle_agent = PaneAttention {
        source: Some(AttentionSource::ProgramStatus),
        ..PaneAttention::default()
    };
    idle_agent.detail.app = Some("pi".to_string());
    let pane = PaneInfo {
        id: 7,
        title: "terminal".to_string(),
        attention: idle_agent,
        is_focused: true,
        ..PaneInfo::default()
    };
    rail.set_panes(PaneManifest {
        panes: [(0, vec![pane])].into_iter().collect(),
    });

    let entries = rail.entries();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].is_agent);
    assert_eq!(entries[0].status, AttentionStatus::Idle);
    assert!(entries[0].focused, "focused pane in the active tab");

    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines.iter().any(|l| l.contains("π pi") && l.contains("#1")));

    rail.set_panes(PaneManifest::default());
    assert!(rail.entries().is_empty(), "closed panes leave the rail");
}

/// The agents count counts known agents; urgent non-agent panes join the
/// list without inflating it.
#[test]
fn agent_count_is_honest() {
    let rail = rail_with(vec![
        agent(1, "pi", AttentionStatus::Working),
        agent(2, "pi", AttentionStatus::Done),
        item(
            3,
            "Tab #1",
            "cargo build",
            attention(AttentionStatus::Failed, None, None, ""),
        ),
    ]);
    assert_eq!(rail.entries().len(), 3);
    assert_eq!(
        rail.entries()
            .iter()
            .filter(|e: &&Entry| e.is_agent)
            .count(),
        2
    );
}

/// A blocked agent that finished an earlier task shows its live state.
#[test]
fn live_state_wins_over_remembered_completion() {
    for live in [AttentionStatus::NeedsYou, AttentionStatus::Working] {
        let mut attention = agent_attention(live, "claude");
        attention.remembered = Some(RememberedStatus {
            status: AttentionStatus::Done,
            text: String::new(),
            since_ms: 1,
        });
        let rail = rail_with(vec![item(1, "Tab #1", "t1", attention)]);
        assert_eq!(rail.entries()[0].status, live);
    }
}

/// A remembered blocked record (a blocked subagent while the root task keeps
/// working) outranks the live working state.
#[test]
fn remembered_blocked_subagent_wins_over_working_root() {
    let mut attention = agent_attention(AttentionStatus::Working, "claude");
    attention.remembered = Some(RememberedStatus {
        status: AttentionStatus::NeedsYou,
        text: String::new(),
        since_ms: 1,
    });
    let rail = rail_with(vec![item(1, "Tab #1", "t1", attention)]);
    assert_eq!(rail.entries()[0].status, AttentionStatus::NeedsYou);
}

/// Messages describe the displayed status, never a stale live detail.
#[test]
fn message_follows_displayed_status() {
    let mut attention = agent_attention(AttentionStatus::Working, "claude");
    attention.detail.progress = Some(40);
    attention.remembered = Some(RememberedStatus {
        status: AttentionStatus::NeedsYou,
        text: "approve rm?".into(),
        since_ms: 1,
    });
    let rail = rail_with(vec![item(1, "Tab #1", "t1", attention)]);
    assert_eq!(render::entry_message(&rail.entries()[0]), "approve rm?");

    let mut working = agent_attention(AttentionStatus::Working, "claude");
    working.detail.progress = Some(40);
    let rail = rail_with(vec![item(1, "Tab #1", "t1", working)]);
    assert_eq!(render::entry_message(&rail.entries()[0]), "40%");
}

/// Externally supplied labels cannot inject control sequences or break the
/// fixed width.
#[test]
fn external_labels_are_sanitized_and_width_exact() {
    let mut rail = rail_with(vec![
        item(
            1,
            "tab\tname\r",
            "title\u{1b}[2J",
            attention(
                AttentionStatus::Working,
                Some(AttentionSource::ProgramStatus),
                Some("ev\u{1b}]0;x\u{7}il\nagent"),
                "line1\nline2\u{9b}31m",
            ),
        ),
        item(
            2,
            "日本語タブ",
            "🦀 crab",
            attention(AttentionStatus::Failed, None, None, ""),
        ),
    ]);
    rail.handle_event(
        Event::SessionUpdate(
            vec![
                session_info("main", true),
                session_info("se\nss\u{1b}[31m 漢字", false),
            ],
            vec![("ex\u{1b}[1mit".into(), Duration::from_secs(1))],
        ),
        NOW,
    );
    for (rows, cols) in [(39, 30), (39, 17), (6, 25), (4, 9)] {
        let out = rail.frame(rows, cols, NOW);
        let lines: Vec<String> = out.split('\n').map(str::to_string).collect();
        assert_exact(&lines, rows, cols);
        assert!(!out.contains('\t') && !out.contains('\r') && !out.contains('\u{7}'));
        assert!(!out.contains('\u{9b}'));
        for raw in ["\u{1b}[2J", "\u{1b}]0;", "\u{1b}[31m ", "\u{1b}[1mit"] {
            assert!(!out.contains(raw), "{rows}x{cols}: escape {raw:?} leaked");
        }
    }
    let plain = strip_ansi(&rail.frame(39, 48, NOW));
    assert!(plain.contains("line1 line231m"), "{plain}");
    assert!(plain.contains("se ss[31m 漢字"));
    assert!(rail.hits.iter().any(|(_, _, _, hit)| matches!(
        hit,
        Hit::Session { name } if name == "se\nss\u{1b}[31m 漢字"
    )));
}

/// Agents sharing an identity in one tab get pane tags that also tell
/// terminal and plugin panes apart.
#[test]
fn duplicate_identities_get_pane_tags() {
    let (session, terminal) = agent(3, "pi", AttentionStatus::Working);
    let mut plugin = terminal.clone();
    plugin.pane_id = PaneId::Plugin(3);
    let mut rail = rail_with(vec![(session.clone(), terminal), (session, plugin)]);
    let text = plain(&frame(&mut rail, 24, 40)).join("\n");
    assert!(text.contains("#1 p3"), "{text}");
    assert!(text.contains("#1 plugin 3"), "{text}");
}

// ---------------------------------------------- navigation and commands

const RAIL_URL: &str = "file:/plugins/agent-rail.wasm";

fn plugin_pane(id: u32, url: &str) -> PaneInfo {
    PaneInfo {
        id,
        is_plugin: true,
        plugin_url: Some(url.to_string()),
        ..PaneInfo::default()
    }
}

fn two_tabs(active_tab: usize) -> Vec<TabInfo> {
    (0..2)
        .map(|position| TabInfo {
            position,
            tab_id: position + 1,
            name: format!("Tab #{}", position + 1),
            active: position == active_tab,
            ..TabInfo::default()
        })
        .collect()
}

/// Two tabs; this rail instance is plugin pane 42 in tab `own_tab`, and
/// `others` are further plugin panes as (tab, pane).
fn rails_in_tabs(own_tab: usize, active_tab: usize, others: &[(usize, PaneInfo)]) -> Rail {
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Done)]);
    rail.own_plugin_id = Some(42);
    rail.set_tabs(two_tabs(active_tab));
    let mut tabs: Vec<Vec<PaneInfo>> = vec![vec![], vec![]];
    tabs[own_tab].push(plugin_pane(42, RAIL_URL));
    for (tab, pane) in others {
        tabs[*tab].push(pane.clone());
    }
    rail.set_panes(PaneManifest {
        panes: tabs.into_iter().enumerate().collect(),
    });
    rail
}

/// Two tabs, each with a rail; this instance (plugin pane 42) lives in tab
/// `own_tab`, the other rail is plugin pane 7.
fn rail_in_tab(own_tab: usize, active_tab: usize) -> Rail {
    rails_in_tabs(
        own_tab,
        active_tab,
        &[(1 - own_tab, plugin_pane(7, RAIL_URL))],
    )
}

/// Clicking a plugin pane in the current session focuses it as a plugin
/// pane; a foreign-session entry goes through the session-aware focus.
#[test]
fn activation_focuses_plugin_and_foreign_panes() {
    let mut plugin_item = agent(9, "pi", AttentionStatus::Done);
    plugin_item.1.pane_id = PaneId::Plugin(9);
    let mut rail = rail_with(vec![plugin_item]);
    let lines = plain(&frame(&mut rail, 24, 30));
    let row = lines.iter().position(|l| l.contains("π pi")).unwrap();
    rail.handle_event(Event::Mouse(Mouse::LeftClick(row as isize, 5)), NOW);
    assert_eq!(
        rail.pending,
        vec![
            HostAction::MarkSeen {
                session: "main".to_string(),
                pane_id: PaneId::Plugin(9)
            },
            HostAction::FocusPlugin(9),
        ]
    );

    let mut rail = rail_with(vec![in_session(
        "other",
        agent(3, "pi", AttentionStatus::Done),
    )]);
    rail.run_command(RailCommand::JumpUrgent);
    assert_eq!(
        rail.pending.last(),
        Some(&HostAction::FocusSessionPane {
            session: "other".to_string(),
            pane_id: PaneId::Terminal(3)
        })
    );
}

/// A keybind pipe reaches the rail in every tab; only the instance in the
/// active tab may act on it.
#[test]
fn only_the_active_tab_instance_handles_pipes() {
    assert!(rail_in_tab(1, 1).owns_command(RailCommand::Open));
    assert!(!rail_in_tab(0, 1).owns_command(RailCommand::Open));

    let mut unknown = rail_in_tab(1, 1);
    unknown.own_plugin_id = None;
    assert!(!unknown.owns_command(RailCommand::Open));

    let mut inactive = rail_in_tab(0, 1);
    inactive.handle_pipe("jump-urgent", NOW);
    assert!(inactive.pending.is_empty());

    let mut active = rail_in_tab(1, 1);
    frame(&mut active, 24, 30);
    assert!(!active.handle_pipe("unrelated", NOW));
    assert!(active.handle_pipe("jump-urgent", NOW), "cursor moved");
    assert_eq!(active.pending.last(), Some(&HostAction::FocusTerminal(1)));
}

/// Zellij stops sending TabUpdate and PaneUpdate to a rail once its tab is
/// hidden; the broadcast SessionUpdate still tells it which tab is active
/// and where the other rails are, so it leaves commands to the rail that
/// owns them.
#[test]
fn a_hidden_rail_follows_the_active_tab_from_session_updates() {
    let tabs = |active: usize| -> Vec<TabInfo> {
        (0..3)
            .map(|position| TabInfo {
                position,
                tab_id: position + 1,
                name: format!("Tab #{}", position + 1),
                active: position == active,
                ..TabInfo::default()
            })
            .collect()
    };
    let broadcast = |active: usize| {
        let mut main = session_info("main", true);
        main.tabs = tabs(active);
        main.panes = PaneManifest {
            panes: [
                (0, vec![plugin_pane(7, RAIL_URL)]),
                (1, vec![plugin_pane(42, RAIL_URL)]),
                (2, vec![]),
            ]
            .into_iter()
            .collect(),
        };
        Event::SessionUpdate(vec![main], vec![])
    };
    // Rail 42 was last shown in tab 2 (position 1), then hidden.
    let mut rail = rail_in_tab(1, 1);
    rail.handle_event(Event::Visible(false), NOW);
    assert!(rail.owns_command(RailCommand::Next), "stale: still active");

    // The user is in the third tab, which has no rail: rail 7 acts.
    rail.handle_event(broadcast(2), NOW);
    assert!(!rail.owns_command(RailCommand::JumpUrgent));
    assert!(!rail.owns_command(RailCommand::Next));

    // The user is in the first tab, whose rail acts.
    rail.handle_event(broadcast(0), NOW);
    assert!(!rail.owns_command(RailCommand::Next));
    rail.pending.clear();
    rail.handle_pipe("jump-urgent", NOW);
    assert!(rail.pending.is_empty(), "{:?}", rail.pending);

    // A session-list reply lists this session's plugins and comes from
    // disk; it does not move a hidden rail's idea of the active tab.
    let mut reply = session_info("main", true);
    reply.tabs = tabs(1);
    reply.plugins.insert(42, PluginInfo::default());
    rail.handle_event(Event::SessionUpdate(vec![reply], vec![]), NOW);
    assert!(!rail.owns_command(RailCommand::Next));
}

/// `zellij pipe` run with a stdin that is not a terminal delivers its
/// message and then the end of stdin under the same pipe id; the rail acts
/// once per invocation.
#[test]
fn a_cli_pipe_invocation_acts_once() {
    let mut rail = rail_in_tab(1, 1);
    frame(&mut rail, 24, 30);
    rail.handle_cli_pipe("jump-urgent", "pipe-1", NOW);
    assert_eq!(
        rail.pending,
        vec![
            HostAction::MarkSeen {
                session: "main".to_string(),
                pane_id: PaneId::Terminal(1)
            },
            HostAction::FocusTerminal(1),
        ]
    );
    rail.pending.clear();
    rail.handle_cli_pipe("jump-urgent", "pipe-1", NOW);
    assert!(
        rail.pending.is_empty(),
        "end of stdin of the same invocation"
    );
    rail.handle_cli_pipe("jump-urgent", "pipe-2", NOW);
    assert_eq!(rail.pending.last(), Some(&HostAction::FocusTerminal(1)));
}

/// Jump-urgent prefers needs-you, then failed, then done, across sessions.
#[test]
fn jump_urgent_picks_highest_attention() {
    let mut rail = rail_with(vec![
        agent(1, "a", AttentionStatus::Done),
        in_session("other", agent(2, "b", AttentionStatus::Failed)),
        agent(3, "c", AttentionStatus::Working),
    ]);
    let index = most_urgent(rail.entries()).unwrap();
    assert_eq!(rail.entries()[index].pane_id, PaneId::Terminal(2));
    rail.run_command(RailCommand::JumpUrgent);
    assert_eq!(
        rail.selected,
        Some(("other".to_string(), PaneId::Terminal(2)))
    );

    let quiet = rail_with(vec![agent(1, "a", AttentionStatus::Working)]);
    assert_eq!(most_urgent(quiet.entries()), None);
}

/// The cursor moves within bounds, follows its entry through re-sorting,
/// and lands on a neighbour when its entry disappears.
#[test]
fn cursor_follows_entry_identity() {
    let snapshot = |statuses: &[(u32, AttentionStatus)]| {
        global(
            statuses
                .iter()
                .map(|(pane, status)| item(*pane, "Tab #1", "t", agent_attention(*status, "pi")))
                .collect(),
        )
    };
    let key = |pane| Some(("main".to_string(), PaneId::Terminal(pane)));
    let mut rail = Rail::default();
    rail.set_global_attention(snapshot(&[
        (1, AttentionStatus::Working),
        (2, AttentionStatus::Working),
        (3, AttentionStatus::Working),
    ]));
    rail.run_command(RailCommand::Open);
    assert!(rail.pending.is_empty(), "open with no cursor is a no-op");
    rail.run_command(RailCommand::Prev);
    assert_eq!(rail.selected, key(3));
    rail.run_command(RailCommand::Next);
    assert_eq!(rail.selected_index, 2, "next clamps at the end");
    for _ in 0..3 {
        rail.run_command(RailCommand::Prev);
    }
    assert_eq!(rail.selected, key(1));
    rail.run_command(RailCommand::Next);
    assert_eq!(rail.selected, key(2));

    rail.set_global_attention(snapshot(&[
        (1, AttentionStatus::Working),
        (2, AttentionStatus::NeedsYou),
        (3, AttentionStatus::Working),
    ]));
    assert_eq!(rail.resolve_cursor(), Some(0));
    rail.run_command(RailCommand::Open);
    assert_eq!(rail.pending.last(), Some(&HostAction::FocusTerminal(2)));

    rail.set_global_attention(snapshot(&[
        (1, AttentionStatus::Working),
        (3, AttentionStatus::Working),
    ]));
    assert_eq!(rail.resolve_cursor(), Some(0));
    assert_eq!(rail.selected, key(1));

    rail.set_global_attention(snapshot(&[]));
    assert_eq!(rail.resolve_cursor(), None);
    assert_eq!(rail.selected, None);
}

#[test]
fn keys_and_pipe_names_map_to_commands() {
    let key = |bare| KeyWithModifier::new(bare);
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('j'))),
        Some(RailCommand::Next)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Down)),
        Some(RailCommand::Next)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('k'))),
        Some(RailCommand::Prev)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Up)),
        Some(RailCommand::Prev)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Enter)),
        Some(RailCommand::Open)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('u'))),
        Some(RailCommand::JumpUrgent)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('n'))),
        Some(RailCommand::NextUrgent)
    );
    assert_eq!(
        RailCommand::from_pipe_name("next-urgent"),
        Some(RailCommand::NextUrgent)
    );
    assert_eq!(RailCommand::from_key(&key(BareKey::Char('x'))), None);
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('j')).with_ctrl_modifier()),
        None
    );
    assert_eq!(
        RailCommand::from_pipe_name("jump-urgent"),
        Some(RailCommand::JumpUrgent)
    );
    assert_eq!(
        RailCommand::from_pipe_name("rail-next"),
        Some(RailCommand::Next)
    );
    assert_eq!(
        RailCommand::from_pipe_name("rail-prev"),
        Some(RailCommand::Prev)
    );
    assert_eq!(
        RailCommand::from_pipe_name("rail-open"),
        Some(RailCommand::Open)
    );
    assert_eq!(RailCommand::from_pipe_name("rail"), None);
}

/// Within a status the latest change comes first, whatever the names; a
/// finished agent that turns idle by being seen keeps its place in time.
/// A hidden rail arrives at the same order.
#[test]
fn equal_status_rows_sort_by_latest_change() {
    use AttentionStatus::{Done, Idle, NeedsYou, Working};
    for hidden in [false, true] {
        let mut rail = Rail::default();
        rail.handle_event(Event::Visible(!hidden), NOW);
        let steps = [
            [Working, Working, Working],
            [Working, Done, Working],
            [Working, Done, Done],
            [NeedsYou, Done, Done],
            [Done, Done, Done],
            // Seen in an order unlike the one they finished in.
            [Done, Done, Idle],
            [Idle, Done, Idle],
            [Idle, Idle, Idle],
        ];
        for (at, statuses) in (0..).step_by(1000).zip(steps) {
            let items = (1..)
                .zip(["a", "b", "c"])
                .zip(statuses)
                .map(|((pane, app), status)| agent(pane, app, status))
                .collect();
            rail.handle_event(Event::GlobalAttentionUpdate(global(items)), NOW + at);
        }
        rail.handle_event(Event::Visible(true), NOW + 8000);
        let order: Vec<PaneId> = rail.entries().iter().map(|e| e.pane_id).collect();
        assert_eq!(order, [1, 3, 2].map(PaneId::Terminal), "hidden: {hidden}");
        assert_eq!(
            entry_of(&rail, "main", 2).unwrap().since_ms,
            NOW + 7000,
            "the age still counts from the status shown"
        );
    }
}

/// Rows of equal status and time sort deterministically by session, tab
/// and pane.
#[test]
fn equal_rows_sort_deterministically() {
    let rows = |order: &[u32]| {
        let items = order
            .iter()
            .map(|pane| {
                let session = if *pane % 2 == 0 { "b" } else { "a" };
                let mut it = in_session(session, agent(*pane, "pi", AttentionStatus::Working));
                it.1.pane_title = "t".into();
                it.1.tab_id = (*pane as usize) % 3;
                it
            })
            .collect();
        rail_with(items)
            .entries()
            .iter()
            .map(|e| (e.session.clone(), e.pane_id))
            .collect::<Vec<_>>()
    };
    let forward = rows(&[1, 2, 3, 4, 5, 6]);
    assert_eq!(forward, rows(&[6, 5, 4, 3, 2, 1]));
    assert_eq!(forward, rows(&[3, 1, 6, 2, 5, 4]));
    let expected: Vec<(String, PaneId)> =
        [("a", 3), ("a", 1), ("a", 5), ("b", 6), ("b", 4), ("b", 2)]
            .into_iter()
            .map(|(s, p)| (s.to_string(), PaneId::Terminal(p)))
            .collect();
    assert_eq!(forward, expected);
}

/// While the pointer moves over the agents section, a status change does
/// not reorder rows, so a click lands on the entry drawn there. The order
/// is released once the pointer has been still for the freeze period, or
/// leaves the section.
#[test]
fn hovering_agents_section_freezes_row_order() {
    let snapshot = |second: AttentionStatus| {
        global(vec![
            agent(1, "alpha", AttentionStatus::Working),
            agent(2, "beta", second),
        ])
    };
    let mut rail = Rail::default();
    rail.handle_event(
        Event::GlobalAttentionUpdate(snapshot(AttentionStatus::Working)),
        NOW,
    );
    let lines = plain(&frame(&mut rail, 24, 30));
    let alpha_row = lines.iter().position(|l| l.contains("alpha")).unwrap() as isize;
    rail.pending.clear();

    rail.handle_event(Event::Mouse(Mouse::Hover(alpha_row, 5)), NOW);
    assert!(rail.hover_frozen);
    assert!(
        !armed(&rail).is_empty() || rail.animation.spinner,
        "a wake-up is pending"
    );

    rail.handle_event(
        Event::GlobalAttentionUpdate(snapshot(AttentionStatus::NeedsYou)),
        NOW + 100,
    );
    frame(&mut rail, 24, 30);
    rail.handle_event(Event::Mouse(Mouse::LeftClick(alpha_row, 5)), NOW + 200);
    assert_eq!(rail.pending.last(), Some(&HostAction::FocusTerminal(1)));

    // Motion extends the freeze; an early timer keeps it.
    rail.handle_event(Event::Mouse(Mouse::Hover(alpha_row, 6)), NOW + 1000);
    rail.handle_event(Event::Timer(1.5), NOW + 1500);
    assert!(rail.hover_frozen);
    assert!(
        rail.handle_event(Event::Timer(1.0), NOW + 2500),
        "unfrozen: reorder"
    );
    assert!(!rail.hover_frozen);
    assert_eq!(rail.entries()[0].pane_id, PaneId::Terminal(2));

    // Leaving the section releases it immediately.
    frame(&mut rail, 24, 30);
    rail.handle_event(Event::Mouse(Mouse::Hover(alpha_row, 5)), NOW + 3000);
    rail.handle_event(Event::Mouse(Mouse::Hover(0, 5)), NOW + 3100);
    assert!(!rail.hover_frozen);
}

#[test]
fn reveal_scroll_keeps_entry_visible() {
    let rows = [2, 2, 2, 2, 2];
    assert_eq!(reveal_scroll(0, 1, &rows, 4), 0);
    assert_eq!(reveal_scroll(0, 4, &rows, 4), 3);
    assert_eq!(reveal_scroll(3, 1, &rows, 4), 1);
    assert_eq!(reveal_scroll(2, 9, &rows, 4), 2);
}

/// Granting permissions takes the rail out of focus cycling unless the
/// configuration keeps it selectable; denying explains how to recover.
#[test]
fn permissions_drive_selectability_and_denied_message() {
    let mut rail = Rail::default();
    rail.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Granted),
        NOW,
    );
    assert_eq!(
        rail.pending,
        vec![
            HostAction::SetSelectable(false),
            HostAction::RefreshSessionList
        ]
    );

    let mut selectable = Rail::default();
    selectable.selectable = true;
    selectable.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Granted),
        NOW,
    );
    assert_eq!(selectable.pending, vec![HostAction::RefreshSessionList]);

    let mut denied = rail_with(vec![]);
    assert!(denied.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Denied),
        NOW
    ));
    let lines = frame(&mut denied, 20, 30);
    assert_exact(&lines, 20, 30);
    let text = plain(&lines).join(" ");
    assert!(text.contains("permissions denied") && text.contains("reload"));
    assert!(denied.hits.is_empty());
}

/// The Agents header sits at a fixed row whatever the number of sessions,
/// and the `sessions_percent` setting moves it.
#[test]
fn agents_section_is_anchored_at_a_fixed_row() {
    let agents_row = |rail: &mut Rail| {
        plain(&frame(rail, 40, 30))
            .iter()
            .position(|l| l.trim_start().starts_with("Agents"))
            .expect("agents header rendered")
    };
    let mut rail = sample_rail();
    let with_all = agents_row(&mut rail);
    rail.sessions.truncate(1);
    rail.live_sessions.truncate(1);
    assert_eq!(agents_row(&mut rail), with_all);

    rail.sessions_percent = Some(30);
    assert!(agents_row(&mut rail) < with_all);
}

// ------------------------------------------------------------ small layouts

/// Twelve working agents, `agent01`..`agent12` on panes 1..12, themed so
/// the cursor band is a distinct escape sequence.
fn twelve_agents() -> Rail {
    let items = (1..=12)
        .map(|pane| agent(pane, &format!("agent{pane:02}"), AttentionStatus::Working))
        .collect();
    let mut rail = rail_with(items);
    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    rail
}

/// What clicking `row` focuses, if anything.
fn focused_target(rail: &mut Rail, row: usize) -> Option<HostAction> {
    rail.pending.clear();
    rail.handle_event(Event::Mouse(Mouse::LeftClick(row as isize, 1)), rail.now_ms);
    rail.pending
        .iter()
        .find(|a| {
            matches!(
                a,
                HostAction::FocusTerminal(_)
                    | HostAction::FocusPlugin(_)
                    | HostAction::FocusSessionPane { .. }
            )
        })
        .cloned()
}

/// In the one-row-per-agent layout the keyboard cursor is scrolled into
/// view and drawn, so `rail-open` opens a row the user can see.
#[test]
fn compact_layout_reveals_and_draws_the_cursor() {
    let mut rail = twelve_agents();
    let cursor = rail.palette.cursor.clone();
    frame(&mut rail, 5, 30);
    for _ in 0..8 {
        rail.run_command(RailCommand::Next);
    }
    let lines = frame(&mut rail, 5, 30);
    assert_exact(&lines, 5, 30);
    let row = lines
        .iter()
        .position(|l| strip_ansi(l).contains("agent08"))
        .expect("cursor entry scrolled into view");
    assert!(
        lines[row].contains(&cursor),
        "{:?}",
        strip_ansi(&lines[row])
    );
    assert_eq!(lines.iter().filter(|l| l.contains(&cursor)).count(), 1);
    rail.run_command(RailCommand::Open);
    assert_eq!(rail.pending.last(), Some(&HostAction::FocusTerminal(8)));
    assert_eq!(
        focused_target(&mut rail, row),
        Some(HostAction::FocusTerminal(8))
    );
}

/// The glyph strip draws the cursor band and the focused pane's band, and
/// scrolls the cursor into view.
#[test]
fn strip_layout_reveals_and_draws_the_cursor_and_focus() {
    let mut rail = twelve_agents();
    rail.set_tabs(vec![TabInfo {
        position: 0,
        tab_id: 1,
        name: "Tab #1".to_string(),
        active: true,
        ..TabInfo::default()
    }]);
    rail.set_panes(PaneManifest {
        panes: [(
            0,
            vec![PaneInfo {
                id: 1,
                is_focused: true,
                ..PaneInfo::default()
            }],
        )]
        .into_iter()
        .collect(),
    });
    let cursor = rail.palette.cursor.clone();
    let band = rail.palette.band.clone().unwrap();
    let lines = frame(&mut rail, 12, 6);
    let first_agent = rail.agents_area.0;
    assert!(lines[first_agent].contains(&band), "focused pane banded");

    for _ in 0..11 {
        rail.run_command(RailCommand::Next);
    }
    let lines = frame(&mut rail, 12, 6);
    assert_exact(&lines, 12, 6);
    let rows: Vec<usize> = (0..lines.len())
        .filter(|r| lines[*r].contains(&cursor))
        .collect();
    assert_eq!(rows.len(), 1, "one cursor row on screen");
    assert!(rail.agents_scroll > 0);
    rail.run_command(RailCommand::Open);
    assert_eq!(rail.pending.last(), Some(&HostAction::FocusTerminal(11)));
    assert_eq!(
        focused_target(&mut rail, rows[0]),
        Some(HostAction::FocusTerminal(11))
    );
}

/// The strip scrolls its sessions; clicking one switches to it.
#[test]
fn strip_layout_scrolls_sessions() {
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Working)]);
    let mut live = vec![session_info("main", true)];
    live.extend((1..=8).map(|n| session_info(&format!("s{n}"), false)));
    rail.handle_event(Event::SessionUpdate(live, vec![]), NOW);
    let lines = plain(&frame(&mut rail, 12, 6));
    assert_eq!(rail.sessions_area, (0, 4));
    assert_eq!(rail.sessions_max_scroll, 9 - 4);
    assert!(lines[0].starts_with(" 1"));

    rail.handle_event(Event::Mouse(Mouse::Hover(1, 1)), NOW);
    assert!(rail.handle_event(Event::Mouse(Mouse::ScrollDown(100)), NOW));
    assert_eq!(rail.sessions_scroll, 5);
    let lines = plain(&frame(&mut rail, 12, 6));
    assert_eq!(lines[3].trim_end(), " 9·");
    rail.handle_event(Event::Mouse(Mouse::LeftClick(3, 1)), NOW);
    assert_eq!(
        rail.pending.last(),
        Some(&HostAction::SwitchSession("s8".into()))
    );
}

/// Every layout sets both scroll limits for its own size, so an offset left
/// over from a larger layout is dropped and the wheel cannot change it
/// with nothing to scroll.
#[test]
fn every_layout_sets_valid_scroll_limits() {
    let make = || {
        let items = (1..=20)
            .map(|pane| agent(pane, "pi", AttentionStatus::Idle))
            .collect();
        let mut rail = rail_with(items);
        let sessions = (0..20)
            .map(|n| session_info(&format!("s{n:02}"), false))
            .chain([session_info("main", true)])
            .collect();
        rail.handle_event(Event::SessionUpdate(sessions, vec![]), NOW);
        frame(&mut rail, 24, 30);
        rail.handle_event(Event::Mouse(Mouse::Hover(2, 3)), NOW);
        rail.handle_event(Event::Mouse(Mouse::ScrollDown(100)), NOW);
        let agents = rail.agents_area.0 as isize + 2;
        rail.handle_event(Event::Mouse(Mouse::Hover(agents, 3)), NOW);
        rail.handle_event(Event::Mouse(Mouse::ScrollDown(100)), NOW);
        assert!(rail.sessions_scroll > 0 && rail.agents_scroll > 0);
        rail
    };

    // Compact: no sessions section; 20 agents still scroll.
    let mut rail = make();
    frame(&mut rail, 5, 30);
    assert_eq!((rail.sessions_max_scroll, rail.sessions_scroll), (0, 0));
    assert_eq!(rail.agents_max_scroll, 15);

    // Strip, too short for sessions.
    let mut rail = make();
    frame(&mut rail, 2, 6);
    assert_eq!((rail.sessions_max_scroll, rail.sessions_scroll), (0, 0));
    assert_eq!(rail.agents_max_scroll, 18);

    // Permission denied: nothing scrolls, and the wheel changes nothing.
    let mut rail = make();
    rail.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Denied),
        NOW,
    );
    frame(&mut rail, 20, 30);
    assert_eq!((rail.sessions_max_scroll, rail.sessions_scroll), (0, 0));
    assert_eq!((rail.agents_max_scroll, rail.agents_scroll), (0, 0));
    for target in [2, 15] {
        rail.handle_event(Event::Mouse(Mouse::Hover(target, 3)), NOW);
        assert!(!rail.handle_event(Event::Mouse(Mouse::ScrollDown(3)), NOW));
    }
}

// ------------------------------------------------------------------- muting

fn muted(mut attention: PaneAttention) -> PaneAttention {
    attention.muted = Some(MuteScope::Pane);
    attention
}

/// A muted agent stays listed as idle with a mute mark, sorts with idle
/// entries and is never the most urgent, even with a remembered urgent
/// status; a muted non-agent pane is not listed.
#[test]
fn muted_panes_are_never_urgent() {
    let mut blocked = muted(agent_attention(AttentionStatus::NeedsYou, "claude"));
    blocked.remembered = Some(RememberedStatus {
        status: AttentionStatus::Done,
        text: "finished".into(),
        since_ms: 1,
    });
    let mut quiet = muted(agent_attention(AttentionStatus::Idle, "codex"));
    quiet.remembered = Some(RememberedStatus {
        status: AttentionStatus::Failed,
        text: String::new(),
        since_ms: 1,
    });
    let failed = muted(attention(AttentionStatus::Failed, None, None, ""));
    let mut rail = rail_with(vec![
        item(1, "Tab #1", "claude", blocked),
        agent(2, "pi", AttentionStatus::Working),
        item(3, "Tab #1", "cargo test", failed),
        item(4, "Tab #1", "codex", quiet),
    ]);

    let panes: Vec<PaneId> = rail.entries().iter().map(|e| e.pane_id).collect();
    assert_eq!(panes[0], PaneId::Terminal(2), "working sorts above muted");
    assert!(
        !panes.contains(&PaneId::Terminal(3)),
        "muted non-agent hidden"
    );
    for pane in [1, 4] {
        let entry = rail
            .entries()
            .iter()
            .find(|e| e.pane_id == PaneId::Terminal(pane))
            .expect("muted agent listed");
        assert_eq!(entry.status, AttentionStatus::Idle);
        assert_eq!(render::entry_message(entry), "");
    }
    assert_eq!(most_urgent(rail.entries()), None);
    rail.run_command(RailCommand::JumpUrgent);
    assert!(rail.pending.is_empty());

    let lines = plain(&frame(&mut rail, 24, 30));
    let claude = lines.iter().find(|l| l.contains("✻ claude")).unwrap();
    assert!(claude.trim_end().ends_with('⊘'), "{claude}");
    assert!(!lines.iter().any(|l| l.contains('●') || l.contains('×')));
    let strip = plain(&frame(&mut rail, 12, 6));
    assert!(strip.iter().any(|l| l.starts_with(" ✻⊘")), "{strip:?}");

    // The same holds for a muted pane known only from PaneUpdate.
    let mut rail = rail_with(vec![]);
    rail.set_panes(PaneManifest {
        panes: [(
            0,
            vec![PaneInfo {
                id: 9,
                attention: muted(attention(AttentionStatus::Failed, None, None, "")),
                ..PaneInfo::default()
            }],
        )]
        .into_iter()
        .collect(),
    });
    assert!(rail.entries().is_empty());
}

/// With Zellij's attention tracking off, an empty agents list says so
/// instead of suggesting no agent is running.
#[test]
fn attention_disabled_is_shown_when_the_list_is_empty() {
    let g = GlobalAttention {
        attention_disabled: true,
        ..global(vec![])
    };
    let mut rail = Rail::default();
    rail.handle_event(Event::GlobalAttentionUpdate(g), NOW);
    assert!(rail.attention_disabled);
    let text = plain(&frame(&mut rail, 24, 30)).join("\n");
    assert!(text.contains("attention disabled"), "{text}");
    assert!(!text.contains("no agents"));
    let text = plain(&frame(&mut rail, 5, 30)).join("\n");
    assert!(text.contains("attention disabled"), "{text}");

    assert!(rail.handle_event(Event::GlobalAttentionUpdate(global(vec![])), NOW));
    let text = plain(&frame(&mut rail, 24, 30)).join("\n");
    assert!(text.contains("no agents reporting"));
}

// ----------------------------------------------------------- hover freeze

/// While the hover freeze holds, an entry above the pointer that gains a
/// hint row keeps its height and a vanished entry leaves a blank,
/// unclickable slot, so the row under the pointer keeps its target. When
/// the freeze ends the list is laid out normally again.
#[test]
fn hover_freeze_keeps_row_geometry() {
    let snapshot = |alpha: AttentionStatus, with_beta: bool| {
        let mut items = vec![
            agent(1, "alpha", alpha),
            agent(3, "gamma", AttentionStatus::Working),
        ];
        if with_beta {
            items.push(agent(2, "beta", AttentionStatus::Working));
        }
        global(items)
    };
    let mut rail = Rail::default();
    rail.handle_event(
        Event::GlobalAttentionUpdate(snapshot(AttentionStatus::Working, true)),
        NOW,
    );
    let lines = plain(&frame(&mut rail, 24, 30));
    let row_of = |lines: &[String], name: &str| lines.iter().position(|l| l.contains(name));
    let alpha = row_of(&lines, "alpha").unwrap();
    let beta = row_of(&lines, "beta").unwrap();
    let gamma = row_of(&lines, "gamma").unwrap();
    assert_eq!((beta, gamma), (alpha + 1, alpha + 2));

    assert!(
        !rail.handle_event(Event::Mouse(Mouse::Hover(gamma as isize, 5)), NOW),
        "starting the freeze changes nothing on screen"
    );
    rail.handle_event(
        Event::GlobalAttentionUpdate(snapshot(AttentionStatus::NeedsYou, true)),
        NOW + 100,
    );
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines[gamma].contains("gamma"), "{lines:#?}");
    assert!(lines[beta].contains("beta"));
    assert_eq!(
        focused_target(&mut rail, gamma),
        Some(HostAction::FocusTerminal(3))
    );

    rail.handle_event(
        Event::GlobalAttentionUpdate(snapshot(AttentionStatus::NeedsYou, false)),
        NOW + 200,
    );
    let lines = plain(&frame(&mut rail, 24, 30));
    assert_eq!(lines[beta].trim(), "", "vanished entry leaves a blank");
    assert_eq!(
        focused_target(&mut rail, beta),
        None,
        "blank is not clickable"
    );
    assert!(lines[gamma].contains("gamma"));
    assert_eq!(
        focused_target(&mut rail, gamma),
        Some(HostAction::FocusTerminal(3))
    );

    assert!(rail.handle_event(Event::Timer(1.5), NOW + 2000));
    assert!(!rail.hover_frozen);
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines[alpha].contains("alpha"));
    assert_eq!(lines[alpha + 1].trim(), "needs you", "hint row back");
    assert!(lines[alpha + 2].contains("gamma"));
}

/// The frozen geometry is what was on screen: an entry collapsed to its
/// first row stays collapsed, and an entry above the scroll offset that
/// vanishes keeps its slot so the offset still points at the same rows.
#[test]
fn hover_freeze_geometry_follows_collapse_and_scroll() {
    let working = |pane: u32, progress: Option<u8>| {
        let mut attention = agent_attention(AttentionStatus::Working, &format!("agent{pane}"));
        attention.detail.progress = progress;
        item(pane, "Tab #1", "t", attention)
    };
    let snapshot = |first: bool, fifth_progress: Option<u8>| {
        let items = (1..=8)
            .filter(|pane| first || *pane != 1)
            .map(|pane| working(pane, if pane == 5 { fifth_progress } else { Some(40) }))
            .collect();
        global(items)
    };
    let mut rail = Rail::default();
    rail.handle_event(Event::GlobalAttentionUpdate(snapshot(true, Some(40))), NOW);
    rail.agents_scroll = 1;
    let lines = plain(&frame(&mut rail, 24, 30));
    let heights: Vec<usize> = rail.shown_layout.iter().map(|(_, rows)| *rows).collect();
    assert_eq!(heights, [2, 2, 2, 2, 2, 1, 2, 2], "sixth entry collapsed");
    let row_of = |lines: &[String], name: &str| lines.iter().position(|l| l.contains(name));
    let fifth = row_of(&lines, "agent5").unwrap();
    let sixth = row_of(&lines, "agent6").unwrap();
    assert_eq!(sixth, fifth + 2);

    rail.handle_event(Event::Mouse(Mouse::Hover(sixth as isize, 5)), NOW);
    rail.handle_event(
        Event::GlobalAttentionUpdate(snapshot(false, None)),
        NOW + 100,
    );
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines[fifth].contains("agent5"), "{lines:#?}");
    assert!(lines[sixth].contains("agent6"), "{lines:#?}");
    assert!(!lines[sixth + 1].contains("40%"), "still collapsed");
    assert_eq!(
        focused_target(&mut rail, fifth + 1),
        Some(HostAction::FocusTerminal(5)),
        "the row the fifth entry lost still belongs to it"
    );
    assert_eq!(
        focused_target(&mut rail, sixth),
        Some(HostAction::FocusTerminal(6))
    );
}

// ----------------------------------------------------------- configuration

fn config(pairs: &[(&str, &str)]) -> Config {
    Config::parse(
        &pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

/// Known keys are parsed, out-of-range percentages clamped, unknown keys
/// ignored, and invalid values reported.
#[test]
fn configuration_is_parsed_and_checked() {
    assert_eq!(
        config(&[
            ("selectable", " TRUE "),
            ("sessions_percent", "95"),
            ("cwd", "/home"),
        ]),
        Config {
            selectable: true,
            sessions_percent: Some(80),
            preview: false,
            errors: vec![],
        }
    );
    assert_eq!(
        config(&[("sessions_percent", "-5")]).sessions_percent,
        Some(20)
    );
    assert_eq!(
        config(&[("sessions_percent", "40")]).sessions_percent,
        Some(40)
    );
    assert_eq!(config(&[("selectable", "false")]), Config::default());

    let bad = config(&[("selectable", "yes"), ("sessions_percent", "lots")]);
    assert!(!bad.selectable);
    assert_eq!(bad.sessions_percent, None);
    assert_eq!(bad.errors.len(), 2);
    assert!(bad.errors[0].contains("selectable"));
    assert!(bad.errors[1].contains("sessions_percent"));
    assert_eq!(config(&[("sessions_percent", "NaN")]).errors.len(), 1);
}

/// An invalid configuration value is reported inside the rail in every
/// layout: in place of the footer hint, and on the last row of panes too
/// short for a footer.
#[test]
fn configuration_errors_are_shown_in_every_layout() {
    let mut rail = sample_rail();
    rail.configure(config(&[("sessions_percent", "lots")]));
    let needs = format!(";{}m", rail.palette.needs);
    for (rows, cols) in [(24, 30), (10, 30), (5, 30), (12, 6), (2, 30)] {
        let lines = frame(&mut rail, rows, cols);
        assert_exact(&lines, rows, cols);
        let last = lines.last().unwrap();
        assert!(
            last.contains(&needs),
            "{rows}x{cols}: {:?}",
            strip_ansi(last)
        );
        let text = strip_ansi(last);
        assert!(
            text.trim_start().starts_with("bad"),
            "{rows}x{cols}: {text:?}"
        );
    }
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines[23].contains("sessions_percent"));
    assert!(!lines.iter().any(|l| l.contains("click to jump")));

    let mut fine = sample_rail();
    fine.configure(config(&[("selectable", "true"), ("unknown", "x")]));
    let lines = plain(&frame(&mut fine, 10, 30));
    assert!(!lines.iter().any(|l| l.contains("bad")));
}

// ------------------------------------------------------------ pane fixtures

/// A terminal pane with one program-status record per entry of `records`,
/// naming that app. The rail reads only a record's presence and app name,
/// never its state, so the state is left unset.
fn terminal_pane(id: u32, attention: PaneAttention, records: &[Option<&str>]) -> PaneInfo {
    let mut pane = PaneInfo {
        id,
        title: format!("t{id}"),
        attention,
        ..PaneInfo::default()
    };
    for app in records {
        pane.program_status.push(Default::default());
        if let Some(record) = pane.program_status.last_mut() {
            record.app = app.map(str::to_string);
        }
    }
    pane
}

/// The current session's inventory: one active tab holding `panes`.
fn inventory(rail: &mut Rail, panes: Vec<PaneInfo>, now: u64) {
    rail.handle_event(
        Event::TabUpdate(vec![TabInfo {
            position: 0,
            tab_id: 1,
            name: "Tab #1".to_string(),
            active: true,
            ..TabInfo::default()
        }]),
        now,
    );
    rail.handle_event(
        Event::PaneUpdate(PaneManifest {
            panes: [(0, panes)].into_iter().collect(),
        }),
        now,
    );
}

/// The attention of an agent that reported `state=idle` after working:
/// nothing names the app any more, only the remembered status remains.
fn idle_after_report() -> PaneAttention {
    PaneAttention {
        remembered: Some(RememberedStatus {
            status: AttentionStatus::Idle,
            text: "idle".into(),
            since_ms: NOW,
        }),
        ..PaneAttention::default()
    }
}

fn entry_of(rail: &Rail, session: &str, pane: u32) -> Option<Entry> {
    rail.entries()
        .iter()
        .find(|e| e.session == session && e.pane_id == PaneId::Terminal(pane))
        .cloned()
}

// ------------------------------------------------------------ session rename

/// Zellij renames a session with PaneUpdate, TabUpdate, then SessionUpdate
/// under the new name, and an attention snapshot under the old name can
/// still follow for seconds. The pane inventory, the cursor, the elapsed
/// times and the keybind owner survive, and the lagging snapshot neither
/// duplicates entries nor brings back a row for the old name.
#[test]
fn renaming_the_session_keeps_its_state() {
    let mut working = agent_attention(AttentionStatus::Working, "pi");
    working.since_ms = NOW - 5 * 60_000;
    let panes = || {
        vec![
            terminal_pane(1, idle_after_report(), &[Some("claude")]),
            terminal_pane(2, working.clone(), &[Some("pi")]),
            plugin_pane(42, RAIL_URL),
        ]
    };
    let mut rail = rail_with(vec![item(2, "Tab #1", "t2", working.clone())]);
    rail.own_plugin_id = Some(42);
    let sessions = |current: &str| vec![session_info(current, true), session_info("other", false)];
    rail.handle_event(Event::SessionUpdate(sessions("main"), vec![]), NOW);
    inventory(&mut rail, panes(), NOW);
    rail.run_command(RailCommand::Next);
    assert_eq!(
        rail.selected,
        Some(("main".to_string(), PaneId::Terminal(2)))
    );
    frame(&mut rail, 24, 30);

    let check = |rail: &mut Rail, when: &str| {
        assert_eq!(rail.current_session, "renamed", "{when}");
        let keys: Vec<(String, PaneId)> = rail
            .entries()
            .iter()
            .map(|e| (e.session.clone(), e.pane_id))
            .collect();
        assert_eq!(
            keys,
            [
                ("renamed".to_string(), PaneId::Terminal(2)),
                ("renamed".to_string(), PaneId::Terminal(1)),
            ],
            "{when}"
        );
        assert_eq!(rail.entries()[1].app.as_deref(), Some("claude"), "{when}");
        assert_eq!(rail.entries()[0].since_ms, NOW - 5 * 60_000, "{when}");
        let rows = rail.session_rows();
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["renamed", "other"], "{when}");
        assert!(rows[0].current && rows[0].attention.is_some(), "{when}");
        assert!(rail.owns_command(RailCommand::Open), "{when}");
        assert_eq!(
            rail.selected,
            Some(("renamed".to_string(), PaneId::Terminal(2))),
            "{when}"
        );
        let text = plain(&frame(rail, 24, 30)).join("\n");
        assert!(text.contains("renamed") && !text.contains("main"), "{when}");
    };

    // The draft name typed in rename mode is not the session's name.
    let mode = ModeInfo {
        session_name: Some("renam".to_string()),
        ..ModeInfo::default()
    };
    rail.handle_event(Event::ModeUpdate(mode), NOW + 1000);
    assert_eq!(rail.current_session, "main");

    inventory(&mut rail, panes(), NOW + 1000);
    rail.handle_event(
        Event::SessionUpdate(sessions("renamed"), vec![]),
        NOW + 1000,
    );
    check(&mut rail, "after SessionUpdate");

    let stale = global_in("main", vec![item(2, "Tab #1", "t2", working.clone())]);
    rail.handle_event(Event::GlobalAttentionUpdate(stale), NOW + 3000);
    check(&mut rail, "after the lagging snapshot");

    // The snapshot can also see this session as a peer under its new name.
    let doubled = global_in(
        "main",
        vec![
            item(2, "Tab #1", "t2", working.clone()),
            in_session("renamed", item(2, "Tab #1", "t2", working.clone())),
        ],
    );
    rail.handle_event(Event::GlobalAttentionUpdate(doubled), NOW + 4000);
    check(&mut rail, "after a snapshot listing this session twice");

    let fresh = global_in(
        "renamed",
        vec![in_session("renamed", item(2, "Tab #1", "t2", working))],
    );
    rail.handle_event(Event::GlobalAttentionUpdate(fresh), NOW + 5000);
    check(&mut rail, "after the fresh snapshot");
}

/// Until a SessionUpdate names the session, the attention snapshot's name
/// is used, and a rename seen there re-keys state the same way.
#[test]
fn attention_snapshot_names_the_session_until_session_update_does() {
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Working)]);
    rail.run_command(RailCommand::Next);
    rail.handle_event(
        Event::GlobalAttentionUpdate(global_in(
            "b",
            vec![in_session("b", agent(1, "pi", AttentionStatus::Working))],
        )),
        NOW,
    );
    assert_eq!(rail.current_session, "b");
    assert_eq!(rail.selected, Some(("b".to_string(), PaneId::Terminal(1))));
    assert_eq!(rail.entries().len(), 1);

    rail.handle_event(
        Event::SessionUpdate(vec![session_info("c", true)], vec![]),
        NOW,
    );
    rail.handle_event(
        Event::GlobalAttentionUpdate(global_in(
            "b",
            vec![in_session("b", agent(1, "pi", AttentionStatus::Working))],
        )),
        NOW,
    );
    assert_eq!(rail.current_session, "c", "SessionUpdate is the authority");
}

/// A session-list read can return this session's entry from disk under the
/// name it had before a rename. That name is not listed as another session
/// unless a session by that name answers the attention query.
#[test]
fn a_stale_session_list_entry_does_not_bring_back_the_old_name() {
    let mut rail = rail_with(vec![]);
    rail.handle_event(
        Event::SessionUpdate(vec![session_info("main", true)], vec![]),
        NOW,
    );
    rail.handle_event(
        Event::SessionUpdate(vec![session_info("renamed", true)], vec![]),
        NOW,
    );
    let names = |rail: &Rail| {
        rail.session_rows()
            .into_iter()
            .map(|r| r.name)
            .collect::<Vec<_>>()
    };
    let stale_reply = || {
        Event::SessionUpdate(
            vec![session_info("main", false), session_info("other", false)],
            vec![],
        )
    };
    rail.handle_event(stale_reply(), NOW);
    assert_eq!(names(&rail), ["renamed", "other"]);

    // A new session later takes the old name.
    let mut g = global_in("renamed", vec![]);
    g.sessions.push(GlobalSessionAttention {
        name: "main".into(),
        is_current: false,
        attention: SessionAttention::default(),
    });
    rail.handle_event(Event::GlobalAttentionUpdate(g), NOW);
    rail.handle_event(stale_reply(), NOW);
    assert_eq!(names(&rail), ["renamed", "main", "other"]);
}

// ---------------------------------------------------------- agent identity

/// An agent that reports idle keeps its program-status record, so it stays
/// listed under its name although its attention no longer names it.
#[test]
fn an_idle_agent_stays_listed_by_its_record() {
    let mut rail = rail_with(vec![agent(1, "claude", AttentionStatus::Working)]);
    inventory(
        &mut rail,
        vec![terminal_pane(
            1,
            agent_attention(AttentionStatus::Working, "claude"),
            &[Some("claude")],
        )],
        NOW,
    );
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![item(1, "Tab #1", "t1", idle_after_report())])),
        NOW,
    );
    inventory(
        &mut rail,
        vec![terminal_pane(1, idle_after_report(), &[Some("claude")])],
        NOW,
    );
    let entry = entry_of(&rail, "main", 1).expect("idle agent listed");
    assert!(entry.is_agent);
    assert_eq!(entry.app.as_deref(), Some("claude"));
    assert_eq!(entry.status, AttentionStatus::Idle);
}

/// Clearing the status, or the agent exiting without a final record, drops
/// the pane's records: the shell left behind is not an agent. It is listed
/// again only while urgent, and then as a plain pane.
#[test]
fn a_cleared_or_exited_agent_leaves_the_list() {
    for case in ["clear", "exit"] {
        let mut rail = rail_with(vec![agent(1, "claude", AttentionStatus::Working)]);
        inventory(
            &mut rail,
            vec![terminal_pane(
                1,
                agent_attention(AttentionStatus::Working, "claude"),
                &[Some("claude")],
            )],
            NOW,
        );
        assert!(entry_of(&rail, "main", 1).is_some(), "{case}");

        // Neither leaves a remembered status, so the snapshot drops the pane.
        rail.handle_event(Event::GlobalAttentionUpdate(global(vec![])), NOW);
        inventory(
            &mut rail,
            vec![terminal_pane(1, PaneAttention::default(), &[])],
            NOW,
        );
        assert!(entry_of(&rail, "main", 1).is_none(), "{case}: not listed");

        let failed = attention(AttentionStatus::Failed, None, None, "");
        rail.handle_event(
            Event::GlobalAttentionUpdate(global(vec![item(1, "Tab #1", "t1", failed.clone())])),
            NOW,
        );
        inventory(&mut rail, vec![terminal_pane(1, failed, &[])], NOW);
        let entry = entry_of(&rail, "main", 1).expect("urgent pane listed");
        assert!(!entry.is_agent, "{case}: a failed command is not the agent");
        assert_eq!(entry.app, None, "{case}");
    }
}

/// An agent that exits after a final done report keeps that record, so it
/// stays listed as that agent, also once its done status has been seen.
#[test]
fn an_agent_with_a_final_record_stays_listed() {
    let mut rail = rail_with(vec![]);
    let done = agent_attention(AttentionStatus::Done, "codex");
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![item(1, "Tab #1", "t1", done.clone())])),
        NOW,
    );
    inventory(
        &mut rail,
        vec![terminal_pane(1, done, &[Some("codex")])],
        NOW,
    );
    let entry = entry_of(&rail, "main", 1).unwrap();
    assert_eq!(
        (entry.app.as_deref(), entry.status),
        (Some("codex"), AttentionStatus::Done)
    );

    rail.handle_event(Event::GlobalAttentionUpdate(global(vec![])), NOW);
    inventory(
        &mut rail,
        vec![terminal_pane(1, PaneAttention::default(), &[Some("codex")])],
        NOW,
    );
    let entry = entry_of(&rail, "main", 1).expect("still listed");
    assert_eq!(
        (entry.app.as_deref(), entry.status),
        (Some("codex"), AttentionStatus::Idle)
    );
}

/// Panes the inventory does not describe keep their cached identity: an
/// agent of another session going idle, and a current-session agent no
/// PaneUpdate has listed yet. A record without an app name keeps the
/// cached name rather than a generic one.
#[test]
fn the_cache_names_agents_the_inventory_cannot() {
    let mut rail = rail_with(vec![
        in_session("other", agent(5, "pi", AttentionStatus::Working)),
        agent(1, "claude", AttentionStatus::Working),
    ]);
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![
            in_session("other", item(5, "Tab #1", "t5", idle_after_report())),
            item(1, "Tab #1", "t1", idle_after_report()),
        ])),
        NOW,
    );
    let foreign = entry_of(&rail, "other", 5).expect("foreign idle agent listed");
    assert_eq!(foreign.app.as_deref(), Some("pi"));
    let local = entry_of(&rail, "main", 1).expect("local idle agent listed");
    assert_eq!(local.app.as_deref(), Some("claude"));

    inventory(
        &mut rail,
        vec![terminal_pane(1, idle_after_report(), &[None])],
        NOW,
    );
    let local = entry_of(&rail, "main", 1).unwrap();
    assert_eq!(local.app.as_deref(), Some("claude"));
    assert_eq!(
        entry_of(&rail, "other", 5).unwrap().app.as_deref(),
        Some("pi")
    );
}

/// A rail started after an agent of another session was seen still names it,
/// from the names an earlier rail saved. A pane that never reported a status
/// does not get a saved name.
#[test]
fn a_new_rail_names_agents_from_saved_names() {
    let mut first = rail_with(vec![in_session(
        "other",
        agent(5, "pi", AttentionStatus::Working),
    )]);
    let saved = first.take_new_names().expect("a new name");
    assert_eq!(first.take_new_names(), None, "saved once");

    let mut second = Rail::default();
    second.known_names = saved;
    second.known_names.insert(
        ("other".to_string(), PaneId::Terminal(6)),
        "claude".to_string(),
    );
    let failed = attention(AttentionStatus::Failed, None, None, "");
    second.handle_event(
        Event::GlobalAttentionUpdate(global(vec![
            in_session("other", item(5, "Tab #1", "t5", idle_after_report())),
            in_session("other", item(6, "Tab #1", "t6", failed)),
        ])),
        NOW,
    );
    let named = entry_of(&second, "other", 5).expect("listed");
    assert_eq!(named.app.as_deref(), Some("pi"));
    assert_eq!(entry_of(&second, "other", 6).unwrap().app, None);
    assert_eq!(second.take_new_names(), None, "nothing new to save");
}

/// Nothing is saved under an empty session name.
#[test]
fn names_wait_for_the_session_name() {
    let mut rail = Rail::default();
    inventory(
        &mut rail,
        vec![terminal_pane(1, idle_after_report(), &[Some("claude")])],
        NOW,
    );
    assert_eq!(rail.take_new_names(), None);
    rail.handle_event(
        Event::SessionUpdate(vec![session_info("main", true)], vec![]),
        NOW,
    );
    let names = rail.take_new_names().expect("saved once named");
    assert!(names.keys().all(|(session, _)| session == "main"));
}

/// Saved names survive the file format; old and damaged lines are dropped.
#[test]
fn saved_names_round_trip() {
    let key = |session: &str, pane_id| (session.to_string(), pane_id);
    let names = BTreeMap::from([
        (
            key("my session", PaneId::Terminal(5)),
            (NOW, "pi".to_string()),
        ),
        (key("b", PaneId::Plugin(2)), (NOW, "claude".to_string())),
    ]);
    let text = format_names(&names);
    assert_eq!(parse_names(&text, NOW + 1000), names);
    assert!(parse_names(&text, NOW + 31 * 86_400_000).is_empty());
    assert_eq!(parse_names(&format!("junk\n1\t2\n{text}"), NOW), names);
    let bad = BTreeMap::from([(key("a\tb", PaneId::Terminal(1)), (NOW, "x".to_string()))]);
    assert_eq!(format_names(&bad), "");
}

#[test]
fn closing_moves_to_a_session_in_the_fresh_list() {
    let mut other = session_info("other", false);
    other.connected_clients = 2;
    let list = Ok(SessionListSnapshot {
        live_sessions: vec![session_info("main", true), other],
        resurrectable_sessions: vec![],
    });
    assert_eq!(attached_clients("other", &list), 2);
    assert_eq!(attached_clients("gone", &list), 0);
    let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    assert_eq!(
        ready_session(&names(&["starting", "other"]), &list).as_deref(),
        Some("other")
    );
    assert_eq!(ready_session(&names(&["starting"]), &list), None);
    assert_eq!(attached_clients("other", &Err("no".to_string())), 0);
}

/// An idle agent of another session, whose attention no longer names its
/// app, with no reported start of its own.
fn foreign_idle(session: &str, pane: u32) -> (String, AttentionItem) {
    let mut idle = idle_after_report();
    if let Some(remembered) = &mut idle.remembered {
        remembered.since_ms = 0;
    }
    in_session(session, item(pane, "Tab #1", &format!("t{pane}"), idle))
}

/// Another session's rename shows in the attention snapshot as its name
/// replaced by a new one. Its idle agents keep their app names and ages
/// under the new name. Two names changing at once is not taken for a
/// rename, so nothing is carried over.
#[test]
fn another_session_renamed_keeps_its_agents() {
    let mut rail = rail_with(vec![
        in_session("other", agent(5, "pi", AttentionStatus::Working)),
        in_session("third", agent(6, "codex", AttentionStatus::Working)),
    ]);
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![
            foreign_idle("other", 5),
            foreign_idle("third", 6),
        ])),
        NOW + 1000,
    );
    let before = entry_of(&rail, "other", 5).expect("idle agent listed");
    assert_eq!(before.app.as_deref(), Some("pi"));
    assert_eq!(before.since_ms, NOW + 1000, "went idle when observed");
    rail.run_command(RailCommand::Next);
    rail.run_command(RailCommand::Next);
    assert_eq!(
        rail.selected,
        Some(("other".to_string(), PaneId::Terminal(5)))
    );

    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![
            foreign_idle("renamed", 5),
            foreign_idle("third", 6),
        ])),
        NOW + 60_000,
    );
    let after = entry_of(&rail, "renamed", 5).expect("listed under the new name");
    assert_eq!(after.app.as_deref(), Some("pi"));
    assert_eq!(after.since_ms, NOW + 1000, "its age carries over");
    assert!(entry_of(&rail, "other", 5).is_none());
    assert_eq!(
        rail.selected,
        Some(("renamed".to_string(), PaneId::Terminal(5))),
        "the cursor follows it"
    );
    assert_eq!(
        entry_of(&rail, "third", 6).unwrap().app.as_deref(),
        Some("codex")
    );

    // Both peers change name in one snapshot: which is which is unknown.
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![
            foreign_idle("fourth", 5),
            foreign_idle("fifth", 6),
        ])),
        NOW + 70_000,
    );
    assert!(
        entry_of(&rail, "fourth", 5).is_none(),
        "no identity carried"
    );
    assert!(entry_of(&rail, "fifth", 6).is_none(), "no identity carried");
}

// ------------------------------------------------------------ session list

fn session_list_reads(rail: &Rail) -> usize {
    rail.pending
        .iter()
        .filter(|a| **a == HostAction::RefreshSessionList)
        .count()
}

fn sessions_snapshot(names: &[&str]) -> GlobalAttention {
    let mut g = global(vec![]);
    for name in names {
        g.sessions.push(GlobalSessionAttention {
            name: name.to_string(),
            is_current: false,
            attention: SessionAttention::default(),
        });
    }
    g
}

/// The session list is read on pushed triggers only — permissions granted,
/// the tab shown, the set of sessions changing — at most once per interval;
/// a burst of triggers costs one read.
#[test]
fn session_list_is_read_on_triggers_at_a_bounded_rate() {
    let mut rail = Rail::default();
    rail.handle_event(Event::GlobalAttentionUpdate(sessions_snapshot(&[])), NOW);
    assert_eq!(session_list_reads(&rail), 0, "not before permissions");

    rail.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Granted),
        NOW,
    );
    rail.handle_event(Event::Visible(true), NOW + 10);
    rail.handle_event(
        Event::GlobalAttentionUpdate(sessions_snapshot(&[])),
        NOW + 20,
    );
    assert_eq!(
        session_list_reads(&rail),
        1,
        "the load burst costs one read"
    );

    // Sessions changing soon after: one read when the interval ends.
    rail.pending.clear();
    rail.handle_event(
        Event::GlobalAttentionUpdate(sessions_snapshot(&["b"])),
        NOW + 500,
    );
    rail.handle_event(
        Event::GlobalAttentionUpdate(sessions_snapshot(&["b", "c"])),
        NOW + 600,
    );
    assert_eq!(session_list_reads(&rail), 0);
    assert!(
        armed(&rail).contains(&((SESSION_LIST_INTERVAL_MS - 500) as u32)),
        "{:?}",
        rail.pending
    );
    rail.handle_event(Event::Timer(2.5), NOW + SESSION_LIST_INTERVAL_MS);
    assert_eq!(session_list_reads(&rail), 1);
    rail.pending.clear();
    rail.handle_event(Event::Timer(1.0), NOW + 2 * SESSION_LIST_INTERVAL_MS);
    assert_eq!(session_list_reads(&rail), 0, "nothing more is due");

    // Hidden: the change waits until the tab is shown.
    rail.handle_event(Event::Visible(false), NOW + 10_000);
    rail.handle_event(
        Event::GlobalAttentionUpdate(sessions_snapshot(&["b"])),
        NOW + 10_100,
    );
    rail.handle_event(Event::Timer(1.0), NOW + 20_000);
    assert_eq!(session_list_reads(&rail), 0, "a hidden rail does not read");
    rail.handle_event(Event::Visible(true), NOW + 30_000);
    assert_eq!(session_list_reads(&rail), 1);

    // An unchanged set of sessions is no trigger.
    rail.pending.clear();
    rail.handle_event(
        Event::GlobalAttentionUpdate(sessions_snapshot(&["b"])),
        NOW + 40_000,
    );
    assert_eq!(session_list_reads(&rail), 0);
}

/// After switching to a session, the list is read once that
/// session has had time to start.
#[test]
fn session_list_is_read_after_a_switch() {
    let mut rail = rail_with(vec![]);
    rail.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Granted),
        NOW - 60_000,
    );
    rail.handle_event(
        Event::SessionUpdate(
            vec![session_info("main", true), session_info("old", false)],
            vec![],
        ),
        NOW,
    );
    let lines = plain(&frame(&mut rail, 24, 30));
    let old = lines.iter().position(|l| l.contains("· old")).unwrap();
    rail.pending.clear();
    rail.handle_event(Event::Mouse(Mouse::LeftClick(old as isize, 3)), NOW);
    assert_eq!(rail.pending[0], HostAction::SwitchSession("old".into()));
    assert_eq!(session_list_reads(&rail), 0, "not before it has started");
    rail.handle_event(Event::Timer(3.0), NOW + SESSION_LIST_INTERVAL_MS);
    assert_eq!(session_list_reads(&rail), 1);
}

// ----------------------------------------------------- command ownership

/// Without a rail in the active tab, the lowest-id rail of the session acts
/// on jump commands but not on cursor commands; with rails in the active
/// tab, the lowest-id one there acts on everything. Other plugins do not
/// count as rails.
#[test]
fn jump_commands_reach_a_tab_without_a_rail() {
    let other_rail = |id| plugin_pane(id, RAIL_URL);
    let rail = rails_in_tabs(0, 1, &[(0, other_rail(50))]);
    assert!(rail.owns_command(RailCommand::JumpUrgent));
    assert!(rail.owns_command(RailCommand::NextUrgent));
    for cursor in [RailCommand::Next, RailCommand::Prev, RailCommand::Open] {
        assert!(!rail.owns_command(cursor));
    }
    assert!(!rails_in_tabs(0, 1, &[(0, other_rail(7))]).owns_command(RailCommand::JumpUrgent));

    let crowded = rails_in_tabs(
        1,
        1,
        &[(1, other_rail(50)), (1, plugin_pane(3, "zellij:tab-bar"))],
    );
    assert!(crowded.owns_command(RailCommand::Open));
    assert!(!rails_in_tabs(1, 1, &[(1, other_rail(9))]).owns_command(RailCommand::JumpUrgent));

    // A hidden rail acting on its own brings its list up to date first.
    let mut hidden = rails_in_tabs(0, 1, &[]);
    hidden.handle_event(Event::Visible(false), NOW);
    hidden.handle_event(
        Event::GlobalAttentionUpdate(global(vec![agent(3, "pi", AttentionStatus::NeedsYou)])),
        NOW,
    );
    hidden.pending.clear();
    assert!(!hidden.handle_pipe("rail-open", NOW));
    assert!(hidden.pending.is_empty());
    assert!(!hidden.handle_pipe("jump-urgent", NOW), "hidden: no redraw");
    assert_eq!(hidden.pending.last(), Some(&HostAction::FocusTerminal(3)));
}

// ------------------------------------------------------------ next-urgent

/// `next-urgent` visits the urgent entries in list order, wrapping around,
/// starting after the cursor or else after the focused pane, and skips the
/// focused pane while another urgent entry exists.
#[test]
fn next_urgent_cycles_through_urgent_entries() {
    let items = || {
        vec![
            agent(1, "a", AttentionStatus::Done),
            in_session("other", agent(2, "b", AttentionStatus::Failed)),
            agent(3, "c", AttentionStatus::Working),
            agent(4, "d", AttentionStatus::NeedsYou),
        ]
    };
    let mut rail = rail_with(items());
    let order: Vec<PaneId> = rail.entries().iter().map(|e| e.pane_id).collect();
    assert_eq!(
        order,
        [4, 2, 1, 3].map(PaneId::Terminal),
        "needs-you, failed, done, working"
    );
    let mut visited = Vec::new();
    for _ in 0..4 {
        rail.run_command(RailCommand::NextUrgent);
        visited.push(rail.selected.clone().unwrap().1);
    }
    assert_eq!(visited, [4, 2, 1, 4].map(PaneId::Terminal));
    assert_eq!(
        rail.pending
            .iter()
            .filter(|a| matches!(a, HostAction::FocusSessionPane { .. }))
            .count(),
        1
    );

    // No cursor: start after the focused pane, which is never the target
    // while another urgent entry exists.
    let focus_on = |rail: &mut Rail, pane: u32| {
        let panes = items()
            .into_iter()
            .filter(|(session, _)| session == "main")
            .map(|(_, it)| {
                let id = match it.pane_id {
                    PaneId::Terminal(id) | PaneId::Plugin(id) => id,
                };
                PaneInfo {
                    is_focused: id == pane,
                    ..terminal_pane(id, it.attention, &[])
                }
            })
            .collect();
        inventory(rail, panes, NOW);
    };
    let mut rail = rail_with(items());
    focus_on(&mut rail, 4);
    assert_eq!(
        next_urgent(rail.entries(), None),
        Some(1),
        "focused skipped"
    );
    assert_eq!(next_urgent(rail.entries(), Some(2)), Some(1), "wraps");
    rail.run_command(RailCommand::NextUrgent);
    assert_eq!(rail.selected.clone().unwrap().1, PaneId::Terminal(2));
    rail.selected_index = 2;
    rail.selected = Some(("main".to_string(), PaneId::Terminal(1)));
    rail.run_command(RailCommand::NextUrgent);
    assert_eq!(
        rail.selected.clone().unwrap().1,
        PaneId::Terminal(2),
        "wrapped past the focused pane"
    );

    // The focused pane is the target only when it is the sole urgent one.
    let mut rail = rail_with(vec![
        agent(3, "c", AttentionStatus::Working),
        agent(4, "d", AttentionStatus::NeedsYou),
    ]);
    inventory(
        &mut rail,
        vec![PaneInfo {
            is_focused: true,
            ..terminal_pane(4, agent_attention(AttentionStatus::NeedsYou, "d"), &[])
        }],
        NOW,
    );
    rail.run_command(RailCommand::NextUrgent);
    assert_eq!(rail.pending.last(), Some(&HostAction::FocusTerminal(4)));

    let mut quiet = rail_with(vec![agent(1, "a", AttentionStatus::Working)]);
    quiet.run_command(RailCommand::NextUrgent);
    assert!(quiet.pending.is_empty(), "nothing urgent: no-op");
}

// ------------------------------------------------------------ hidden rails

/// A hidden rail keeps ingesting events but neither redraws nor rebuilds
/// its list until shown; a status that changed meanwhile is aged from the
/// change: Zellij's start when it belongs to the change, else the moment
/// the event arrived.
#[test]
fn a_hidden_rail_defers_its_list_but_ages_changes_correctly() {
    let mut working = agent_attention(AttentionStatus::Working, "pi");
    working.since_ms = NOW - 5 * 60_000;
    let snapshot = |second: PaneAttention| {
        global(vec![
            item(1, "Tab #1", "t1", working.clone()),
            item(2, "Tab #1", "t2", second),
        ])
    };
    let mut rail = Rail::default();
    rail.handle_event(Event::GlobalAttentionUpdate(snapshot(working.clone())), NOW);
    frame(&mut rail, 24, 30);

    assert!(!rail.handle_event(Event::Visible(false), NOW + 1000));
    let mut done = agent_attention(AttentionStatus::Done, "pi");
    done.since_ms = NOW - 60 * 60_000; // older than the working status: not this change
    let mut blocked = agent_attention(AttentionStatus::NeedsYou, "pi");
    blocked.since_ms = NOW + 30_000;
    let changed = global(vec![
        item(1, "Tab #1", "t1", done),
        item(2, "Tab #1", "t2", blocked),
    ]);
    assert!(
        !rail.handle_event(Event::GlobalAttentionUpdate(changed), NOW + 60_000),
        "hidden: no redraw"
    );
    assert!(
        rail.entries()
            .iter()
            .all(|e| e.status == AttentionStatus::Working),
        "the list is rebuilt only when needed"
    );

    let shown = NOW + 10 * 60_000;
    assert!(rail.handle_event(Event::Visible(true), shown));
    assert_eq!(entry_of(&rail, "main", 1).unwrap().since_ms, NOW + 60_000);
    assert_eq!(entry_of(&rail, "main", 2).unwrap().since_ms, NOW + 30_000);
    rail.now_ms = shown;
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(
        lines.iter().any(|l| l.trim_end().ends_with("9m ✓")),
        "{lines:#?}"
    );
}

// ----------------------------------------------------------- pointer leave

/// Zellij reports the pointer leaving the pane as a hover outside it. That
/// ends the hover freeze and leaves the wheel's target alone.
#[test]
fn pointer_leaving_the_pane_ends_the_hover() {
    let mut rail = twelve_agents();
    frame(&mut rail, 5, 30);
    for leave in [Mouse::Hover(0, 65535), Mouse::Hover(-1, 0)] {
        rail.handle_event(Event::Mouse(Mouse::Hover(1, 3)), NOW);
        assert!(rail.hover_frozen);
        rail.handle_event(Event::Mouse(leave), NOW + 100);
        assert!(!rail.hover_frozen, "{leave:?}");
    }

    frame(&mut rail, 24, 30);
    let agents = rail.agents_area.0 as isize + 2;
    rail.handle_event(Event::Mouse(Mouse::Hover(agents, 3)), NOW);
    assert_eq!(rail.scroll_target, Section::Agents);
    for leave in [
        Mouse::Hover(0, 65535),
        Mouse::Hover(-1, 0),
        Mouse::Hover(30, 3),
    ] {
        rail.handle_event(Event::Mouse(leave), NOW);
        assert_eq!(rail.scroll_target, Section::Agents, "{leave:?}");
    }
    rail.handle_event(Event::Mouse(Mouse::Hover(1, 3)), NOW);
    assert_eq!(rail.scroll_target, Section::Sessions);
}

// -------------------------------------------------------- session cursor

fn key(bare: BareKey) -> KeyWithModifier {
    KeyWithModifier::new(bare)
}

fn press(rail: &mut Rail, bare: BareKey, now: u64) -> bool {
    rail.handle_event(Event::Key(key(bare)), now)
}

/// The new keys and pipe names map to their commands; deleting a session
/// has a key but no pipe name.
#[test]
fn section_and_agent_action_keys_and_pipes_map_to_commands() {
    let cases = [
        (BareKey::Tab, RailCommand::Section),
        (BareKey::Char('s'), RailCommand::Seen),
        (BareKey::Char('S'), RailCommand::SeenAll),
        (BareKey::Char('m'), RailCommand::Mute),
        (BareKey::Char('w'), RailCommand::Watch),
        (BareKey::Char('d'), RailCommand::Delete),
    ];
    for (bare, command) in cases {
        assert_eq!(RailCommand::from_key(&key(bare)), Some(command), "{bare:?}");
    }
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('S')).with_shift_modifier()),
        Some(RailCommand::SeenAll)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('s')).with_shift_modifier()),
        Some(RailCommand::SeenAll)
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('j')).with_shift_modifier()),
        None
    );
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('s')).with_ctrl_modifier()),
        None
    );
    for (name, command) in [
        ("rail-section", RailCommand::Section),
        ("rail-seen", RailCommand::Seen),
        ("rail-seen-all", RailCommand::SeenAll),
        ("rail-mute", RailCommand::Mute),
        ("rail-watch", RailCommand::Watch),
    ] {
        assert_eq!(RailCommand::from_pipe_name(name), Some(command), "{name}");
    }
    for name in ["rail-delete", "delete", "d"] {
        assert_eq!(RailCommand::from_pipe_name(name), None, "{name}");
    }
}

/// Only `rail-seen-all` needs no cursor, so only it reaches a tab without a
/// rail; the cursor commands stay with the active tab's rail.
#[test]
fn only_seen_all_reaches_a_tab_without_a_rail() {
    let mut rail = rails_in_tabs(0, 1, &[]);
    assert!(rail.owns_command(RailCommand::SeenAll));
    for cursor in [
        RailCommand::Section,
        RailCommand::Seen,
        RailCommand::Mute,
        RailCommand::Watch,
        RailCommand::Delete,
    ] {
        assert!(!rail.owns_command(cursor), "{cursor:?}");
    }
    rail.pending.clear();
    for name in ["rail-seen", "rail-mute", "rail-watch", "rail-section"] {
        rail.handle_pipe(name, NOW);
    }
    assert!(rail.pending.is_empty(), "{:?}", rail.pending);
    assert_eq!(rail.cursor_section, Section::Agents);
    rail.handle_pipe("rail-seen-all", NOW);
    assert_eq!(rail.pending, vec![HostAction::MarkAllSeen]);

    let mut active = rail_in_tab(1, 1);
    for command in [
        RailCommand::Section,
        RailCommand::Seen,
        RailCommand::SeenAll,
        RailCommand::Mute,
        RailCommand::Watch,
    ] {
        assert!(active.owns_command(command), "{command:?}");
    }
    assert!(active.handle_pipe("rail-section", NOW));
    assert_eq!(active.cursor_section, Section::Sessions);
}

/// Tab moves the cursor into Sessions; j/k move it over the sessions; Enter
/// switches to one and does nothing on the current session. Each section
/// keeps its own cursor.
#[test]
fn session_cursor_moves_and_switches() {
    let mut rail = sample_rail();
    frame(&mut rail, 24, 30);
    rail.run_command(RailCommand::Next);
    let agent = rail.selected.clone();
    assert!(agent.is_some());

    rail.run_command(RailCommand::Section);
    assert_eq!(rail.cursor_section, Section::Sessions);
    assert_eq!(rail.session_cursor.as_deref(), Some("main"));
    rail.pending.clear();
    rail.run_command(RailCommand::Open);
    assert!(rail.pending.is_empty(), "the current session: no-op");

    rail.run_command(RailCommand::Next);
    assert_eq!(rail.session_cursor.as_deref(), Some("dotfiles"));
    rail.run_command(RailCommand::Open);
    assert_eq!(
        rail.pending.last(),
        Some(&HostAction::SwitchSession("dotfiles".into()))
    );
    for _ in 0..5 {
        rail.run_command(RailCommand::Next);
    }
    assert_eq!(
        rail.session_cursor.as_deref(),
        Some("kilnworks"),
        "clamps at the end"
    );
    assert_eq!(rail.selected, agent, "the agents cursor did not move");

    rail.run_command(RailCommand::Section);
    assert_eq!(rail.cursor_section, Section::Agents);
    rail.run_command(RailCommand::Next);
    assert_ne!(rail.selected, agent, "j moves the agents cursor again");
    assert_eq!(rail.session_cursor.as_deref(), Some("kilnworks"));

    // Jumping to an urgent agent brings the cursor back to the Agents list.
    rail.run_command(RailCommand::Section);
    rail.run_command(RailCommand::JumpUrgent);
    assert_eq!(rail.cursor_section, Section::Agents);
}

/// The session cursor follows its session by name through list changes,
/// and lands on a neighbour when it exits.
#[test]
fn session_cursor_follows_its_session_by_name() {
    let mut rail = sample_rail();
    rail.run_command(RailCommand::Section);
    rail.run_command(RailCommand::Next);
    rail.run_command(RailCommand::Next);
    assert_eq!(rail.session_cursor.as_deref(), Some("kilnworks"));

    let update = |live: &[&str], exited: &[&str]| {
        Event::SessionUpdate(
            live.iter()
                .map(|name| session_info(name, *name == "main"))
                .collect(),
            exited
                .iter()
                .map(|name| (name.to_string(), Duration::from_secs(60)))
                .collect(),
        )
    };
    rail.handle_event(update(&["main", "aaa", "dotfiles", "kilnworks"], &[]), NOW);
    assert_eq!(rail.resolve_session_cursor(), Some(3));
    assert_eq!(rail.session_cursor.as_deref(), Some("kilnworks"));

    rail.handle_event(Event::GlobalAttentionUpdate(global(vec![])), NOW);
    rail.handle_event(update(&["main", "aaa", "dotfiles"], &["kilnworks"]), NOW);
    assert_eq!(rail.resolve_session_cursor(), Some(2));
    assert_eq!(rail.session_cursor.as_deref(), Some("dotfiles"));
}

/// The session cursor is drawn with the cursor band, scrolled into view in
/// the full layout and in the strip; only the cursor's section shows a
/// cursor. A layout without sessions keeps the cursor in Agents.
#[test]
fn session_cursor_is_drawn_and_revealed_in_every_layout_with_sessions() {
    let make = || {
        let mut rail = twelve_agents();
        let mut live = vec![session_info("main", true)];
        live.extend((1..=20).map(|n| session_info(&format!("s{n:02}"), false)));
        rail.handle_event(
            Event::SessionUpdate(live, vec![("gone".to_string(), Duration::from_secs(5))]),
            NOW,
        );
        rail.run_command(RailCommand::Next);
        rail
    };

    // Full layout.
    let mut rail = make();
    rail.selectable = true;
    let cursor = rail.palette.cursor.clone();
    frame(&mut rail, 24, 30);
    rail.run_command(RailCommand::Section);
    assert_eq!(rail.session_cursor.as_deref(), Some("main"), "starts here");
    for _ in 0..20 {
        rail.run_command(RailCommand::Next);
    }
    assert_eq!(rail.session_cursor.as_deref(), Some("s20"));
    let lines = frame(&mut rail, 24, 30);
    assert_exact(&lines, 24, 30);
    let rows: Vec<usize> = (0..lines.len())
        .filter(|r| lines[*r].contains(&cursor))
        .collect();
    assert_eq!(rows.len(), 1, "only the session cursor is drawn");
    assert!(strip_ansi(&lines[rows[0]]).contains("s20"));
    assert!(rows[0] < rail.sessions_area.1 && rail.sessions_scroll > 0);
    assert!(
        strip_ansi(&lines[23]).contains("d delete"),
        "{:?}",
        lines[23]
    );
    rail.run_command(RailCommand::Section);
    let lines = frame(&mut rail, 24, 30);
    let rows: Vec<usize> = (0..lines.len())
        .filter(|r| lines[*r].contains(&cursor))
        .collect();
    assert_eq!(rows.len(), 1);
    assert!(rows[0] >= rail.agents_area.0, "back on the agents cursor");
    assert!(strip_ansi(&lines[23]).contains("s/m/w"), "{:?}", lines[23]);

    // Strip.
    let mut rail = make();
    frame(&mut rail, 12, 6);
    rail.run_command(RailCommand::Section);
    for _ in 0..30 {
        rail.run_command(RailCommand::Next);
    }
    let lines = frame(&mut rail, 12, 6);
    assert_exact(&lines, 12, 6);
    let rows: Vec<usize> = (0..lines.len())
        .filter(|r| lines[*r].contains(&cursor))
        .collect();
    assert_eq!(rows.len(), 1);
    assert!(rows[0] < rail.sessions_area.1);
    assert_eq!(strip_ansi(&lines[rows[0]]).trim_end(), "21·");
    rail.pending.clear();
    rail.run_command(RailCommand::Open);
    assert_eq!(
        rail.pending.last(),
        Some(&HostAction::SwitchSession("s20".into()))
    );

    // Compact: no sessions on screen, so the cursor stays with the agents.
    let mut rail = make();
    frame(&mut rail, 5, 30);
    rail.run_command(RailCommand::Section);
    assert_eq!(rail.cursor_section, Section::Agents);
    let mut rail = make();
    frame(&mut rail, 24, 30);
    rail.run_command(RailCommand::Section);
    let lines = frame(&mut rail, 5, 30);
    assert_eq!(lines.iter().filter(|l| l.contains(&cursor)).count(), 1);
    rail.run_command(RailCommand::Next);
    assert_eq!(
        rail.selected.as_ref().map(|k| k.1),
        Some(PaneId::Terminal(2)),
        "j moves the drawn agents cursor"
    );
}

// --------------------------------------------------------- agent actions

/// `s`, `m` and `w` act on the cursor's agent without focusing it; `S`
/// needs no cursor. With no agent cursor, or the cursor in Sessions, the
/// per-agent actions do nothing.
#[test]
fn agent_actions_target_the_cursor_entry() {
    let mut rail = rail_with(vec![
        agent(1, "a", AttentionStatus::Working),
        in_session("other", agent(2, "b", AttentionStatus::Working)),
    ]);
    for command in [RailCommand::Seen, RailCommand::Mute, RailCommand::Watch] {
        rail.run_command(command);
    }
    assert!(rail.pending.is_empty(), "no cursor: no-op");
    rail.run_command(RailCommand::SeenAll);
    assert_eq!(rail.pending, vec![HostAction::MarkAllSeen]);

    rail.run_command(RailCommand::Prev);
    rail.pending.clear();
    for command in [RailCommand::Seen, RailCommand::Mute, RailCommand::Watch] {
        rail.run_command(command);
    }
    let session = "other".to_string();
    let pane_id = PaneId::Terminal(2);
    assert_eq!(
        rail.pending,
        vec![
            HostAction::MarkSeen {
                session: session.clone(),
                pane_id
            },
            HostAction::ToggleMute {
                session: session.clone(),
                pane_id
            },
            HostAction::ToggleWatch { session, pane_id },
        ]
    );

    rail.run_command(RailCommand::Section);
    rail.pending.clear();
    for command in [RailCommand::Seen, RailCommand::Mute, RailCommand::Watch] {
        rail.run_command(command);
    }
    assert!(rail.pending.is_empty(), "cursor in Sessions: no-op");

    let mut empty = rail_with(vec![]);
    empty.run_command(RailCommand::SeenAll);
    assert_eq!(empty.pending, vec![HostAction::MarkAllSeen]);
}

/// A watched entry with nothing else to say shows a muted "watching"
/// message; a status message takes precedence.
#[test]
fn watched_entries_say_so() {
    let mut watched = agent_attention(AttentionStatus::Idle, "pi");
    watched.watched = true;
    let mut blocked = agent_attention(AttentionStatus::NeedsYou, "claude");
    blocked.detail.kind = Some(BlockedKind::Permission);
    blocked.watched = true;
    let mut rail = rail_with(vec![
        item(1, "Tab #1", "t1", watched),
        item(2, "Tab #1", "t2", blocked),
    ]);
    let lines = plain(&frame(&mut rail, 24, 30));
    let pi = lines.iter().position(|l| l.contains("π pi")).unwrap();
    assert_eq!(lines[pi + 1].trim(), "watching");
    let claude = lines.iter().position(|l| l.contains("✻ claude")).unwrap();
    assert_eq!(lines[claude + 1].trim(), "permission?");
    assert_eq!(lines.iter().filter(|l| l.contains("watching")).count(), 1);

    // Arming a watch changes the view.
    let mut unwatched = agent_attention(AttentionStatus::Idle, "pi");
    rail.handle_event(
        Event::PaneAttentionChanged(PaneId::Terminal(1), unwatched.clone()),
        NOW,
    );
    frame(&mut rail, 24, 30);
    unwatched.watched = true;
    assert!(rail.handle_event(
        Event::PaneAttentionChanged(PaneId::Terminal(1), unwatched),
        NOW
    ));
}

// -------------------------------------------------------- session delete

/// The sample rail with permissions granted and the session cursor on the
/// running session `kilnworks`, as drawn in a 24x30 pane.
fn rail_on_other_session() -> Rail {
    let mut rail = sample_rail();
    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    rail.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Granted),
        NOW,
    );
    frame(&mut rail, 24, 30);
    rail.run_command(RailCommand::Section);
    for _ in 0..2 {
        rail.run_command(RailCommand::Next);
    }
    assert_eq!(rail.session_cursor.as_deref(), Some("kilnworks"));
    rail.pending.clear();
    rail
}

fn deletes(rail: &Rail) -> Vec<String> {
    rail.pending
        .iter()
        .filter_map(|action| match action {
            HostAction::DeleteSession(name) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

/// `d` on another session asks in place; `y` deletes it, its row and agents
/// go at once and a session-list read is queued. Updates that still list
/// the session do not bring it back, until its name can have been reused.
#[test]
fn deleting_a_session_asks_then_deletes() {
    let mut rail = rail_on_other_session();
    let needs = format!(";{}m", rail.palette.needs);
    assert!(press(&mut rail, BareKey::Char('d'), NOW));
    let lines = frame(&mut rail, 24, 30);
    assert_exact(&lines, 24, 30);
    let row = lines
        .iter()
        .position(|l| strip_ansi(l).contains("delete? y/n"))
        .unwrap();
    assert!(strip_ansi(&lines[row]).contains("kilnworks"));
    assert!(lines[row].contains(&needs));
    assert!(deletes(&rail).is_empty(), "not before the answer");
    let strip = frame(&mut rail, 12, 8);
    assert_exact(&strip, 12, 8);
    assert!(
        strip
            .iter()
            .any(|l| strip_ansi(l).trim_end() == " 3y/n" && l.contains(&needs)),
        "{:?}",
        plain(&strip)
    );
    frame(&mut rail, 24, 30);

    press(&mut rail, BareKey::Char('y'), NOW + 1000);
    assert_eq!(deletes(&rail), ["kilnworks"]);
    assert_eq!(rail.pending_delete, None);

    rail.pending.clear();
    let later = NOW + SESSION_LIST_INTERVAL_MS + 1;
    assert!(rail.handle_reply(
        HostReply::SessionDeleted {
            name: "kilnworks".into(),
            result: Ok(()),
        },
        later,
    ));
    assert!(rail.pending.contains(&HostAction::RefreshSessionList));
    assert!(rail.entries().iter().all(|e| e.session != "kilnworks"));
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(!lines.iter().any(|l| l.contains("kilnworks")));
    assert_eq!(
        rail.session_cursor.as_deref(),
        Some("dotfiles"),
        "the cursor lands on a neighbour"
    );

    let update = |live: &[&str]| {
        Event::SessionUpdate(
            live.iter()
                .map(|name| session_info(name, *name == "main"))
                .collect(),
            vec![],
        )
    };
    let snapshot = || {
        Event::GlobalAttentionUpdate(global(vec![in_session(
            "kilnworks",
            agent(3, "codex", AttentionStatus::Done),
        )]))
    };
    let listed = |rail: &Rail| rail.session_targets().contains(&"kilnworks".to_string());
    rail.handle_event(snapshot(), later);
    rail.handle_event(update(&["main", "kilnworks"]), later);
    assert!(!listed(&rail) && rail.entries().is_empty(), "stale updates");

    let mut waited = sample_rail();
    waited.handle_reply(
        HostReply::SessionDeleted {
            name: "kilnworks".into(),
            result: Ok(()),
        },
        NOW,
    );
    waited.handle_event(update(&["main", "kilnworks"]), NOW + DELETED_HIDDEN_MS);
    assert!(listed(&waited), "still running after the limit: shown");

    rail.handle_event(update(&["main"]), later);
    rail.handle_event(update(&["main", "kilnworks"]), later);
    assert!(listed(&rail), "a later session by that name is listed");
}

/// `d` does nothing on the current session or in the Agents section.
#[test]
fn only_other_sessions_can_be_asked_to_delete() {
    let mut rail = rail_on_other_session();
    for _ in 0..3 {
        rail.run_command(RailCommand::Prev);
    }
    assert_eq!(rail.session_cursor.as_deref(), Some("main"));
    press(&mut rail, BareKey::Char('d'), NOW);
    assert_eq!(rail.pending_delete, None);

    let mut rail = rail_on_other_session();
    rail.run_command(RailCommand::Section);
    press(&mut rail, BareKey::Char('d'), NOW);
    assert_eq!(rail.pending_delete, None);
    press(&mut rail, BareKey::Char('y'), NOW);
    assert!(deletes(&rail).is_empty());
}

/// A session that went away while the question was shown is not deleted,
/// nor is the neighbour the cursor moved to, and the rail says so.
#[test]
fn delete_is_refused_when_the_session_is_gone() {
    let mut rail = rail_on_other_session();
    press(&mut rail, BareKey::Char('d'), NOW);
    rail.handle_event(Event::GlobalAttentionUpdate(global(vec![])), NOW);
    rail.handle_event(
        Event::SessionUpdate(
            vec![session_info("main", true), session_info("dotfiles", false)],
            vec![],
        ),
        NOW,
    );
    press(&mut rail, BareKey::Char('y'), NOW);
    assert!(deletes(&rail).is_empty());
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines[23].contains("not deleted"), "{:?}", lines[23]);
}

/// Every cancel path drops the question, and a later `y` deletes nothing:
/// another key (which does nothing else), a command that moves the cursor,
/// a click, the tab being hidden, and the timeout.
#[test]
fn delete_question_is_cancelled_by_every_other_input() {
    let ask = || {
        let mut rail = rail_on_other_session();
        press(&mut rail, BareKey::Char('d'), NOW);
        assert!(rail.pending_delete.is_some());
        rail
    };
    let answer_yes = |rail: &mut Rail, now: u64| {
        rail.pending.clear();
        press(rail, BareKey::Char('y'), now);
        assert!(deletes(rail).is_empty());
    };

    // Another key: it cancels and does nothing else.
    let mut rail = ask();
    frame(&mut rail, 24, 30);
    assert!(press(&mut rail, BareKey::Char('k'), NOW), "prompt removed");
    assert_eq!(rail.pending_delete, None);
    assert_eq!(rail.session_cursor.as_deref(), Some("kilnworks"));
    answer_yes(&mut rail, NOW);
    let mut rail = ask();
    press(&mut rail, BareKey::Enter, NOW);
    assert!(
        !rail
            .pending
            .contains(&HostAction::SwitchSession("kilnworks".into())),
        "Enter only cancels"
    );
    answer_yes(&mut rail, NOW);

    // Moving the cursor through a pipe command.
    let mut rail = ask();
    rail.run_command(RailCommand::Prev);
    assert_eq!(rail.pending_delete, None);
    answer_yes(&mut rail, NOW);

    // A mouse click anywhere.
    let mut rail = ask();
    rail.handle_event(Event::Mouse(Mouse::LeftClick(0, 3)), NOW);
    assert_eq!(rail.pending_delete, None);
    answer_yes(&mut rail, NOW);

    // The rail's tab is hidden.
    let mut rail = ask();
    rail.handle_event(Event::Visible(false), NOW);
    assert_eq!(rail.pending_delete, None);
    rail.handle_event(Event::Visible(true), NOW);
    answer_yes(&mut rail, NOW);

    // The timeout, through its timer...
    let mut rail = ask();
    frame(&mut rail, 24, 30);
    assert!(rail.handle_event(Event::Timer(5.0), NOW + DELETE_CONFIRM_MS));
    assert_eq!(rail.pending_delete, None);
    answer_yes(&mut rail, NOW + DELETE_CONFIRM_MS);
    // ...and a late answer whose timer has not fired yet.
    let mut rail = ask();
    answer_yes(&mut rail, NOW + DELETE_CONFIRM_MS);
}

/// A delete question and a failed action's message keep a timer armed for
/// their expiry when nothing earlier is due.
#[test]
fn delete_question_and_notice_arm_their_timers() {
    let mut rail = rail_with(vec![]);
    rail.handle_event(
        Event::SessionUpdate(
            vec![session_info("main", true), session_info("old", false)],
            vec![],
        ),
        NOW,
    );
    frame(&mut rail, 24, 30);
    rail.run_command(RailCommand::Section);
    rail.run_command(RailCommand::Next);
    rail.pending.clear();
    press(&mut rail, BareKey::Char('d'), NOW);
    assert_eq!(armed(&rail), [DELETE_CONFIRM_MS as u32]);

    rail.handle_event(Event::Timer(5.0), NOW + DELETE_CONFIRM_MS);
    rail.pending.clear();
    rail.handle_reply(
        HostReply::SessionDeleted {
            name: "old".into(),
            result: Err("no".into()),
        },
        NOW + DELETE_CONFIRM_MS,
    );
    assert_eq!(armed(&rail), [NOTICE_MS as u32]);
}

/// A failed delete keeps the row and shows Zellij's error on the bottom row
/// in the needs-you colour until it expires.
#[test]
fn failed_delete_is_reported_and_keeps_the_row() {
    let mut rail = rail_on_other_session();
    let needs = format!(";{}m", rail.palette.needs);
    press(&mut rail, BareKey::Char('d'), NOW);
    press(&mut rail, BareKey::Char('y'), NOW);
    rail.pending.clear();
    assert!(rail.handle_reply(
        HostReply::SessionDeleted {
            name: "kilnworks".into(),
            result: Err("Failed to delete dead session kilnworks: denied".into()),
        },
        NOW,
    ));
    assert!(!rail.pending.contains(&HostAction::RefreshSessionList));
    for (rows, cols) in [(24, 30), (5, 30), (12, 6)] {
        let lines = frame(&mut rail, rows, cols);
        assert_exact(&lines, rows, cols);
        let last = lines.last().unwrap();
        assert!(last.contains(&needs), "{rows}x{cols}");
        assert!(strip_ansi(last).trim_start().starts_with("del"));
    }
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(
        lines[23].contains("delete kilnworks failed"),
        "{:?}",
        lines[23]
    );
    assert!(lines
        .iter()
        .any(|l| l.contains("◐ kilnworks") || l.contains("✓ kilnworks")));

    assert!(rail.handle_event(Event::Timer(10.0), NOW + NOTICE_MS));
    assert_eq!(rail.notice, None);
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(!lines[23].contains("failed"));
}

/// The delete reads the session list afresh first: a running session is
/// ended before its saved state goes, one that ended meanwhile only loses
/// its saved state, and the current session, an unknown one or a failed
/// read deletes nothing.
#[test]
fn delete_plan_follows_a_fresh_list() {
    let read = |live: &[&str], exited: &[&str]| -> Result<SessionListSnapshot, String> {
        Ok(SessionListSnapshot {
            live_sessions: live
                .iter()
                .map(|name| session_info(name, *name == "main"))
                .collect(),
            resurrectable_sessions: exited
                .iter()
                .map(|name| (name.to_string(), Duration::from_secs(60)))
                .collect(),
        })
    };
    assert_eq!(
        delete_plan("old", &read(&["main", "old"], &["old"])),
        Ok(DeletePlan::KillFirst)
    );
    assert_eq!(
        delete_plan("old", &read(&["main"], &["old"])),
        Ok(DeletePlan::SavedStateOnly)
    );
    let refused = |name, sessions| delete_plan(name, &sessions).unwrap_err();
    assert!(refused("main", read(&["main"], &["main"])).contains("current"));
    assert!(refused("old", read(&["main"], &[])).contains("no such"));
    assert!(refused("old", Err("no reply".to_string())).contains("no reply"));
}

// ------------------------------------------------------------ task text

/// A terminal pane of the current session whose program reported the
/// given (id, message, title) records.
fn reporting_pane(id: u32, attention: PaneAttention, records: &[RecordText]) -> PaneInfo {
    let mut pane = terminal_pane(id, attention, &vec![Some("claude"); records.len()]);
    for (record, (child, msg, title)) in pane.program_status.iter_mut().zip(records) {
        record.id = child.map(str::to_string);
        record.msg = msg.map(str::to_string);
        record.title = title.map(str::to_string);
    }
    pane
}

/// A program-status record's (child id, message, title).
type RecordText<'a> = (Option<&'a str>, Option<&'a str>, Option<&'a str>);

/// An idle agent's second row shows what it last reported: its message,
/// else its title, the root record's before its subtasks'. A status
/// message of its own wins, and "watching" comes only when nothing was
/// reported. Other sessions' records are not known, so they show none.
#[test]
fn idle_agents_show_their_reported_task() {
    let mut watched = idle_after_report();
    watched.watched = true;
    let mut working = agent_attention(AttentionStatus::Working, "claude");
    working.text = "compiling".into();
    let panes = vec![
        reporting_pane(
            1,
            idle_after_report(),
            &[(None, Some("fix parser"), Some("t"))],
        ),
        reporting_pane(2, idle_after_report(), &[(None, None, Some("review PR"))]),
        reporting_pane(
            3,
            idle_after_report(),
            &[
                (Some("sub"), Some("subtask"), None),
                (None, Some("root task"), None),
            ],
        ),
        reporting_pane(
            4,
            idle_after_report(),
            &[
                (Some("sub"), Some("subtask"), None),
                (None, None, Some("root title")),
            ],
        ),
        reporting_pane(5, idle_after_report(), &[(None, Some("  "), None)]),
        reporting_pane(6, working, &[(None, Some("other"), None)]),
        reporting_pane(7, watched.clone(), &[(None, Some("watched task"), None)]),
        reporting_pane(8, watched, &[(None, None, None)]),
    ];
    let mut rail = rail_with(vec![in_session(
        "other",
        agent(9, "claude", AttentionStatus::Done),
    )]);
    inventory(&mut rail, panes, NOW);
    let message =
        |rail: &Rail, pane: u32| render::entry_message(&entry_of(rail, "main", pane).unwrap());
    assert_eq!(message(&rail, 1), "fix parser");
    assert_eq!(message(&rail, 2), "review PR");
    assert_eq!(message(&rail, 3), "root task", "root record first");
    assert_eq!(message(&rail, 4), "subtask", "any message before a title");
    assert_eq!(message(&rail, 5), "", "a blank message is no message");
    assert_eq!(message(&rail, 6), "compiling", "the status message wins");
    assert_eq!(message(&rail, 7), "watched task");
    assert_eq!(message(&rail, 8), "watching");
    let other = rail
        .entries()
        .iter()
        .find(|e| e.session == "other")
        .unwrap();
    assert!(other.task.is_empty());

    // The task takes a row of its own, like any other message.
    let lines = plain(&frame(&mut rail, 39, 30));
    let fix = lines.iter().position(|l| l.trim() == "fix parser").unwrap();
    assert!(lines[fix - 1].contains("✻ claude"));
    let heights: BTreeMap<PaneId, usize> = rail
        .shown_layout
        .iter()
        .map(|((_, pane), rows)| (*pane, *rows))
        .collect();
    assert_eq!(heights[&PaneId::Terminal(1)], 2);
    assert_eq!(heights[&PaneId::Terminal(5)], 1);
}

/// The task is external text: it is sanitised and fitted like any other
/// label, and a change of task alone redraws.
#[test]
fn reported_task_is_sanitised_and_redraws_when_it_changes() {
    let mut rail = rail_with(vec![]);
    let with_task = |msg: &str| {
        vec![reporting_pane(
            1,
            idle_after_report(),
            &[(None, Some(msg), None)],
        )]
    };
    inventory(
        &mut rail,
        with_task("a\u{1b}[31mb\nc\u{9b}d 漢字 and a long tail"),
        NOW,
    );
    for (rows, cols) in [(24, 30), (24, 13)] {
        let out = rail.frame(rows, cols, NOW);
        let lines: Vec<String> = out.split('\n').map(str::to_string).collect();
        assert_exact(&lines, rows, cols);
        assert!(!out.contains("\u{1b}[31m") && !out.contains('\u{9b}'));
    }
    let lines = plain(&frame(&mut rail, 24, 40));
    assert!(
        lines.iter().any(|l| l.contains("a[31mb cd 漢字")),
        "{lines:#?}"
    );

    let update = |rail: &mut Rail, msg: &str| {
        rail.handle_event(
            Event::PaneUpdate(PaneManifest {
                panes: [(0, with_task(msg))].into_iter().collect(),
            }),
            NOW,
        )
    };
    assert!(update(&mut rail, "next step"));
    frame(&mut rail, 24, 40);
    assert!(!update(&mut rail, "next step"), "same task: no redraw");
}

// ---------------------------------------------------------------- preview

/// The live views the rail queued since `pending` was last cleared. Every
/// one must be view-only and forbid resizing: a preview must never resize
/// or type into an agent's pane.
fn previews(rail: &Rail) -> Vec<Option<PaneId>> {
    rail.pending
        .iter()
        .filter_map(|action| match action {
            HostAction::SetPreview(view) => Some(view.as_ref().map(|view| {
                let live = view.live_view();
                assert!(live.view_only, "{live:?}");
                assert_eq!(live.resize_allowed, Some(false), "{live:?}");
                live.target.pane_id
            })),
            _ => None,
        })
        .collect()
}

fn sent(rail: &Rail) -> LiveView {
    rail.preview_sent
        .as_ref()
        .expect("a live view is shown")
        .live_view()
        .clone()
}

/// Agents alpha (needs you), beta (working) and gamma (a plugin pane), with
/// the preview enabled and permitted, drawn once at 24x30.
fn preview_rail() -> Rail {
    let (session, mut gamma) = agent(3, "gamma", AttentionStatus::Idle);
    gamma.pane_id = PaneId::Plugin(3);
    let mut rail = rail_with(vec![
        agent(1, "alpha", AttentionStatus::NeedsYou),
        agent(2, "beta", AttentionStatus::Working),
        (session, gamma),
    ]);
    rail.configure(config(&[("preview", "true")]));
    rail.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Granted),
        NOW,
    );
    frame(&mut rail, 24, 30);
    rail.pending.clear();
    rail
}

/// The preview rail with the preview turned on over alpha and drawn.
fn previewing() -> Rail {
    let mut rail = preview_rail();
    press(&mut rail, BareKey::Char('p'), NOW);
    frame(&mut rail, 24, 30);
    assert_eq!(previews(&rail), [Some(PaneId::Terminal(1))]);
    rail.pending.clear();
    rail
}

/// Every live view is built view-only and non-resizing.
#[test]
fn preview_views_are_view_only_and_never_resize() {
    let view = PreviewView::new("main", PaneId::Terminal(4), 1, 2, 3, 4);
    let live = view.live_view();
    assert!(live.view_only);
    assert_eq!(live.resize_allowed, Some(false));
    assert_eq!(live.target, PaneAddress::local("main", PaneId::Terminal(4)));
    assert_eq!((live.x, live.y, live.cols, live.rows), (1, 2, 3, 4));
}

/// The default permissions and events are unchanged; `preview "true"` adds
/// the two permissions the live view needs and its state events.
#[test]
fn preview_permissions_and_events_follow_the_configuration() {
    let base = [
        PermissionType::ReadApplicationState,
        PermissionType::ChangeApplicationState,
    ];
    assert_eq!(config(&[]).permissions(), base);
    assert_eq!(config(&[("preview", "false")]).permissions(), base);
    let mut with_preview = base.to_vec();
    with_preview.extend([
        PermissionType::ReadPaneContents,
        PermissionType::WriteToStdin,
    ]);
    assert_eq!(config(&[("preview", "true")]).permissions(), with_preview);

    let events = config(&[]).event_types();
    assert!(!events.contains(&EventType::LiveViewStateChanged));
    let preview_events = config(&[("preview", " True ")]).event_types();
    assert_eq!(preview_events.len(), events.len() + 1);
    assert!(preview_events.contains(&EventType::LiveViewStateChanged));

    let bad = config(&[("preview", "yes")]);
    assert!(!bad.preview);
    assert_eq!(bad.permissions(), base);
    assert!(bad.errors[0].contains("preview"), "{:?}", bad.errors);
}

/// Without `preview "true"` the toggle only says the preview is not
/// enabled; nothing is asked of Zellij.
#[test]
fn preview_toggle_without_the_key_only_explains() {
    let mut rail = preview_rail();
    rail.configure(config(&[]));
    assert!(
        press(&mut rail, BareKey::Char('p'), NOW),
        "the note is drawn"
    );
    assert!(!rail.preview_on);
    assert!(rail.notice.as_ref().unwrap().0.contains("not enabled"));
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(lines[23].contains("not enabled"), "{:?}", lines[23]);
    assert!(!lines.iter().any(|l| l.contains("Preview")));
    assert!(previews(&rail).is_empty(), "{:?}", rail.pending);
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('p'))),
        Some(RailCommand::Preview)
    );
}

/// `p` shows the cursor's agent at the bottom of the full layout, under a
/// header naming it; the view covers exactly the blank rows the rail left.
/// Drawing again sends nothing new.
#[test]
fn preview_shows_the_cursor_agent_at_the_bottom() {
    let mut rail = preview_rail();
    assert!(press(&mut rail, BareKey::Char('p'), NOW));
    assert!(rail.preview_on);
    assert_eq!(rail.selected, Some(("main".into(), PaneId::Terminal(1))));
    assert!(previews(&rail).is_empty(), "placed by the next frame");
    let lines = frame(&mut rail, 24, 30);
    assert_exact(&lines, 24, 30);
    assert_eq!(previews(&rail), [Some(PaneId::Terminal(1))]);
    let view = sent(&rail);
    assert_eq!(view.target.session, "main");
    assert_eq!((view.x, view.cols), (0, 30));
    assert_eq!(view.y + view.rows, 23, "down to the footer row");
    assert!(view.rows >= 4);
    let lines = plain(&lines);
    let header = &lines[view.y - 1];
    assert!(
        header.contains("Preview") && header.contains("alpha"),
        "{header:?}"
    );
    assert!(header.contains("p1"), "names the pane: {header:?}");
    for row in &lines[view.y..view.y + view.rows] {
        assert_eq!(row.trim(), "");
    }
    assert_eq!(
        rail.agents_area.1,
        view.y - 1,
        "the Agents list ends at the preview header"
    );

    rail.pending.clear();
    frame(&mut rail, 24, 30);
    rail.handle_event(Event::Timer(1.0), NOW + 1000);
    frame(&mut rail, 24, 30);
    assert!(previews(&rail).is_empty(), "unchanged: nothing sent");

    // A taller pane moves the rectangle: that is sent.
    frame(&mut rail, 30, 30);
    assert_eq!(previews(&rail), [Some(PaneId::Terminal(1))]);
    assert_eq!(sent(&rail).y + sent(&rail).rows, 29);
}

/// The preview follows the cursor: moving it retargets the view without
/// withdrawing it first; a plugin pane gets a note and no live view.
#[test]
fn preview_follows_the_cursor() {
    let mut rail = previewing();
    press(&mut rail, BareKey::Char('j'), NOW);
    assert!(previews(&rail).is_empty(), "retargeted by the next frame");
    frame(&mut rail, 24, 30);
    assert_eq!(previews(&rail), [Some(PaneId::Terminal(2))]);

    rail.pending.clear();
    press(&mut rail, BareKey::Char('j'), NOW);
    let lines = plain(&frame(&mut rail, 24, 30));
    assert_eq!(previews(&rail), [None], "a plugin pane cannot be viewed");
    let header = lines.iter().position(|l| l.contains("Preview")).unwrap();
    assert!(lines[header].contains("gamma"));
    assert!(lines[header + 1].contains("no preview: plugin pane"));

    rail.pending.clear();
    press(&mut rail, BareKey::Char('k'), NOW);
    frame(&mut rail, 24, 30);
    assert_eq!(previews(&rail), [Some(PaneId::Terminal(2))]);
}

/// Turning the preview off, the previewed entry going away, and the cursor
/// leaving the Agents list each withdraw the view at once.
#[test]
fn preview_is_withdrawn_by_events() {
    // Toggled off.
    let mut rail = previewing();
    assert!(press(&mut rail, BareKey::Char('p'), NOW));
    assert_eq!(previews(&rail), [None]);
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(!lines.iter().any(|l| l.contains("Preview")));
    assert_eq!(previews(&rail), [None], "nothing more");

    // Its entry disappears; the cursor's new entry is shown by the next
    // frame.
    let mut rail = previewing();
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![agent(2, "beta", AttentionStatus::Working)])),
        NOW,
    );
    assert_eq!(previews(&rail), [None]);
    frame(&mut rail, 24, 30);
    assert_eq!(previews(&rail), [None, Some(PaneId::Terminal(2))]);

    // The cursor moves to Sessions, then back.
    let mut rail = previewing();
    press(&mut rail, BareKey::Tab, NOW);
    assert_eq!(previews(&rail), [None]);
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(!lines.iter().any(|l| l.contains("Preview")));
    rail.pending.clear();
    press(&mut rail, BareKey::Tab, NOW);
    frame(&mut rail, 24, 30);
    assert_eq!(previews(&rail), [Some(PaneId::Terminal(1))]);
}

/// A pane too short for the preview, and the compact and strip layouts,
/// have no preview; it comes back when there is room again.
#[test]
fn preview_needs_room_in_the_full_layout() {
    for (rows, cols) in [(10, 30), (5, 30), (24, 8)] {
        let mut rail = previewing();
        let lines = frame(&mut rail, rows, cols);
        assert_exact(&lines, rows, cols);
        assert_eq!(previews(&rail), [None], "{rows}x{cols}");
        assert!(!plain(&lines).iter().any(|l| l.contains("Preview")));
        rail.pending.clear();
        frame(&mut rail, 24, 30);
        assert_eq!(
            previews(&rail),
            [Some(PaneId::Terminal(1))],
            "{rows}x{cols}"
        );
    }
    let mut rail = previewing();
    let lines = frame(&mut rail, 11, 30);
    assert_exact(&lines, 11, 30);
    assert_eq!(
        previews(&rail),
        [Some(PaneId::Terminal(1))],
        "11 rows still fit a preview, in a smaller rectangle"
    );
    assert_eq!(sent(&rail).rows, 4);
    assert_eq!(sent(&rail).y + sent(&rail).rows, 11);
}

/// Hiding the rail's tab withdraws the view; showing it again brings it
/// back if it was on. Without permissions nothing is ever sent.
#[test]
fn preview_leaves_with_the_tab_and_returns_with_it() {
    let mut rail = previewing();
    assert!(!rail.handle_event(Event::Visible(false), NOW));
    assert_eq!(previews(&rail), [None]);
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![
            agent(1, "alpha", AttentionStatus::Working),
            agent(2, "beta", AttentionStatus::Working),
        ])),
        NOW,
    );
    assert_eq!(previews(&rail), [None], "nothing while hidden");
    assert!(rail.preview_on);
    assert!(rail.handle_event(Event::Visible(true), NOW));
    frame(&mut rail, 24, 30);
    assert_eq!(previews(&rail), [None, Some(PaneId::Terminal(1))]);

    let mut ungranted = rail_with(vec![agent(1, "alpha", AttentionStatus::Working)]);
    ungranted.configure(config(&[("preview", "true")]));
    press(&mut ungranted, BareKey::Char('p'), NOW);
    let lines = plain(&frame(&mut ungranted, 24, 30));
    assert!(previews(&ungranted).is_empty());
    assert!(!lines.iter().any(|l| l.contains("Preview")));
}

fn report(target: Option<PaneId>, state: MirrorState) -> Event {
    Event::LiveViewStateChanged {
        target: target.map(|pane| PaneAddress::local("main", pane)),
        state,
        input_captured: false,
        input_released_by: None,
        resize_allowed: false,
        view_only: true,
        pinned: false,
        source_size: None,
        release_key: String::new(),
    }
}

/// Zellij's reports on the view: a failure is shown briefly on the error
/// line, the agent's pane closing is not, a report about a view the rail
/// no longer shows is ignored, and nothing is sent again in reply.
#[test]
fn preview_reports_keep_the_state_true() {
    let alpha = Some(PaneId::Terminal(1));
    let mut rail = previewing();
    rail.handle_event(
        report(
            Some(PaneId::Terminal(2)),
            MirrorState::Closed(MirrorClosedReason::ConnectionFailed),
        ),
        NOW,
    );
    assert_eq!(rail.notice, None, "stale: about another view");
    rail.handle_event(report(alpha, MirrorState::Connecting), NOW);
    rail.handle_event(report(alpha, MirrorState::Live), NOW);
    assert_eq!(rail.preview_state, Some(MirrorState::Live));
    assert_eq!(rail.notice, None);

    assert!(rail.handle_event(
        report(
            alpha,
            MirrorState::Closed(MirrorClosedReason::ConnectionFailed)
        ),
        NOW
    ));
    let lines = plain(&frame(&mut rail, 24, 30));
    assert!(
        lines[23].contains("preview: could not connect"),
        "{:?}",
        lines[23]
    );
    assert!(previews(&rail).is_empty(), "no resend in reply");
    assert!(rail.handle_event(Event::Timer(10.0), NOW + NOTICE_MS));
    assert_eq!(rail.notice, None);

    let mut rail = previewing();
    rail.handle_event(
        report(alpha, MirrorState::Closed(MirrorClosedReason::PaneClosed)),
        NOW,
    );
    assert_eq!(rail.notice, None, "the agent went away");

    let mut rail = previewing();
    let refused = Event::LiveViewStateChanged {
        target: Some(PaneAddress::local("main", PaneId::Terminal(1))),
        state: MirrorState::Live,
        input_captured: false,
        input_released_by: Some(LiveViewRelease::NotAllowed),
        resize_allowed: false,
        view_only: true,
        pinned: false,
        source_size: None,
        release_key: String::new(),
    };
    rail.handle_event(refused, NOW);
    assert!(rail.notice.as_ref().unwrap().0.contains("refused"));

    // After the view is withdrawn, its final report is no longer about it.
    press(&mut rail, BareKey::Char('p'), NOW);
    rail.handle_event(report(None, MirrorState::NoTarget), NOW);
    assert_eq!(rail.preview_state, None);
    assert_eq!(rail.preview_sent, None);
}

/// A view Zellij reports as able to resize or take input is withdrawn and
/// the preview turned off.
#[test]
fn preview_that_is_not_view_only_is_withdrawn() {
    for (resize_allowed, view_only, input_captured) in [
        (true, true, false),
        (false, false, false),
        (false, true, true),
    ] {
        let mut rail = previewing();
        rail.handle_event(
            Event::LiveViewStateChanged {
                target: Some(PaneAddress::local("main", PaneId::Terminal(1))),
                state: MirrorState::Live,
                input_captured,
                input_released_by: None,
                resize_allowed,
                view_only,
                pinned: false,
                source_size: None,
                release_key: String::new(),
            },
            NOW,
        );
        assert_eq!(previews(&rail), [None]);
        assert!(!rail.preview_on);
        assert!(rail.notice.as_ref().unwrap().0.contains("view-only"));
        frame(&mut rail, 24, 30);
        assert_eq!(previews(&rail), [None], "not sent again");
    }
}

/// `rail-preview` is a cursor command: only the active tab's rail acts.
#[test]
fn preview_pipe_reaches_only_the_active_rail() {
    assert_eq!(
        RailCommand::from_pipe_name("rail-preview"),
        Some(RailCommand::Preview)
    );
    assert!(!RailCommand::Preview.needs_no_cursor());
    let mut rail = rails_in_tabs(0, 1, &[]);
    rail.configure(config(&[("preview", "true")]));
    rail.handle_pipe("rail-preview", NOW);
    assert!(!rail.preview_on);
    let mut active = rail_in_tab(1, 1);
    active.configure(config(&[("preview", "true")]));
    active.handle_pipe("rail-preview", NOW);
    assert!(active.preview_on);
}

// -------------------------------------------------------- right-click menu

fn mouse(rail: &mut Rail, mouse: Mouse) -> bool {
    rail.handle_event(Event::Mouse(mouse), NOW)
}

fn row_of(lines: &[String], needle: &str) -> usize {
    lines
        .iter()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle} in {lines:#?}"))
}

/// Right-click the row showing `needle` and return the frame with the menu.
fn open_menu_on(rail: &mut Rail, needle: &str) -> Vec<String> {
    let lines = plain(&frame(rail, 24, 30));
    let row = row_of(&lines, needle);
    assert!(mouse(rail, Mouse::RightClick(row as isize, 5)), "redraws");
    let lines = frame(rail, 24, 30);
    assert_exact(&lines, 24, 30);
    plain(&lines)
}

fn click_label(rail: &mut Rail, label: &str) {
    let lines = plain(&frame(rail, 24, 30));
    let row = row_of(&lines, &format!("│ {label}"));
    rail.pending.clear();
    mouse(rail, Mouse::LeftClick(row as isize, 5));
}

fn effects(rail: &Rail) -> Vec<HostAction> {
    rail.pending
        .iter()
        .filter(|a| !matches!(a, HostAction::ArmTimer(_) | HostAction::RefreshSessionList))
        .cloned()
        .collect()
}

/// An agent's menu opens under its row, names it, and each item acts on it
/// whatever the keyboard cursor is on.
#[test]
fn agent_menu_acts_on_the_clicked_agent() {
    let session = "kilnworks".to_string();
    let pane_id = PaneId::Terminal(3);
    for (label, expected) in [
        (
            "Mark seen",
            HostAction::MarkSeen {
                session: session.clone(),
                pane_id,
            },
        ),
        (
            "Mute",
            HostAction::ToggleMute {
                session: session.clone(),
                pane_id,
            },
        ),
        (
            "Watch",
            HostAction::ToggleWatch {
                session: session.clone(),
                pane_id,
            },
        ),
    ] {
        let mut rail = sample_rail();
        let lines = open_menu_on(&mut rail, "codex");
        let title = row_of(&lines, "╭─ codex");
        assert!(lines[title].contains("kilnworks"), "{}", lines[title]);
        assert!(rail.pending.iter().all(|a| *a != expected), "only opens");
        click_label(&mut rail, label);
        assert_eq!(effects(&rail), vec![expected]);
        assert_eq!(rail.menu, None);
    }

    let mut rail = sample_rail();
    open_menu_on(&mut rail, "codex");
    click_label(&mut rail, "Jump to pane");
    assert!(effects(&rail).contains(&HostAction::FocusSessionPane { session, pane_id }));
}

/// The labels tell what a toggle will do.
#[test]
fn agent_menu_labels_follow_the_agent_state() {
    let mut watched = agent_attention(AttentionStatus::Working, "claude");
    watched.watched = true;
    let mut rail = rail_with(vec![item(1, "Tab #1", "t", watched)]);
    let lines = open_menu_on(&mut rail, "claude");
    row_of(&lines, "│ Stop watching");
    row_of(&lines, "│ Mute");
    assert!(!lines.iter().any(|l| l.contains("preview")), "not enabled");
}

/// Another session offers a switch, and a click on no row the actions on
/// the whole rail.
#[test]
fn session_and_rail_menus() {
    let mut rail = sample_rail();
    open_menu_on(&mut rail, "dotfiles");
    click_label(&mut rail, "Switch to session");
    assert_eq!(
        effects(&rail),
        vec![HostAction::SwitchSession("dotfiles".into())]
    );

    let mut rail = sample_rail();
    open_menu_on(&mut rail, "Sessions");
    click_label(&mut rail, "Mark all seen");
    assert_eq!(effects(&rail), vec![HostAction::MarkAllSeen]);
}

/// Deleting takes a second, separate click; a double click on "Delete…"
/// lands on "Cancel", and a click before the question is drawn answers
/// nothing.
#[test]
fn menu_delete_asks_first() {
    let mut rail = sample_rail();
    let lines = open_menu_on(&mut rail, "dotfiles");
    let ask = row_of(&lines, "│ Delete…");
    click_label(&mut rail, "Delete…");
    assert!(deletes(&rail).is_empty());
    let lines = plain(&frame(&mut rail, 24, 30));
    row_of(&lines, "delete dotfiles?");
    row_of(&lines, "Yes, end its programs");
    assert_eq!(row_of(&lines, "│ Cancel"), ask);
    click_label(&mut rail, "Yes");
    assert_eq!(deletes(&rail), ["dotfiles"]);

    let mut rail = sample_rail();
    open_menu_on(&mut rail, "dotfiles");
    mouse(&mut rail, Mouse::LeftClick(ask as isize, 5));
    mouse(&mut rail, Mouse::LeftClick(ask as isize - 1, 5));
    assert!(deletes(&rail).is_empty(), "the question was not drawn yet");
}

/// The current session can be renamed, through Zellij's own prompt, and
/// closed after a question, which moves the user to another session when
/// there is one. A left click on it still does nothing.
#[test]
fn current_session_menu_renames_and_closes() {
    let mut rail = sample_rail();
    let lines = plain(&frame(&mut rail, 24, 30));
    let row = row_of(&lines, "main");
    mouse(&mut rail, Mouse::LeftClick(row as isize, 5));
    assert!(effects(&rail).is_empty());

    open_menu_on(&mut rail, "main");
    click_label(&mut rail, "Rename…");
    assert_eq!(effects(&rail), vec![HostAction::StartRename]);

    open_menu_on(&mut rail, "main");
    click_label(&mut rail, "Close…");
    assert!(effects(&rail).is_empty());
    row_of(&plain(&frame(&mut rail, 24, 30)), "close main?");
    click_label(&mut rail, "Yes");
    assert_eq!(
        effects(&rail),
        vec![HostAction::CloseOwnSession {
            name: "main".into(),
            others: vec!["dotfiles".into(), "kilnworks".into()],
        }]
    );

    let mut alone = rail_with(vec![]);
    open_menu_on(&mut alone, "main");
    click_label(&mut alone, "Close…");
    click_label(&mut alone, "Yes");
    assert_eq!(
        effects(&alone),
        vec![HostAction::CloseOwnSession {
            name: "main".into(),
            others: vec![],
        }]
    );
}

/// Whatever dismisses the menu does nothing else.
#[test]
fn menu_is_dismissed_without_side_effects() {
    let open = || {
        let mut rail = sample_rail();
        open_menu_on(&mut rail, "dotfiles");
        rail.pending.clear();
        rail
    };
    let mut rail = open();
    let lines = plain(&frame(&mut rail, 24, 30));
    let other = row_of(&lines, "kilnworks");
    mouse(&mut rail, Mouse::LeftClick(other as isize, 5));
    assert_eq!(rail.menu, None);
    assert!(effects(&rail).is_empty(), "the click only closes the menu");

    for leave in [Mouse::Hover(0, 65535), Mouse::Hover(-1, 0)] {
        let mut rail = open();
        assert!(mouse(&mut rail, leave), "redraws");
        assert_eq!(rail.menu, None);
    }
    let mut rail = open();
    rail.handle_event(Event::Visible(false), NOW);
    assert_eq!(rail.menu, None);
    let mut rail = open();
    press(&mut rail, BareKey::Esc, NOW);
    assert_eq!(rail.menu, None);

    // The border is part of the menu: clicking it keeps the menu open.
    let mut rail = open();
    let top = rail.menu_area.as_ref().unwrap().top;
    mouse(&mut rail, Mouse::LeftClick(top as isize, 5));
    assert!(rail.menu.is_some());
}

/// The menu closes when its agent goes away, and follows its target rather
/// than a row when the list changes.
#[test]
fn menu_tracks_its_target() {
    let mut rail = sample_rail();
    open_menu_on(&mut rail, "codex");
    rail.handle_event(Event::GlobalAttentionUpdate(global(vec![])), NOW);
    assert_eq!(rail.menu, None);
}

/// The item under the pointer is highlighted.
#[test]
fn menu_highlights_the_hovered_item() {
    let mut rail = sample_rail();
    let lines = open_menu_on(&mut rail, "codex");
    let row = row_of(&lines, "│ Mute");
    assert!(mouse(&mut rail, Mouse::Hover(row as isize, 5)), "redraws");
    let before = &frame(&mut rail, 24, 30)[row];
    assert!(before.contains(&rail.palette.cursor), "{before:?}");
    assert!(
        !mouse(&mut rail, Mouse::Hover(row as isize, 9)),
        "same item"
    );
}

/// The menu fits the pane wherever it is opened, and does not open in a
/// pane too small for it.
#[test]
fn menu_fits_every_pane_size() {
    for (rows, cols) in [(24, 30), (10, 14), (7, 30), (3, 20), (24, 8), (6, 12)] {
        for row in 0..rows {
            let mut rail = sample_rail();
            frame(&mut rail, rows, cols);
            mouse(&mut rail, Mouse::RightClick(row as isize, 1));
            assert_exact(&frame(&mut rail, rows, cols), rows, cols);
            match &rail.menu_area {
                Some(area) => {
                    assert!(area.top + area.rows <= rows);
                    if rows == 24 {
                        assert!(
                            row < area.top || row >= area.top + area.rows,
                            "row {row} stays visible"
                        );
                    }
                }
                None => assert_eq!(rail.menu, None),
            }
        }
    }
}

/// The preview item previews the clicked agent, and the live view makes way
/// for a menu it would cover.
#[test]
fn menu_toggles_the_preview_and_is_not_covered_by_it() {
    let mut rail = sample_rail();
    rail.preview_enabled = true;
    rail.handle_event(
        Event::PermissionRequestResult(PermissionStatus::Granted),
        NOW,
    );
    open_menu_on(&mut rail, "claude");
    click_label(&mut rail, "Show preview");
    frame(&mut rail, 24, 30);
    assert_eq!(
        rail.preview_region.as_ref().unwrap().key.1,
        PaneId::Terminal(1)
    );
    assert!(rail.preview_sent.is_some());

    let region_top = rail.preview_region.as_ref().unwrap().y;
    mouse(&mut rail, Mouse::RightClick(region_top as isize, 5));
    frame(&mut rail, 24, 30);
    assert!(rail.menu_area.is_some());
    assert_eq!(rail.preview_sent, None, "live view withdrawn");
    mouse(&mut rail, Mouse::Hover(-1, 0));
    frame(&mut rail, 24, 30);
    assert!(rail.preview_sent.is_some(), "and shown again");

    open_menu_on(&mut rail, "claude");
    click_label(&mut rail, "Hide preview");
    assert!(!rail.preview_on);
}
