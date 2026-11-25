//! Regression tests for the attention rail.
//!
//! These run on the host target (`cargo test`): zellij-tile's shim is a
//! no-op outside wasm32, so state and rendering can be exercised directly.
//!
//! Locked-down behaviors (each traces back to a reviewed bug):
//! - hit rows map to the *rendered* pane rows (the P0 offset bug)
//! - the render fills exactly `rows` lines of exactly `cols` width
//! - at the narrow fit boundary, context is dropped before the identity is
//!   truncated, and a kept context always has a gap before it
//! - completed agents are remembered; a reporting agent keeps its identity
//!   in later snapshots
//! - the AGENTS count only counts known agents

use zellij_tile::prelude::*;

use crate::model::{Entry, Hit, Rail};
use crate::render;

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

fn session_attention() -> SessionAttention {
    SessionAttention::default()
}

fn global(items: Vec<(String, AttentionItem)>) -> GlobalAttention {
    let mut g = GlobalAttention::default();
    g.current_session = "main".to_string();
    g.sessions = vec![GlobalSessionAttention {
        name: "main".to_string(),
        is_current: true,
        attention: session_attention(),
    }];
    g.items = items
        .into_iter()
        .map(|(session, item)| {
            let is_current = session == "main";
            GlobalAttentionItem {
                session,
                is_current,
                item,
            }
        })
        .collect();
    g
}

fn rail_with(items: Vec<(String, AttentionItem)>) -> Rail {
    let mut rail = Rail::default();
    rail.set_global_attention(global(items));
    rail
}

/// Strip SGR/escape sequences for width assertions.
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

fn rendered_lines(out: &str) -> Vec<&str> {
    out.split('\n').collect()
}

// ------------------------------------------------------------------- tests

/// The render must fill exactly `rows` lines, each exactly `cols` wide, with
/// the box closing at the bottom (regression: the trailing-newline bug that
/// scrolled the header away, and the floating-card layout).
#[test]
fn render_fills_exact_height_and_width() {
    let mut rail = rail_with(vec![item(
        1,
        "Tab #1",
        "π",
        attention(
            AttentionStatus::Working,
            Some(AttentionSource::ProgramStatus),
            Some("pi"),
            "refactoring",
        ),
    )]);
    let out = render::render(&mut rail, 39, 30);
    let lines = rendered_lines(&out);
    assert_eq!(lines.len(), 39, "must render exactly `rows` lines");
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(
            display_width(line),
            30,
            "line {i} must be exactly `cols` wide: {line:?}"
        );
    }
    assert!(
        strip_ansi(lines[0]).starts_with("╭─ zellij"),
        "header on the first row"
    );
    assert!(
        strip_ansi(lines[38]).starts_with("╰─"),
        "footer on the last row"
    );
}

