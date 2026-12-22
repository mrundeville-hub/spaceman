//! `[settings]` and `[[rules]]` keys that pick one of a few named choices.

use serde::{Deserialize, Serialize};

/// How newly opened tiled windows split the workspace: `settings.layout`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LayoutMode {
    /// Binary space partition: each new window splits the active tile along its longer side.
    #[default]
    Dwindle,
    /// Side-by-side columns: each new window joins the active tile's split as a sibling.
    Columns,
    /// A strip of full-height columns wider than the display, scrolled to the focused one.
    Scrolling,
}

impl LayoutMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dwindle => "dwindle",
            Self::Columns => "columns",
            Self::Scrolling => "scrolling",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "dwindle" => Some(Self::Dwindle),
            "columns" => Some(Self::Columns),
            "scrolling" => Some(Self::Scrolling),
            _ => None,
        }
    }
}

/// Which release channel the in-app updater follows: `settings.update_channel`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    /// Public releases.
    #[default]
    Stable,
    /// A build of every merge to `dev`.
    Dev,
}

impl UpdateChannel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Dev => "dev",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "stable" => Some(Self::Stable),
            "dev" => Some(Self::Dev),
            _ => None,
        }
    }
}

/// How the Workspace HUD draws each workspace in its row: `settings.hud_style`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HudStyle {
    /// Each workspace as its layout, with an app icon in every tile; the current one larger.
    Layouts,
    /// Each workspace as its number and the icons of its apps.
    #[default]
    Icons,
}

impl HudStyle {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Layouts => "layouts",
            Self::Icons => "icons",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "layouts" => Some(Self::Layouts),
            "icons" => Some(Self::Icons),
            _ => None,
        }
    }
}

/// Where the Workspace HUD capsule sits on each display: `settings.hud_position`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HudPosition {
    /// Just above the bottom of the display, clear of the Dock.
    #[default]
    Bottom,
    /// Just below the top of the display, clear of the menu bar.
    Top,
}

impl HudPosition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bottom => "bottom",
            Self::Top => "top",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "bottom" => Some(Self::Bottom),
            "top" => Some(Self::Top),
            _ => None,
        }
    }
}

/// Whether Spaceman moves the pointer when an explicit focus action lands elsewhere:
/// `settings.mouse_follows_focus`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseFollowsFocus {
    /// Leave the pointer where it is.
    #[default]
    Off,
    /// Move the pointer to the focused window (or empty display) when it is on another display.
    Display,
    /// Move the pointer to the focused window (or empty display) whenever it is outside it.
    Window,
}

impl MouseFollowsFocus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Display => "display",
            Self::Window => "window",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "display" => Some(Self::Display),
            "window" => Some(Self::Window),
            _ => None,
        }
    }
}

/// How the menu bar icon looks: `settings.menu_bar_icon`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MenuBarIcon {
    /// One layout glyph and workspace label per display.
    #[default]
    Full,
    /// One glyph and label: the focused display's workspace.
    Compact,
    /// No menu bar icon; Settings stays a relaunch away.
    Off,
}

impl MenuBarIcon {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Compact => "compact",
            Self::Off => "off",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "compact" => Some(Self::Compact),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// A `route` rule's `windows` key: which of an app's new windows it routes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteWindows {
    /// Only the app's first window (the default without the key).
    First,
    /// Every new window of the matched app.
    All,
}

impl RouteWindows {
    /// The value as `config.toml` writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::All => "all",
        }
    }

    /// Parses `"first"` or `"all"`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        [Self::First, Self::All]
            .into_iter()
            .find(|windows| windows.as_str() == raw)
    }
}
