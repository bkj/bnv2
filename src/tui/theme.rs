//! Adaptive dark & light TUI color palette and semantic styles.

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub mode: ThemeMode,
    pub bg: Color,
    pub surface: Color,
    pub panel: Color,
    pub selection: Color,
    pub selection_inactive: Color,
    pub fg: Color,
    pub fg_muted: Color,
    pub fg_dim: Color,
    pub border: Color,
    pub border_focus: Color,
    pub accent: Color,
    pub alarm: Color,
    pub warn: Color,
    pub ok: Color,
    pub star: Color,
    pub kb_badge: Color,
}

impl Theme {
    pub fn from_env() -> Self {
        match std::env::var("BN_THEME")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "light" => Self::light(),
            _ => Self::dark(),
        }
    }

    pub fn dark() -> Self {
        Self {
            mode: ThemeMode::Dark,
            bg: Color::Rgb(17, 20, 26),
            surface: Color::Rgb(24, 28, 36),
            panel: Color::Rgb(33, 39, 51),
            selection: Color::Rgb(42, 54, 82),
            selection_inactive: Color::Rgb(31, 36, 48),
            fg: Color::Rgb(226, 232, 240),
            fg_muted: Color::Rgb(148, 163, 184),
            fg_dim: Color::Rgb(100, 116, 139),
            border: Color::Rgb(45, 53, 68),
            border_focus: Color::Rgb(129, 161, 247),
            accent: Color::Rgb(129, 161, 247),
            alarm: Color::Rgb(244, 102, 108),
            warn: Color::Rgb(234, 179, 80),
            ok: Color::Rgb(92, 196, 130),
            star: Color::Rgb(238, 184, 72),
            kb_badge: Color::Rgb(100, 210, 200),
        }
    }

    pub fn light() -> Self {
        Self {
            mode: ThemeMode::Light,
            bg: Color::Rgb(248, 249, 251),
            surface: Color::Rgb(255, 255, 255),
            panel: Color::Rgb(235, 239, 245),
            selection: Color::Rgb(214, 226, 252),
            selection_inactive: Color::Rgb(232, 236, 244),
            fg: Color::Rgb(24, 32, 45),
            fg_muted: Color::Rgb(86, 97, 115),
            fg_dim: Color::Rgb(124, 136, 154),
            border: Color::Rgb(214, 220, 230),
            border_focus: Color::Rgb(59, 102, 214),
            accent: Color::Rgb(59, 102, 214),
            alarm: Color::Rgb(198, 42, 49),
            warn: Color::Rgb(176, 112, 14),
            ok: Color::Rgb(36, 134, 72),
            star: Color::Rgb(194, 128, 12),
            kb_badge: Color::Rgb(13, 128, 123),
        }
    }

    pub fn toggled(&self) -> Self {
        match self.mode {
            ThemeMode::Dark => Self::light(),
            ThemeMode::Light => Self::dark(),
        }
    }

    pub fn area_color(&self, name: &str) -> Color {
        match (self.mode, name) {
            (ThemeMode::Dark, "blue") => Color::Rgb(116, 160, 252),
            (ThemeMode::Dark, "amber") => Color::Rgb(235, 180, 68),
            (ThemeMode::Dark, "green") => Color::Rgb(96, 196, 132),
            (ThemeMode::Dark, "rose") => Color::Rgb(240, 122, 152),
            (ThemeMode::Dark, "violet") => Color::Rgb(176, 146, 252),
            (ThemeMode::Dark, "teal") => Color::Rgb(74, 196, 188),
            (ThemeMode::Dark, "orange") => Color::Rgb(244, 148, 86),
            (ThemeMode::Dark, _) => Color::Rgb(148, 163, 184),

            (ThemeMode::Light, "blue") => Color::Rgb(46, 98, 216),
            (ThemeMode::Light, "amber") => Color::Rgb(176, 110, 0),
            (ThemeMode::Light, "green") => Color::Rgb(34, 132, 70),
            (ThemeMode::Light, "rose") => Color::Rgb(198, 52, 92),
            (ThemeMode::Light, "violet") => Color::Rgb(114, 76, 206),
            (ThemeMode::Light, "teal") => Color::Rgb(13, 126, 120),
            (ThemeMode::Light, "orange") => Color::Rgb(196, 84, 16),
            (ThemeMode::Light, _) => Color::Rgb(95, 110, 133),
        }
    }

    pub fn text(&self) -> Style {
        Style::default().fg(self.fg)
    }

    pub fn muted(&self) -> Style {
        Style::default().fg(self.fg_muted)
    }

    pub fn dim(&self) -> Style {
        Style::default().fg(self.fg_dim)
    }

    pub fn bold(&self) -> Style {
        Style::default().fg(self.fg).add_modifier(Modifier::BOLD)
    }

    pub fn selected(&self, focused: bool) -> Style {
        Style::default()
            .bg(if focused {
                self.selection
            } else {
                self.selection_inactive
            })
            .fg(self.fg)
    }

    pub fn border_style(&self, focused: bool) -> Style {
        Style::default().fg(if focused {
            self.border_focus
        } else {
            self.border
        })
    }

    pub fn tab_active(&self) -> Style {
        Style::default()
            .bg(self.accent)
            .fg(self.bg)
            .add_modifier(Modifier::BOLD)
    }

    pub fn tab_inactive(&self) -> Style {
        Style::default().fg(self.fg_muted)
    }
}