/// A click on the row where an agent renders must resolve to that agent's
/// hit (regression: hits stored body-relative, clicks pane-relative).
#[test]
fn hit_rows_match_rendered_rows() {
    let mut rail = rail_with(vec![
        item(
            1,
            "Tab #1",
            "t1",
            attention(
                AttentionStatus::Working,
                Some(AttentionSource::ProgramStatus),
                Some("pi"),
                "",
            ),
        ),
        item(
            2,
            "Tab #1",
            "t2",
            attention(
                AttentionStatus::NeedsYou,
                Some(AttentionSource::ProgramStatus),
                Some("claude"),
                "",
            ),
        ),
    ]);
    let out = render::render(&mut rail, 39, 30);
    let lines = rendered_lines(&out);

    // Find the rendered row of each agent identity.
    let pi_row = lines
        .iter()
        .position(|l| strip_ansi(l).contains("pi"))
        .expect("pi row rendered");
    let claude_row = lines
        .iter()
        .position(|l| strip_ansi(l).contains("claude"))
        .expect("claude row rendered");

    // Both rows must carry the matching hit at exactly that row.
    let hit_pane = |row: usize| -> Option<PaneId> {
        rail.hits
            .iter()
            .find(|(y, _, _, _)| *y == row)
            .and_then(|(_, _, _, hit)| match hit {
                Hit::Item { pane_id, .. } => Some(*pane_id),
                _ => None,
            })
    };
    assert_eq!(hit_pane(pi_row), Some(PaneId::Terminal(1)));
    assert_eq!(hit_pane(claude_row), Some(PaneId::Terminal(2)));

    // No hit may be registered on the chrome rows (header, counts, spacer)
    // or the footer.
    for (y, _, _, _) in &rail.hits {
        assert!(*y >= 3, "hit on chrome row {y}");
        assert!(*y < 38, "hit on footer row {y}");
    }

    // Clicking the rendered row resolves through the mouse path too.
    let mut rail2 = rail_with(vec![
        item(
            1,
            "Tab #1",
            "t1",
            attention(
                AttentionStatus::Working,
                Some(AttentionSource::ProgramStatus),
                Some("pi"),
                "",
            ),
        ),
        item(
            2,
            "Tab #1",
            "t2",
            attention(
                AttentionStatus::NeedsYou,
                Some(AttentionSource::ProgramStatus),
                Some("claude"),
                "",
            ),
        ),
    ]);
    let out2 = render::render(&mut rail2, 39, 30);
    let lines2 = rendered_lines(&out2);
    let claude_row2 = lines2
        .iter()
        .position(|l| strip_ansi(l).contains("claude"))
        .unwrap();
    let handled = rail2.handle_mouse(Mouse::LeftClick(claude_row2 as isize, 5));
    assert!(handled, "click on the claude row must act");
}

/// Long pane context must yield to the agent identity in the Herdr-style
/// two-line row. Duplicate panes retain a pane tag in context when it cannot
/// fit beside the agent identity.
#[test]
fn narrow_context_preserves_two_line_identity() {
    let long_identity = "a".repeat(22);
    let long_tab = "a-very-long-tab-name-that-should-drop";
    let mut rail = rail_with(vec![
        item(
            1,
            long_tab,
            "t1",
            attention(
                AttentionStatus::Done,
                Some(AttentionSource::ProgramStatus),
                Some(&long_identity),
                "",
            ),
        ),
        item(
            2,
            long_tab,
            "t2",
            attention(
                AttentionStatus::Done,
                Some(AttentionSource::ProgramStatus),
                Some(&long_identity),
                "",
            ),
        ),
    ]);
    let out = render::render(&mut rail, 39, 29); // inner = 27
    let plain: Vec<String> = rendered_lines(&out).into_iter().map(strip_ansi).collect();

    let label_rows: Vec<usize> = plain
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains(&long_identity))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        label_rows.len(),
        2,
        "both duplicate identities render fully"
    );
    for (index, label_row) in label_rows.iter().enumerate() {
        assert!(plain[*label_row].contains(&long_identity));
        let context = &plain[label_row - 1];
        assert!(
            context.contains("main"),
            "session context retained: {context}"
        );
        assert!(
            context.contains(&format!("p{}", index + 1)),
            "pane id retained: {context}"
        );
        assert!(
            !context.contains("very-long-tab"),
            "low-priority tab dropped: {context}"
        );
        assert!(
            context.contains(" · p"),
            "context pieces are visibly separated: {context}"
        );
    }
}

