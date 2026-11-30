//! Refined dark terminal palette for the DRAKON TUI.
//!
//! Graphite background, muted secondary text, and a restrained teal accent.

use ratatui::style::{Color, Modifier, Style};

/// Graphite primary background.
pub const BG: Color = Color::Rgb(20, 22, 26);
/// Slightly elevated surface (cards, code blocks, popups, input box).
pub const SURFACE: Color = Color::Rgb(28, 31, 37);
/// Subtle highlight for selected rows in palettes/lists.
pub const SELECTION: Color = Color::Rgb(38, 44, 54);
/// Subtle border color.
pub const BORDER: Color = Color::Rgb(54, 60, 72);
/// Focused / active border accent.
pub const BORDER_ACTIVE: Color = Color::Rgb(45, 212, 191);

/// Primary foreground text.
pub const TEXT: Color = Color::Rgb(226, 232, 240);
/// Muted secondary text (metadata, timestamps, hints).
pub const MUTED: Color = Color::Rgb(138, 147, 165);
/// Dim text (rules, line numbers, subtle dividers).
pub const DIM: Color = Color::Rgb(88, 96, 112);

/// Primary teal accent.
pub const ACCENT: Color = Color::Rgb(45, 212, 191);
/// Secondary cyan for headings / links.
pub const CYAN: Color = Color::Rgb(103, 232, 249);
/// Success green.
pub const SUCCESS: Color = Color::Rgb(74, 222, 128);
/// Warning / running amber.
pub const WARNING: Color = Color::Rgb(251, 191, 36);
/// Error / denied red.
pub const ERROR: Color = Color::Rgb(248, 113, 113);

/// Syntax highlighting colors.
pub const SYN_KEYWORD: Color = Color::Rgb(192, 132, 252);
pub const SYN_STRING: Color = Color::Rgb(134, 239, 172);
pub const SYN_COMMENT: Color = Color::Rgb(100, 110, 128);
pub const SYN_NUMBER: Color = Color::Rgb(253, 186, 116);
pub const SYN_TYPE: Color = Color::Rgb(103, 232, 249);

pub fn base() -> Style {
    Style::default().bg(BG).fg(TEXT)
}

pub fn surface() -> Style {
    Style::default().bg(SURFACE).fg(TEXT)
}

pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn accent_bold() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

pub fn border() -> Style {
    Style::default().fg(BORDER)
}

pub fn border_active() -> Style {
    Style::default().fg(BORDER_ACTIVE)
}
