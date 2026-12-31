//! Attention-status and app-identity vocabulary shared by state and render.

use zellij_tile::prelude::*;

/// Priority of a status for aggregation and sorting (higher wins).
pub fn status_rank(status: &AttentionStatus) -> u8 {
    match status {
        AttentionStatus::NeedsYou => 7,
        AttentionStatus::Failed => 6,
        AttentionStatus::Done => 5,
        AttentionStatus::Working => 4,
        AttentionStatus::NewOutput => 3,
        AttentionStatus::Quiet => 2,
        AttentionStatus::Idle => 0,
    }
}

/// Frames of the animated working glyph, one per second.
pub const SPINNER: [&str; 4] = ["◐", "◓", "◑", "◒"];

/// Glyph for a status. `frame` animates the working glyph.
pub fn status_glyph(status: AttentionStatus, frame: usize) -> &'static str {
    match status {
        AttentionStatus::NeedsYou => "●",
        AttentionStatus::Failed => "×",
        AttentionStatus::Done => "✓",
        AttentionStatus::Working => SPINNER[frame % SPINNER.len()],
        AttentionStatus::Quiet => "◌",
        AttentionStatus::NewOutput => "✚",
        AttentionStatus::Idle => "○",
    }
}

/// Glyph for a session whose attention state is not known: it is running
/// but did not answer the cross-session attention query.
pub const UNKNOWN_GLYPH: &str = "·";

/// Glyph shown in place of the status of an agent whose attention the user
/// muted in Zellij.
pub const MUTED_GLYPH: &str = "⊘";

/// Short human label for a status.
pub fn status_label(status: &AttentionStatus) -> &'static str {
    match status {
        AttentionStatus::NeedsYou => "needs you",
        AttentionStatus::Failed => "failed",
        AttentionStatus::Done => "done",
        AttentionStatus::Working => "working",
        AttentionStatus::Quiet => "quiet",
        AttentionStatus::NewOutput => "new output",
        AttentionStatus::Idle => "idle",
    }
}

/// Known agent programs, which get their own icon and colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppKind {
    Claude,
    Pi,
    Codex,
    OpenCode,
    Gemini,
    /// An agent that reports its status but is not one of the above.
    Other,
    /// A pane that reports no status of its own (e.g. a failed command).
    Pane,
}

impl AppKind {
    pub fn of(app: Option<&str>) -> AppKind {
        let Some(app) = app else {
            return AppKind::Pane;
        };
        let name = app.trim().to_ascii_lowercase();
        let first = name.split([' ', '-', '_', '/']).next().unwrap_or("");
        match first {
            "claude" => AppKind::Claude,
            "pi" => AppKind::Pi,
            "codex" => AppKind::Codex,
            "opencode" => AppKind::OpenCode,
            "gemini" | "agy" | "antigravity" => AppKind::Gemini,
            _ => AppKind::Other,
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            AppKind::Claude => "✻",
            AppKind::Pi => "π",
            AppKind::Codex => "⊙",
            AppKind::OpenCode => "▣",
            AppKind::Gemini => "✦",
            AppKind::Other | AppKind::Pane => "•",
        }
    }
}