#[test]
fn current_session_rows_are_highlighted() {
    let mut rail = rail_with(vec![]);
    rail.sessions[0].attention.counts.working = 1;
    rail.sessions.push(GlobalSessionAttention {
        name: "other".to_string(),
        is_current: false,
        attention: SessionAttention::default(),
    });

    let out = render::render(&mut rail, 39, 30);
    let raw_lines = rendered_lines(&out);
    let plain: Vec<String> = raw_lines.iter().map(|line| strip_ansi(line)).collect();
    let current = plain
        .iter()
        .position(|line| line.contains("main") && line.contains("current"))
        .expect("current session row rendered");
    // The marker is a foreground accent in the gutter: no background fill
    // (fixed or palette) that could clash with a light or dark theme.
    assert!(
        plain[current].starts_with("│▌"),
        "current row carries the gutter accent: {}",
        plain[current]
    );
    assert!(
        !raw_lines[current].contains("\u{1b}[48;"),
        "selection uses no background color"
    );
    assert!(
        !raw_lines[current].contains("\u{1b}[7m"),
        "selection does not invert foreground and background"
    );
    assert!(
        plain[current + 1].starts_with("│▌"),
        "current session's secondary row shares the accent"
    );

    let other = plain
        .iter()
        .position(|line| line.contains("other"))
        .expect("other session row rendered");
    assert!(
        !plain[other].contains('▌'),
        "other session is not selected"
    );
}

#[test]
fn sessions_stay_top_and_agents_anchor_low() {
    let mut rail = rail_with(vec![item(
        1,
        "api",
        "π",
        attention(
            AttentionStatus::Working,
            Some(AttentionSource::ProgramStatus),
            Some("pi"),
            "refactoring parser",
        ),
    )]);
    let out = render::render(&mut rail, 39, 30);
    let raw_lines = rendered_lines(&out);
    let lines: Vec<String> = raw_lines.iter().map(|line| strip_ansi(line)).collect();
    let sessions = lines
        .iter()
        .position(|line| line.contains("Sessions"))
        .unwrap();
    let agents = lines
        .iter()
        .position(|line| line.contains("Agents ("))
        .unwrap();
    assert!(
        sessions < 10,
        "sessions panel remains near the top: {sessions}"
    );
    assert!(
        agents > 18,
        "agents panel begins in the lower section: {agents}"
    );
    assert_eq!(agents, rail.agents_panel_start);

    let context = lines
        .iter()
        .position(|line| line.contains("main · api"))
        .expect("agent context row rendered");
    let label = &lines[context + 1];
    assert!(
        label.contains("pi · refactoring parser"),
        "agent label row: {label}"
    );
    assert!(
        lines[context].contains("▸"),
        "status icon belongs to context row"
    );
    assert!(
        raw_lines[context].contains("\u{1b}[2m"),
        "context row is dim"
    );
    assert!(
        raw_lines[context + 1].contains("\u{1b}[1m"),
        "agent label row is bold"
    );
}

#[test]
fn scroll_wheel_targets_the_hovered_panel() {
    let mut rail = rail_with(vec![item(
        1,
        "api",
        "π",
        attention(
            AttentionStatus::Working,
            Some(AttentionSource::ProgramStatus),
            Some("pi"),
            "",
        ),
    )]);
    render::render(&mut rail, 39, 30);

    let agents_top = rail.agents_panel_start as isize;
    rail.handle_mouse(Mouse::Hover(agents_top, 0));
    rail.handle_mouse(Mouse::ScrollDown(1));
    assert_eq!(rail.agents_scroll, 1);
    assert_eq!(rail.sessions_scroll, 0);

    rail.handle_mouse(Mouse::Hover(3, 0));
    rail.handle_mouse(Mouse::ScrollDown(1));
    assert_eq!(rail.sessions_scroll, 1);
    assert_eq!(rail.agents_scroll, 1);
}

