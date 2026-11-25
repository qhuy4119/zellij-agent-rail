//! Tests for the attention rail.
//!
//! These run on the host target (`cargo test`): zellij-tile's shim is a
//! no-op outside wasm32, so state, events and rendering are exercised
//! directly through `Rail`.

use std::time::Duration;

use zellij_tile::prelude::*;

use crate::host::HostAction;
use crate::model::{most_urgent, reveal_scroll, Entry, Hit, Rail, RailCommand};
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
    let mut attention = PaneAttention::default();
    attention.status = status;
    attention.source = source;
    attention.text = text.to_string();
    if let Some(app) = app {
        attention.detail.app = Some(app.to_string());
    }
    attention
}

fn agent_attention(status: AttentionStatus, app: &str) -> PaneAttention {
    attention(status, Some(AttentionSource::ProgramStatus), Some(app), "")
}

fn remembered_done() -> PaneAttention {
    let mut attention = PaneAttention::default();
    attention.status = AttentionStatus::Idle;
    attention.remembered = Some(RememberedStatus {
        status: AttentionStatus::Done,
        text: String::new(),
        since_ms: 1,
    });
    attention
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
    item(pane, "Tab #1", &format!("t{pane}"), agent_attention(status, app))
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
    let mut sessions: Vec<String> = vec!["main".to_string()];
    for (session, _) in &items {
        if !sessions.contains(session) {
            sessions.push(session.clone());
        }
    }
    let mut g = GlobalAttention::default();
    g.current_session = "main".to_string();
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
                is_current: name == "main",
                attention: session_attention(counts),
            }
        })
        .collect();
    g.items = items
        .into_iter()
        .map(|(session, item)| GlobalAttentionItem {
            is_current: session == "main",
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
    assert!(lines[rule + 1].trim_end().ends_with('4'), "agent count: {}", lines[rule + 1]);
    for line in &lines {
        assert!(!line.contains('╭') && !line.contains('│') && !line.contains('╰'));
    }
    assert!(lines[23].contains("click to jump"), "footer hint: {:?}", lines[23]);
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
    assert!(lines[claude].trim_end().ends_with("4m ●"), "{}", lines[claude]);
    assert_eq!(lines[claude + 1].trim(), "permission?");

    let pi = row("π pi");
    assert!(lines[pi].trim_end().ends_with("now ◐"), "{}", lines[pi]);
    assert_eq!(lines[pi + 1].trim(), "refactoring the parser");

    let codex = row("⊙ codex");
    assert!(lines[codex].contains("kilnworks"), "foreign session shown");
    assert!(lines[codex].trim_end().ends_with("2h ✓"));
    assert!(!lines[codex + 1].starts_with("   "), "no message row for codex");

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
    assert_eq!(rail.pending.last(), Some(&HostAction::SwitchSession("dotfiles".into())));

    let main = lines.iter().position(|l| l.contains("main")).unwrap();
    rail.pending.clear();
    rail.handle_event(Event::Mouse(Mouse::LeftClick(main as isize, 3)), NOW);
    assert!(rail.pending.is_empty(), "clicking the current session does nothing");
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
    let other = lines.iter().position(|l| strip_ansi(l).contains("dotfiles")).unwrap();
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
    assert!(!lines.iter().any(|l| l.contains("\u{1b}[7m")), "no reverse video");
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
    assert!((top + 1..bottom).all(|r| lines[r].ends_with('▕')), "{lines:#?}");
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

/// Exited sessions are listed under a muted "exited" group, most recent
/// first, and clicking one resurrects it.
#[test]
fn resurrectable_sessions_are_listed_and_clickable() {
    let mut rail = rail_with(vec![]);
    rail.handle_event(
        Event::SessionUpdate(
            vec![session_info("main", true)],
            vec![
                ("older".to_string(), Duration::from_secs(9000)),
                ("recent".to_string(), Duration::from_secs(60)),
                ("main".to_string(), Duration::from_secs(1)),
            ],
        ),
        NOW,
    );
    assert_eq!(rail.resurrectable, ["recent", "older"], "live names excluded");
    let lines = plain(&frame(&mut rail, 24, 30));
    let header = lines.iter().position(|l| l.trim() == "exited").unwrap();
    assert!(lines[header + 1].contains("↺ recent"));
    assert!(lines[header + 2].contains("↺ older"));
    rail.handle_event(Event::Mouse(Mouse::LeftClick(header as isize + 2, 4)), NOW);
    assert_eq!(rail.pending.last(), Some(&HostAction::SwitchSession("older".into())));
}

// ----------------------------------------------------------------- palette

/// Without a ModeUpdate the rail uses the 16-colour palette; a theme
/// replaces it with theme-derived colours and visible bands.
#[test]
fn palette_falls_back_to_ansi_until_a_theme_arrives() {
    let mut rail = sample_rail();
    assert_eq!(rail.palette, Palette::ansi());
    let lines = frame(&mut rail, 24, 30);
    assert!(lines.iter().any(|l| l.contains(";91m")), "ANSI red for needs-you");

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
    for (fg, bg) in [((220, 220, 220), (20, 20, 30)), ((30, 30, 30), (250, 250, 245))] {
        let mut styling = Styling::default();
        styling.text_unselected.base = PaletteColor::Rgb(fg);
        styling.text_unselected.background = PaletteColor::Rgb(bg);
        let palette = Palette::from_styling(&styling);
        let band = bg_rgb(palette.band.as_deref().unwrap());
        let cursor = bg_rgb(&palette.cursor);
        let l_bg = luminance(rgb_of(PaletteColor::Rgb(bg)));
        let (l_band, l_cursor) = (luminance(band), luminance(cursor));
        assert!((l_band - l_bg).abs() >= 0.04, "band visible");
        assert!((l_cursor - l_band).abs() >= 0.04, "cursor stronger than band");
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
    assert_eq!(rail.palette.failed, "38;2;1;2;3", "kept across theme changes");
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
    assert!(rail.handle_event(Event::Visible(true), NOW + 2100), "shown: redraw");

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
    assert!(armed(&rail)[0] >= 59_000, "minute granularity: {:?}", armed(&rail));
}

/// update() reports a redraw only when the drawn content changes.
#[test]
fn no_op_events_do_not_redraw() {
    let items = vec![agent(1, "pi", AttentionStatus::Done)];
    let mut rail = rail_with(items.clone());
    let sessions = || {
        vec![session_info("main", true), session_info("other", false)]
    };
    rail.handle_event(Event::SessionUpdate(sessions(), vec![]), NOW);
    rail.handle_event(Event::ModeUpdate(ModeInfo::default()), NOW);
    frame(&mut rail, 24, 30);

    assert!(!rail.handle_event(Event::GlobalAttentionUpdate(global(items.clone())), NOW));
    assert!(!rail.handle_event(Event::SessionUpdate(sessions(), vec![]), NOW));
    assert!(!rail.handle_event(
        Event::SessionUpdate(sessions(), vec![("gone".into(), Duration::from_secs(5))]),
        NOW
    ) || rail.resurrectable == ["gone"]);
    frame(&mut rail, 24, 30);
    assert!(
        !rail.handle_event(
            Event::SessionUpdate(sessions(), vec![("gone".into(), Duration::from_secs(9))]),
            NOW
        ),
        "only the exit age changed"
    );
    let mut mode = ModeInfo::default();
    mode.mode = InputMode::Pane;
    assert!(!rail.handle_event(Event::ModeUpdate(mode), NOW), "same theme");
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
    assert_eq!(rail.entries()[0].since_ms, NOW - 5 * 60_000, "same status keeps its start");

    // A change without a reported start is stamped when observed.
    rail.handle_event(
        Event::GlobalAttentionUpdate(global(vec![agent(1, "pi", AttentionStatus::Done)])),
        NOW + 10_000,
    );
    assert_eq!(rail.entries()[0].since_ms, NOW + 10_000);
    assert_eq!(render::age_label(NOW + 10_000, NOW + 10_000 + 4 * 60_000 + 5), "4m");
    assert_eq!(render::age_label(NOW, NOW + 3 * 3_600_000), "3h");
    assert_eq!(render::age_label(0, NOW), "");
    assert_eq!(render::next_label_change(NOW, NOW + 90_000), Some(NOW + 120_000));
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
    let mut idle_agent = PaneAttention::default();
    idle_agent.source = Some(AttentionSource::ProgramStatus);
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
        item(3, "Tab #1", "cargo build", attention(AttentionStatus::Failed, None, None, "")),
    ]);
    assert_eq!(rail.entries().len(), 3);
    assert_eq!(rail.entries().iter().filter(|e: &&Entry| e.is_agent).count(), 2);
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
        item(2, "日本語タブ", "🦀 crab", attention(AttentionStatus::Failed, None, None, "")),
    ]);
    rail.handle_event(
        Event::SessionUpdate(
            vec![session_info("main", true), session_info("se\nss\u{1b}[31m 漢字", false)],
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

/// Two tabs; the rail instance (plugin pane 42) lives in tab `own_tab`.
fn rail_in_tab(own_tab: usize, active_tab: usize) -> Rail {
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Done)]);
    rail.own_plugin_id = Some(42);
    rail.set_tabs(
        (0..2)
            .map(|position| TabInfo {
                position,
                tab_id: position + 1,
                name: format!("Tab #{}", position + 1),
                active: position == active_tab,
                ..TabInfo::default()
            })
            .collect(),
    );
    let rail_pane = PaneInfo {
        id: 42,
        is_plugin: true,
        ..PaneInfo::default()
    };
    rail.set_panes(PaneManifest {
        panes: [(own_tab, vec![rail_pane]), (1 - own_tab, vec![])]
            .into_iter()
            .collect(),
    });
    rail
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

    let mut rail = rail_with(vec![in_session("other", agent(3, "pi", AttentionStatus::Done))]);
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
    assert!(rail_in_tab(1, 1).owns_shared_commands());
    assert!(!rail_in_tab(0, 1).owns_shared_commands());

    let mut unknown = rail_in_tab(1, 1);
    unknown.own_plugin_id = None;
    assert!(!unknown.owns_shared_commands());

    let mut inactive = rail_in_tab(0, 1);
    inactive.handle_pipe("jump-urgent", NOW);
    assert!(inactive.pending.is_empty());

    let mut active = rail_in_tab(1, 1);
    frame(&mut active, 24, 30);
    assert!(!active.handle_pipe("unrelated", NOW));
    assert!(active.handle_pipe("jump-urgent", NOW), "cursor moved");
    assert_eq!(active.pending.last(), Some(&HostAction::FocusTerminal(1)));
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
    assert_eq!(rail.selected, Some(("other".to_string(), PaneId::Terminal(2))));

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
    assert_eq!(RailCommand::from_key(&key(BareKey::Char('j'))), Some(RailCommand::Next));
    assert_eq!(RailCommand::from_key(&key(BareKey::Down)), Some(RailCommand::Next));
    assert_eq!(RailCommand::from_key(&key(BareKey::Char('k'))), Some(RailCommand::Prev));
    assert_eq!(RailCommand::from_key(&key(BareKey::Up)), Some(RailCommand::Prev));
    assert_eq!(RailCommand::from_key(&key(BareKey::Enter)), Some(RailCommand::Open));
    assert_eq!(RailCommand::from_key(&key(BareKey::Char('x'))), None);
    assert_eq!(
        RailCommand::from_key(&key(BareKey::Char('j')).with_ctrl_modifier()),
        None
    );
    assert_eq!(RailCommand::from_pipe_name("jump-urgent"), Some(RailCommand::JumpUrgent));
    assert_eq!(RailCommand::from_pipe_name("rail-next"), Some(RailCommand::Next));
    assert_eq!(RailCommand::from_pipe_name("rail-prev"), Some(RailCommand::Prev));
    assert_eq!(RailCommand::from_pipe_name("rail-open"), Some(RailCommand::Open));
    assert_eq!(RailCommand::from_pipe_name("rail"), None);
}

