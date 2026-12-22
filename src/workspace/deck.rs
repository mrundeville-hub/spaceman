//! How a workspace shows its tiles on its display.

/// How a workspace arranges its tiles on screen. The split tree is the same in
/// every mode; a mode only decides how its tiles are projected onto the display.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum DeckMode {
    /// Tiles share the display along the split tree.
    #[default]
    Split,
    /// Fullscreen Layout: every tile fills the display and the focused one is
    /// in front.
    Monocle,
    /// `layout = "scrolling"`: tiles are columns of a strip wider than the display.
    /// Never stored: [`super::Workspaces::deck`] reads it from the config.
    Strip,
}

impl DeckMode {
    pub(crate) const fn from_fullscreen(enabled: bool) -> Self {
        if enabled { Self::Monocle } else { Self::Split }
    }

    pub(crate) const fn is_monocle(self) -> bool {
        matches!(self, Self::Monocle)
    }

    pub(crate) const fn is_split(self) -> bool {
        matches!(self, Self::Split)
    }

    pub(crate) const fn is_strip(self) -> bool {
        matches!(self, Self::Strip)
    }

    #[must_use]
    pub(crate) const fn toggled(self) -> Self {
        match self {
            Self::Split | Self::Strip => Self::Monocle,
            Self::Monocle => Self::Split,
        }
    }

    /// Edits of the split (reorder, resize, balance) only make sense while the
    /// split is what the display shows.
    pub(crate) fn require_split(self, verb: &str) -> Result<(), String> {
        match self {
            Self::Split => Ok(()),
            Self::Monocle => Err(format!(
                "Exit Fullscreen Layout before {verb} the split layout"
            )),
            Self::Strip => Err(format!(
                "The scrolling layout is one row of columns: {verb} it this way does nothing"
            )),
        }
    }
}