/// A completed pane keeps its remembered done state and stays listed; an
/// agent that stops reporting keeps its identity through the cache.
#[test]
fn completions_and_identities_survive_snapshots() {
    let mut rail = rail_with(vec![
        // Reporting agent.
        item(
            1,
            "Tab #1",
            "t1",
            attention(
                AttentionStatus::Working,
                Some(AttentionSource::ProgramStatus),
                Some("pi"),
                "",
            ),
        ),
        // Completed pane: idle now, done remembered, never reported while
        // this instance ran.
        item(2, "Tab #1", "t2", remembered_done()),
    ]);
    let entries = rail.sidebar_entries();
    assert_eq!(entries.len(), 2, "both the agent and the completion listed");
    let done = entries
        .iter()
        .find(|e| e.pane_id == PaneId::Terminal(2))
        .expect("remembered completion retained");
    assert_eq!(
        done.status,
        AttentionStatus::Done,
        "remembered status shown"
    );
    assert!(!done.is_agent, "no invented identity for it");

    // Next snapshot: the agent stopped reporting (idle, no source, no
    // remembered state) but its pane still exists — the identity cache
    // must keep it an agent.
    rail.set_global_attention(global(vec![
        item(1, "Tab #1", "t1", PaneAttention::default()),
        item(2, "Tab #1", "t2", remembered_done()),
    ]));
    let entries = rail.sidebar_entries();
    let pi = entries
        .iter()
        .find(|e| e.pane_id == PaneId::Terminal(1))
        .expect("pane 1 still listed (agent via cache)");
    assert!(pi.is_agent, "identity cache keeps it an agent");
    assert_eq!(pi.app.as_deref(), Some("pi"));

    // A pane that closed (absent from the snapshot) drops from the cache.
    rail.set_global_attention(global(vec![item(2, "Tab #1", "t2", remembered_done())]));
    let entries = rail.sidebar_entries();
    assert!(
        !entries.iter().any(|e| e.pane_id == PaneId::Terminal(1)),
        "closed pane no longer listed"
    );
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
        ..TabInfo::default()
    }]);
    let mut idle_agent = PaneAttention::default();
    idle_agent.source = Some(AttentionSource::ProgramStatus);
    idle_agent.detail.app = Some("pi".to_string());
    let pane = PaneInfo {
        id: 7,
        title: "terminal".to_string(),
        attention: idle_agent,
        ..PaneInfo::default()
    };
    rail.set_panes(PaneManifest {
        panes: [(0, vec![pane])].into_iter().collect(),
    });

    let entries = rail.sidebar_entries();
    assert_eq!(
        entries.len(),
        1,
        "idle agent appears without an attention item"
    );
    assert!(entries[0].is_agent);
    assert_eq!(entries[0].app.as_deref(), Some("pi"));
    assert_eq!(entries[0].status, AttentionStatus::Idle);
    assert_eq!(entries[0].tab_name, "Tab #1");

    let out = render::render(&mut rail, 39, 30);
    let plain = strip_ansi(&out);
    assert!(plain.contains("Agents (1)"));
    assert!(plain.contains("pi"));

    // A later PaneUpdate is authoritative for pane liveness.
    rail.set_panes(PaneManifest::default());
    assert!(
        rail.sidebar_entries().is_empty(),
        "closed panes leave the rail"
    );
}

/// The AGENTS count counts known agents; urgent non-agent panes join the
/// list without inflating the count.
#[test]
fn agent_count_is_honest() {
    let mut rail = rail_with(vec![
        item(
            1,
            "Tab #1",
            "t1",
            attention(
                AttentionStatus::Working,
                Some(AttentionSource::ProgramStatus),
                Some("pi"),
                "",
            ),
        ),
        item(
            2,
            "Tab #1",
            "t2",
            attention(
                AttentionStatus::Done,
                Some(AttentionSource::ProgramStatus),
                Some("pi"),
                "",
            ),
        ),
        // A non-agent failed command pane.
        item(
            3,
            "Tab #1",
            "cargo build",
            attention(AttentionStatus::Failed, None, None, ""),
        ),
    ]);
    let entries = rail.sidebar_entries();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries.iter().filter(|e: &&Entry| e.is_agent).count(), 2);

    let out = render::render(&mut rail, 39, 30);
    let plain: Vec<String> = rendered_lines(&out)
        .into_iter()
        .map(|l| strip_ansi(l))
        .collect();
    assert!(
        plain.iter().any(|l| l.contains("Agents (2)")),
        "count reflects known agents only"
    );
    let heading = plain
        .iter()
        .find(|line| line.contains("Agents (2)"))
        .unwrap();
    assert!(
        !heading.contains('─'),
        "heading has no trailing rule: {heading}"
    );
}

