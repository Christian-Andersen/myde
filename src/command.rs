//! Named commands: the single vocabulary shared by keybindings, `:` and `M-x`.

/// A parameterless editor action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Save,
    WriteQuit,
    Quit,
    ForceQuit,
    SplitRows,
    SplitCols,
    ClosePane,
    NextPane,
    Palette,
    Symbols,
    Git,
    About,
}

impl Command {
    pub(crate) const ALL: &'static [Self] = &[
        Self::Save,
        Self::WriteQuit,
        Self::Quit,
        Self::ForceQuit,
        Self::SplitRows,
        Self::SplitCols,
        Self::ClosePane,
        Self::NextPane,
        Self::Palette,
        Self::Symbols,
        Self::Git,
        Self::About,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::WriteQuit => "write-quit",
            Self::Quit => "quit",
            Self::ForceQuit => "quit!",
            Self::SplitRows => "split",
            Self::SplitCols => "vsplit",
            Self::ClosePane => "close-pane",
            Self::NextPane => "next-pane",
            Self::Palette => "palette",
            Self::Symbols => "symbols",
            Self::Git => "git",
            Self::About => "about",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Save => "Write the current buffer to disk",
            Self::WriteQuit => "Write, then quit when the write succeeds",
            Self::Quit => "Quit, refusing if there are unsaved changes",
            Self::ForceQuit => "Quit and discard unsaved changes",
            Self::SplitRows => "Split the active pane horizontally",
            Self::SplitCols => "Split the active pane vertically",
            Self::ClosePane => "Close the active pane",
            Self::NextPane => "Focus the next pane",
            Self::Palette => "Run a command by name",
            Self::Symbols => "List the symbols of the current file",
            Self::Git => "Show the git status of the repository",
            Self::About => "Show the build and configuration summary",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|command| command.name() == name)
    }
}