/// Equal-status rows sort deterministically by session, tab and pane.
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
    rail.handle_event(Event::GlobalAttentionUpdate(snapshot(AttentionStatus::Working)), NOW);
    let lines = plain(&frame(&mut rail, 24, 30));
    let alpha_row = lines.iter().position(|l| l.contains("alpha")).unwrap() as isize;
    rail.pending.clear();

    rail.handle_event(Event::Mouse(Mouse::Hover(alpha_row, 5)), NOW);
    assert!(rail.hover_frozen);
    assert!(!armed(&rail).is_empty() || rail.animation.spinner, "a wake-up is pending");

    rail.handle_event(Event::GlobalAttentionUpdate(snapshot(AttentionStatus::NeedsYou)), NOW + 100);
    frame(&mut rail, 24, 30);
    rail.handle_event(Event::Mouse(Mouse::LeftClick(alpha_row, 5)), NOW + 200);
    assert_eq!(rail.pending.last(), Some(&HostAction::FocusTerminal(1)));

    // Motion extends the freeze; an early timer keeps it.
    rail.handle_event(Event::Mouse(Mouse::Hover(alpha_row, 6)), NOW + 1000);
    rail.handle_event(Event::Timer(1.5), NOW + 1500);
    assert!(rail.hover_frozen);
    assert!(rail.handle_event(Event::Timer(1.0), NOW + 2500), "unfrozen: reorder");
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
    rail.handle_event(Event::PermissionRequestResult(PermissionStatus::Granted), NOW);
    assert_eq!(rail.pending, vec![HostAction::SetSelectable(false)]);

    let mut selectable = Rail::default();
    selectable.selectable = true;
    selectable.handle_event(Event::PermissionRequestResult(PermissionStatus::Granted), NOW);
    assert!(selectable.pending.is_empty());

    let mut denied = rail_with(vec![]);
    assert!(denied.handle_event(Event::PermissionRequestResult(PermissionStatus::Denied), NOW));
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
    rail.resurrectable.clear();
    assert_eq!(agents_row(&mut rail), with_all);

    rail.sessions_percent = Some(30);
    assert!(agents_row(&mut rail) < with_all);
}