/// A blocked agent that finished an earlier task must show its live
/// needs-you state, not the stale remembered completion (the reported bug).
#[test]
fn blocked_after_done_shows_live_state() {
    let mut blocked_after_done = PaneAttention::default();
    blocked_after_done.status = AttentionStatus::NeedsYou;
    blocked_after_done.source = Some(AttentionSource::ProgramStatus);
    blocked_after_done.detail.app = Some("claude".to_string());
    blocked_after_done.remembered = Some(RememberedStatus {
        status: AttentionStatus::Done,
        text: String::new(),
        since_ms: 1,
    });

    let rail = rail_with(vec![item(1, "Tab #1", "t1", blocked_after_done)]);
    let entries = rail.sidebar_entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].status,
        AttentionStatus::NeedsYou,
        "live blocked state must win over the remembered completion"
    );

    // Working after a remembered done is the same rule.
    let mut working_after_done = PaneAttention::default();
    working_after_done.status = AttentionStatus::Working;
    working_after_done.source = Some(AttentionSource::ProgramStatus);
    working_after_done.detail.app = Some("claude".to_string());
    working_after_done.remembered = Some(RememberedStatus {
        status: AttentionStatus::Done,
        text: String::new(),
        since_ms: 1,
    });
    let rail = rail_with(vec![item(1, "Tab #1", "t1", working_after_done)]);
    assert_eq!(rail.sidebar_entries()[0].status, AttentionStatus::Working);
}

/// A remembered blocked record (e.g. a blocked subagent while the root task
/// keeps working) outranks the live working state.
#[test]
fn remembered_blocked_subagent_wins_over_working_root() {
    let mut attention = PaneAttention::default();
    attention.status = AttentionStatus::Working;
    attention.source = Some(AttentionSource::ProgramStatus);
    attention.detail.app = Some("claude".to_string());
    attention.remembered = Some(RememberedStatus {
        status: AttentionStatus::NeedsYou,
        text: String::new(),
        since_ms: 1,
    });
    let rail = rail_with(vec![item(1, "Tab #1", "t1", attention)]);
    assert_eq!(
        rail.sidebar_entries()[0].status,
        AttentionStatus::NeedsYou,
        "a remembered blocked record outranks live working"
    );
}

// ------------------------------------------------- constrained-space layout

fn agent(pane: u32, app: &str, status: AttentionStatus) -> (String, AttentionItem) {
    item(
        pane,
        "Tab #1",
        &format!("t{pane}"),
        attention(status, Some(AttentionSource::ProgramStatus), Some(app), ""),
    )
}

/// Every registered hit must sit on a rendered row that shows the thing it
/// activates: pane hits on a row naming the pane's agent (or the context row
/// directly above it), session hits on a row naming the session (or its
/// counts row directly below it).
fn assert_hits_on_matching_rows(rail: &Rail, plain: &[String], apps: &[(PaneId, &str)]) {
    for (row, _, _, hit) in &rail.hits {
        let line = &plain[*row];
        match hit {
            Hit::Item { pane_id, .. } => {
                let app = apps
                    .iter()
                    .find(|(id, _)| id == pane_id)
                    .map(|(_, app)| *app)
                    .expect("hit for a known pane");
                let below = plain.get(row + 1).map(String::as_str).unwrap_or("");
                assert!(
                    line.contains(app) || below.contains(app),
                    "hit row {row} does not show {app}: {line:?}"
                );
            }
            Hit::Session { name } => {
                let above = if *row > 0 { plain[row - 1].as_str() } else { "" };
                assert!(
                    line.contains(name.as_str()) || above.contains(name.as_str()),
                    "hit row {row} does not show session {name}: {line:?}"
                );
            }
        }
    }
}

