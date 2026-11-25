//! Colours for the rail.
//!
//! Every colour the rail draws comes from a `Palette` of semantic roles:
//! normal text, one muted colour for everything secondary, a faint rule,
//! two background bands (current row, keyboard cursor), the status colours
//! and the per-app identity colours. Colour carries meaning only for status
//! and app identity; everything else is text or muted.
//!
//! The palette is derived from the Zellij theme (`ModeInfo.style.colors`) so
//! it matches the user's dark or light theme. Until the theme is known the
//! rail uses the terminal's own 16-colour palette, which adapts to any
//! background by construction.
//!
//! Colours are stored as SGR parameter strings (`"38;2;r;g;b"`, `"91"`), so
//! the renderer can combine them into one escape sequence per span.

use zellij_tile::prelude::*;

use crate::status::AppKind;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Palette {
    /// Foreground for primary text (names).
    pub text: String,
    /// Foreground for everything secondary: headers, locations, ages, hints.
    pub muted: String,
    /// Foreground for the section rule and the scrollbar track.
    pub rule: String,
    /// Background of the current session's row. `None` leaves the row on
    /// the terminal background (the name is still bold).
    pub band: Option<String>,
    /// Background of the keyboard cursor's rows, one step stronger than
    /// `band`.
    pub cursor: String,
    pub working: String,
    pub needs: String,
    pub failed: String,
    pub done: String,
    pub new_output: String,
    pub claude: String,
    pub pi: String,
    pub codex: String,
    pub opencode: String,
    pub gemini: String,
}

impl Default for Palette {
    fn default() -> Self {
        Palette::ansi()
    }
}

impl Palette {
    /// The terminal's own 16-colour palette.
    pub fn ansi() -> Palette {
        Palette {
            text: "39".into(),
            muted: "90".into(),
            rule: "90".into(),
            band: None,
            cursor: "100".into(),
            working: "93".into(),
            needs: "91".into(),
            failed: "91".into(),
            done: "92".into(),
            new_output: "96".into(),
            claude: "33".into(),
            pi: "35".into(),
            codex: "36".into(),
            opencode: "32".into(),
            gemini: "34".into(),
        }
    }

    /// Roles derived from a Zellij theme. The bands blend the theme's
    /// background toward its foreground just far enough to be visible, so
    /// they stay soft on both dark and light themes and on low-contrast
    /// themes alike.
    pub fn from_styling(styling: &Styling) -> Palette {
        let text_style = styling.text_unselected;
        let fg = rgb_of(text_style.base);
        let bg = rgb_of(text_style.background);
        let (band, band_t) = visible_blend(bg, fg, bg, 0.08);
        let (cursor, _) = visible_blend(bg, fg, band, band_t + 0.08);
        Palette {
            text: fg_param(text_style.base),
            muted: rgb_fg(mix(bg, fg, 0.55)),
            rule: rgb_fg(mix(bg, fg, 0.22)),
            band: Some(rgb_bg(band)),
            cursor: rgb_bg(cursor),
            working: fg_param(text_style.emphasis_0),
            needs: fg_param(styling.exit_code_error.base),
            failed: fg_param(styling.exit_code_error.base),
            done: fg_param(styling.exit_code_success.base),
            new_output: fg_param(text_style.emphasis_1),
            claude: fg_param(text_style.emphasis_0),
            pi: fg_param(text_style.emphasis_3),
            codex: fg_param(text_style.emphasis_1),
            opencode: fg_param(text_style.emphasis_2),
            gemini: fg_param(styling.multiplayer_user_colors.player_2),
        }
    }

    /// Apply per-status colours the user configured for Zellij's attention
    /// badges, so the rail agrees with the rest of Zellij's attention UI.
    pub fn with_badge_colors(mut self, colors: &[(AttentionStatus, [u8; 3])]) -> Palette {
        for (status, [r, g, b]) in colors {
            let param = rgb_fg((*r, *g, *b));
            match status {
                AttentionStatus::Working => self.working = param,
                AttentionStatus::NeedsYou => self.needs = param,
                AttentionStatus::Failed => self.failed = param,
                AttentionStatus::Done => self.done = param,
                AttentionStatus::NewOutput => self.new_output = param,
                AttentionStatus::Quiet | AttentionStatus::Idle => {}
            }
        }
        self
    }

    /// Foreground for a status glyph.
    pub fn status(&self, status: AttentionStatus) -> &str {
        match status {
            AttentionStatus::NeedsYou => &self.needs,
            AttentionStatus::Failed => &self.failed,
            AttentionStatus::Done => &self.done,
            AttentionStatus::Working => &self.working,
            AttentionStatus::NewOutput => &self.new_output,
            AttentionStatus::Quiet | AttentionStatus::Idle => &self.muted,
        }
    }

    /// Foreground for an app's icon and name.
    pub fn app(&self, kind: AppKind) -> &str {
        match kind {
            AppKind::Claude => &self.claude,
            AppKind::Pi => &self.pi,
            AppKind::Codex => &self.codex,
            AppKind::OpenCode => &self.opencode,
            AppKind::Gemini => &self.gemini,
            AppKind::Other => &self.text,
            AppKind::Pane => &self.muted,
        }
    }
}

type Rgb = (u8, u8, u8);

fn rgb_fg((r, g, b): Rgb) -> String {
    format!("38;2;{r};{g};{b}")
}

fn rgb_bg((r, g, b): Rgb) -> String {
    format!("48;2;{r};{g};{b}")
}

fn fg_param(color: PaletteColor) -> String {
    match color {
        PaletteColor::Rgb(rgb) => rgb_fg(rgb),
        PaletteColor::EightBit(n) => format!("38;5;{n}"),
    }
}

pub(crate) fn mix(from: Rgb, to: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let channel = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    (
        channel(from.0, to.0),
        channel(from.1, to.1),
        channel(from.2, to.2),
    )
}

pub(crate) fn luminance((r, g, b): Rgb) -> f32 {
    (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)) / 255.0
}

/// Smallest blend of `bg` toward `fg`, starting at `start`, that differs
/// visibly in brightness from `against`. Returns the colour and the blend
/// factor used.
fn visible_blend(bg: Rgb, fg: Rgb, against: Rgb, start: f32) -> (Rgb, f32) {
    const MIN_STEP: f32 = 0.04;
    const MAX_T: f32 = 0.45;
    let mut t = start;
    loop {
        let color = mix(bg, fg, t);
        if (luminance(color) - luminance(against)).abs() >= MIN_STEP || t >= MAX_T {
            return (color, t);
        }
        t += 0.02;
    }
}

/// RGB for a theme colour. Eight-bit colours use the xterm palette; the
/// first 16 entries are the conventional defaults, since the real values
/// belong to the terminal and are not knowable here.
pub(crate) fn rgb_of(color: PaletteColor) -> Rgb {
    match color {
        PaletteColor::Rgb(rgb) => rgb,
        PaletteColor::EightBit(n) => xterm_rgb(n),
    }
}

fn xterm_rgb(n: u8) -> Rgb {
    const BASE: [Rgb; 16] = [
        (0, 0, 0),
        (205, 0, 0),
        (0, 205, 0),
        (205, 205, 0),
        (0, 0, 238),
        (205, 0, 205),
        (0, 205, 205),
        (229, 229, 229),
        (127, 127, 127),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (92, 92, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    match n {
        0..=15 => BASE[n as usize],
        16..=231 => {
            let i = n - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (level(i / 36), level((i / 6) % 6), level(i % 6))
        }
        _ => {
            let v = 8 + (n - 232) * 10;
            (v, v, v)
        }
    }
}