/// At 10 rows the sessions panel has a single content row; the current
/// session (normally two rows) must collapse into it rather than vanish.
#[test]
fn small_height_keeps_current_session_visible() {
    let mut rail = rail_with(vec![agent(1, "pi", AttentionStatus::Working)]);
    rail.sessions[0].attention.counts.working = 1;
    rail.sessions.push(GlobalSessionAttention {
        name: "other".to_string(),
        is_current: false,
        attention: SessionAttention::default(),
    });

    let out = render::render(&mut rail, 10, 30);
    let plain: Vec<String> = rendered_lines(&out).into_iter().map(strip_ansi).collect();
    assert_eq!(plain.len(), 10);
    for line in &plain {
        assert_eq!(graphemes::display_width(line), 30, "{line:?}");
    }
    let sessions = plain
        .iter()
        .position(|l| l.contains("Sessions"))
        .expect("sessions header");
    let current = &plain[sessions + 1];
    assert!(current.contains("main"), "current session shown: {current}");
    assert!(current.contains("1 run"), "counts folded into the row: {current}");
    assert!(plain.iter().any(|l| l.contains("pi")), "agent still listed");
    assert_hits_on_matching_rows(&rail, &plain, &[(PaneId::Terminal(1), "pi")]);

    // Scrolling the one-row sessions panel reaches the other session too.
    rail.sessions_scroll = 99;
    let out = render::render(&mut rail, 10, 30);
    let plain: Vec<String> = rendered_lines(&out).into_iter().map(strip_ansi).collect();
    assert!(plain[sessions + 1].contains("other"), "{}", plain[sessions + 1]);
    let session_hit = rail
        .hits
        .iter()
        .find(|(_, _, _, hit)| matches!(hit, Hit::Session { .. }))
        .expect("other session clickable");
    assert_eq!(session_hit.0, sessions + 1);
}

/// When an agents panel has an odd row left over, the entry that does not
/// fit at full height is shown on one row and stays clickable.
#[test]
fn agent_entry_collapses_to_one_row_when_short_of_space() {
    let mut rail = rail_with(vec![
        agent(1, "alpha", AttentionStatus::NeedsYou),
        agent(2, "bravo", AttentionStatus::Failed),
        agent(3, "charlie", AttentionStatus::Working),
    ]);
    // 20 rows leaves five content rows in the agents panel.
    let out = render::render(&mut rail, 20, 30);
    let plain: Vec<String> = rendered_lines(&out).into_iter().map(strip_ansi).collect();
    assert_eq!(plain.len(), 20);
    let charlie = plain
        .iter()
        .position(|l| l.contains("charlie"))
        .expect("third agent shown in compact form");
    assert!(plain[charlie].contains('▸'), "glyph kept: {}", plain[charlie]);
    assert!(plain[charlie].contains("#1"), "location folded in: {}", plain[charlie]);
    assert!(plain[charlie + 1].starts_with('╰'), "compact row fills the last slot");
    assert_hits_on_matching_rows(
        &rail,
        &plain,
        &[
            (PaneId::Terminal(1), "alpha"),
            (PaneId::Terminal(2), "bravo"),
            (PaneId::Terminal(3), "charlie"),
        ],
    );
    assert!(rail.hits.iter().any(|(row, _, _, hit)| *row == charlie
        && matches!(
            hit,
            Hit::Item {
                pane_id: PaneId::Terminal(3),
                ..
            }
        )));
}

/// Below the boxed layout's minimum size the rail shows one row per agent,
/// with no chrome, and clicks still land on the right agent.
#[test]
fn compact_mode_lists_agents_without_chrome() {
    let mut rail = rail_with(vec![
        agent(1, "alpha", AttentionStatus::NeedsYou),
        agent(2, "bravo", AttentionStatus::Working),
        agent(3, "charlie", AttentionStatus::Done),
    ]);
    let out = render::render(&mut rail, 2, 10);
    let lines = rendered_lines(&out);
    assert_eq!(lines.len(), 2, "exactly `rows` lines");
    for line in &lines {
        assert_eq!(display_width(line), 10, "{line:?}");
    }
    let plain: Vec<String> = lines.iter().map(|l| strip_ansi(l)).collect();
    assert!(plain[0].starts_with("◉ alpha"), "{}", plain[0]);
    assert!(!plain.iter().any(|l| l.contains('│') || l.contains('╭')));
    assert_eq!(rail.hits.len(), 2, "only rendered rows are clickable");
    assert_hits_on_matching_rows(
        &rail,
        &plain,
        &[
            (PaneId::Terminal(1), "alpha"),
            (PaneId::Terminal(2), "bravo"),
            (PaneId::Terminal(3), "charlie"),
        ],
    );
    assert!(rail.handle_mouse(Mouse::LeftClick(1, 3)));

    // Wheel scrolling reaches the agent that did not fit (working sorts
    // below done, so it is last).
    assert!(!plain.iter().any(|l| l.contains("bravo")));
    rail.handle_mouse(Mouse::ScrollDown(5));
    let out = render::render(&mut rail, 2, 10);
    let plain: Vec<String> = rendered_lines(&out).into_iter().map(strip_ansi).collect();
    assert!(plain[1].contains("bravo"), "{}", plain[1]);
    assert_hits_on_matching_rows(
        &rail,
        &plain,
        &[
            (PaneId::Terminal(1), "alpha"),
            (PaneId::Terminal(2), "bravo"),
            (PaneId::Terminal(3), "charlie"),
        ],
    );

    // A narrow but tall pane also uses the compact layout.
    let out = render::render(&mut rail, 39, 11);
    let lines = rendered_lines(&out);
    assert_eq!(lines.len(), 39);
    assert!(lines.iter().all(|l| display_width(l) == 11));

    // Only a pane with no room at all renders nothing.
    assert!(render::render(&mut rail, 0, 30).is_empty());
    assert!(render::render(&mut rail, 5, 2).is_empty());
    assert!(rail.hits.is_empty());
}

// ------------------------------------------------------- status consistency

fn agent_row(rail: &mut Rail, app: &str) -> String {
    let out = render::render(rail, 39, 40);
    rendered_lines(&out)
        .into_iter()
        .map(strip_ansi)
        .find(|l| l.contains(app))
        .expect("agent label row")
}

/// A remembered failure displayed over live progress must not show the
/// live percentage or live text next to its ✗ glyph.
#[test]
fn hint_follows_displayed_status_not_live_progress() {
    let mut live = attention(
        AttentionStatus::Working,
        Some(AttentionSource::ProgramStatus),
        Some("claude"),
        "refactoring",
    );
    live.detail.progress = Some(42);
    live.remembered = Some(RememberedStatus {
        status: AttentionStatus::Failed,
        text: String::new(),
        since_ms: 1,
    });
    let mut rail = rail_with(vec![item(1, "Tab #1", "t1", live)]);
    assert_eq!(rail.sidebar_entries()[0].status, AttentionStatus::Failed);

    let out = render::render(&mut rail, 39, 40);
    let plain: Vec<String> = rendered_lines(&out).into_iter().map(strip_ansi).collect();
    let label = plain.iter().position(|l| l.contains("claude")).unwrap();
    assert!(plain[label - 1].contains('✗'), "{}", plain[label - 1]);
    assert!(plain[label].contains("claude · failed"), "{}", plain[label]);
    assert!(!out.contains("42%"), "no working progress beside ✗");
    assert!(!out.contains("refactoring"), "live working text not shown");
}

/// The remembered record's own text describes a remembered blocked state;
/// live detail is still used when the live status is the one displayed.
#[test]
fn remembered_text_describes_remembered_status() {
    let mut live = attention(
        AttentionStatus::Working,
        Some(AttentionSource::ProgramStatus),
        Some("claude"),
        "refactoring",
    );
    live.detail.progress = Some(42);
    live.remembered = Some(RememberedStatus {
        status: AttentionStatus::NeedsYou,
        text: "approve deploy".to_string(),
        since_ms: 1,
    });
    let mut rail = rail_with(vec![item(1, "Tab #1", "t1", live)]);
    let row = agent_row(&mut rail, "claude");
    assert!(row.contains("claude · approve deploy"), "{row}");

    let mut working = attention(
        AttentionStatus::Working,
        Some(AttentionSource::ProgramStatus),
        Some("pi"),
        "",
    );
    working.detail.progress = Some(42);
    let mut rail = rail_with(vec![item(1, "Tab #1", "t1", working)]);
    assert!(agent_row(&mut rail, "pi").contains("pi · 42%"));

    // Live text equal to the displayed label falls back to the hint.
    let mut blocked = attention(
        AttentionStatus::NeedsYou,
        Some(AttentionSource::ProgramStatus),
        Some("pi"),
        "needs you",
    );
    blocked.detail.kind = Some(BlockedKind::Permission);
    let mut rail = rail_with(vec![item(1, "Tab #1", "t1", blocked)]);
    assert!(agent_row(&mut rail, "pi").contains("pi · permission?"));
}

// ------------------------------------------------------------ sanitizing

/// Session, tab, pane and app names come from other programs; control
/// characters in them must never reach the terminal, and wide graphemes
/// must keep every line exactly `cols` wide.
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
    rail.sessions.push(GlobalSessionAttention {
        name: "se\nss\u{1b}[31m 漢字".to_string(),
        is_current: false,
        attention: SessionAttention::default(),
    });

    for (rows, cols) in [(39, 30), (39, 17), (10, 25), (4, 9)] {
        let out = render::render(&mut rail, rows, cols);
        let lines = rendered_lines(&out);
        assert_eq!(lines.len(), rows, "{rows}x{cols}: no injected line breaks");
        for line in &lines {
            assert_eq!(display_width(line), cols, "{rows}x{cols}: {line:?}");
        }
        assert!(!out.contains('\t') && !out.contains('\r') && !out.contains('\u{7}'));
        assert!(!out.contains('\u{9b}'), "C1 control stripped");
        for raw in ["\u{1b}[2J", "\u{1b}]0;", "\u{1b}[31m "] {
            assert!(!out.contains(raw), "{rows}x{cols}: escape {raw:?} leaked");
        }
    }

    let out = render::render(&mut rail, 39, 40);
    let plain = strip_ansi(&out);
    assert!(plain.contains("ev]0;xil agent"), "line break becomes a space");
    assert!(plain.contains("line1 line231m"), "{plain}");
    assert!(plain.contains("se ss[31m 漢字"));
    assert!(plain.contains("🦀 crab"));

    // Clicking the session still switches to its real name.
    assert!(rail.hits.iter().any(|(_, _, _, hit)| matches!(
        hit,
        Hit::Session { name } if name == "se\nss\u{1b}[31m 漢字"
    )));
}

// ------------------------------------------------------------ pane tags

/// A terminal and a plugin pane can share a numeric id; their duplicate
/// tags must still tell them apart.
#[test]
fn duplicate_tags_distinguish_terminal_and_plugin_panes() {
    let (session, terminal) = agent(3, "pi", AttentionStatus::Working);
    let mut plugin = terminal.clone();
    plugin.pane_id = PaneId::Plugin(3);
    let mut rail = rail_with(vec![(session.clone(), terminal), (session, plugin)]);

    let out = render::render(&mut rail, 39, 40);
    let plain = strip_ansi(&out);
    assert!(plain.contains("pi · p3"), "{plain}");
    assert!(plain.contains("pi · plugin 3"), "{plain}");
    assert_ne!(
        render::pane_tag(PaneId::Terminal(3)),
        render::pane_tag(PaneId::Plugin(3))
    );
}
