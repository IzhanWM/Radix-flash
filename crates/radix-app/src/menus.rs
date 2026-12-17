//! The window's menu bar and keyboard shortcuts (Swift `RadixCommands`).
//! Menus and shortcuts produce the same [`Command`]s, so each command has
//! one shortcut definition, shown in its menu item.

use eframe::egui;
use egui::{Key, KeyboardShortcut, Modifiers};

/// Something a menu item or its shortcut asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    ExportSnapshot,
    ImportSnapshot,
    CompareScans,
    Rescan,
    RescanEntireScan,
    StopScan,
    AddSelectionToPile,
    ReviewPile,
    UndoPile,
    RedoPile,
    SearchCurrentContents,
    SearchEntireScan,
    ShowSunburst,
    ShowTreemap,
    ToggleInspector,
    Back,
    Forward,
    GoToPath,
    GoToParent,
    ZoomIntoSelection,
    BackToScanRoot,
    Settings,
    About,
}

const COMMAND: Modifiers = Modifiers::COMMAND;
const COMMAND_SHIFT: Modifiers = Modifiers {
    alt: false,
    ctrl: false,
    shift: true,
    mac_cmd: false,
    command: true,
};
const COMMAND_CONTROL: Modifiers = Modifiers {
    alt: false,
    ctrl: true,
    shift: false,
    mac_cmd: false,
    command: true,
};

impl Command {
    /// Swift `RadixCommands`' shortcut for the command, if it has one.
    /// Shift variants come first so ⇧⌘R is not taken as ⌘R.
    fn shortcut(self) -> Option<KeyboardShortcut> {
        let shortcut = |modifiers, key| Some(KeyboardShortcut::new(modifiers, key));
        match self {
            Self::Rescan => shortcut(COMMAND, Key::R),
            Self::RescanEntireScan => shortcut(COMMAND_SHIFT, Key::R),
            Self::StopScan => shortcut(COMMAND, Key::Period),
            Self::AddSelectionToPile => shortcut(COMMAND_SHIFT, Key::L),
            Self::UndoPile => shortcut(COMMAND, Key::Z),
            Self::RedoPile => shortcut(COMMAND_SHIFT, Key::Z),
            Self::SearchCurrentContents => shortcut(COMMAND, Key::F),
            Self::SearchEntireScan => shortcut(COMMAND_SHIFT, Key::F),
            Self::ToggleInspector => shortcut(COMMAND_CONTROL, Key::I),
            Self::Back => shortcut(COMMAND, Key::OpenBracket),
            Self::Forward => shortcut(COMMAND, Key::CloseBracket),
            Self::GoToPath => shortcut(COMMAND_SHIFT, Key::G),
            Self::GoToParent => shortcut(COMMAND, Key::ArrowUp),
            Self::ZoomIntoSelection => shortcut(COMMAND, Key::ArrowDown),
            Self::Settings => shortcut(COMMAND, Key::Comma),
            Self::ExportSnapshot => shortcut(COMMAND_SHIFT, Key::E),
            Self::ImportSnapshot => shortcut(COMMAND_SHIFT, Key::I),
            Self::CompareScans => shortcut(COMMAND_SHIFT, Key::D),
            Self::ReviewPile
            | Self::ShowSunburst
            | Self::ShowTreemap
            | Self::BackToScanRoot
            | Self::About => None,
        }
    }
}

/// Every command with a shortcut, most modifiers first.
const SHORTCUT_COMMANDS: [Command; 18] = [
    Command::ToggleInspector,
    Command::ExportSnapshot,
    Command::ImportSnapshot,
    Command::CompareScans,
    Command::RescanEntireScan,
    Command::AddSelectionToPile,
    Command::RedoPile,
    Command::SearchEntireScan,
    Command::GoToPath,
    Command::Rescan,
    Command::StopScan,
    Command::UndoPile,
    Command::SearchCurrentContents,
    Command::GoToParent,
    Command::ZoomIntoSelection,
    Command::Back,
    Command::Forward,
    Command::Settings,
];

/// Takes this frame's command shortcuts out of the input, in order.
pub fn consume_shortcuts(ctx: &egui::Context) -> Vec<Command> {
    ctx.input_mut(|input| {
        SHORTCUT_COMMANDS
            .iter()
            .filter(|command| {
                command
                    .shortcut()
                    .is_some_and(|shortcut| input.consume_shortcut(&shortcut))
            })
            .copied()
            .collect()
    })
}

/// What the menus enable.
#[derive(Clone, Copy, Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct MenuState {
    pub has_scan: bool,
    pub is_scanning: bool,
    pub has_selection: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub shows_inspector: bool,
    pub shows_treemap: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// The menu bar; returns the chosen command.
pub fn menu_bar(ui: &mut egui::Ui, state: MenuState) -> Option<Command> {
    let mut chosen = None;
    egui::MenuBar::new().ui(ui, |ui| {
        let mut item = |ui: &mut egui::Ui, title: &str, command: Command, enabled: bool| {
            let mut button = egui::Button::new(title);
            if let Some(shortcut) = command.shortcut() {
                button = button.shortcut_text(ui.ctx().format_shortcut(&shortcut));
            }
            if ui.add_enabled(enabled, button).clicked() {
                chosen = Some(command);
            }
        };
        let explorable = state.has_scan && !state.is_scanning;
        ui.menu_button("File", |ui| {
            item(
                ui,
                "Import Snapshot…",
                Command::ImportSnapshot,
                !state.is_scanning,
            );
            item(ui, "Export Snapshot…", Command::ExportSnapshot, explorable);
            ui.separator();
            item(ui, "Compare Scans…", Command::CompareScans, !state.is_scanning);
            ui.separator();
            item(ui, "Rescan Current Folder", Command::Rescan, explorable);
            item(ui, "Rescan Entire Scan", Command::RescanEntireScan, explorable);
            item(ui, "Stop Scan", Command::StopScan, state.is_scanning);
            ui.separator();
            item(
                ui,
                "Add to Discard Pile",
                Command::AddSelectionToPile,
                state.has_selection,
            );
            item(ui, "Review Discard Pile…", Command::ReviewPile, state.has_scan);
            ui.separator();
            item(ui, "Settings…", Command::Settings, true);
        });
        ui.menu_button("Edit", |ui| {
            item(ui, "Undo", Command::UndoPile, state.can_undo);
            item(ui, "Redo", Command::RedoPile, state.can_redo);
            ui.separator();
            item(
                ui,
                "Search Current Contents",
                Command::SearchCurrentContents,
                state.has_scan,
            );
            item(
                ui,
                "Search Entire Scan",
                Command::SearchEntireScan,
                state.has_scan,
            );
        });
        ui.menu_button("View", |ui| {
            // The current chart's item is disabled, like a checked item.
            item(
                ui,
                "Sunburst",
                Command::ShowSunburst,
                state.has_scan && state.shows_treemap,
            );
            item(
                ui,
                "Treemap",
                Command::ShowTreemap,
                state.has_scan && !state.shows_treemap,
            );
            ui.separator();
            let inspector = if state.shows_inspector {
                "Hide Inspector"
            } else {
                "Show Inspector"
            };
            item(ui, inspector, Command::ToggleInspector, true);
        });
        ui.menu_button("Navigate", |ui| {
            item(ui, "Back", Command::Back, state.can_go_back);
            item(ui, "Forward", Command::Forward, state.can_go_forward);
            ui.separator();
            item(ui, "Go to Path…", Command::GoToPath, explorable);
            item(ui, "Go to Parent", Command::GoToParent, state.has_scan);
            ui.separator();
            item(
                ui,
                "Zoom Into Selection",
                Command::ZoomIntoSelection,
                state.has_selection,
            );
            item(ui, "Back to Scan Root", Command::BackToScanRoot, state.has_scan);
        });
        ui.menu_button("Help", |ui| {
            item(ui, "About Radix Flash", Command::About, true);
        });
    });
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shortcut_is_listed_once_and_shift_variants_come_first() {
        let all = [
            Command::ExportSnapshot,
            Command::ImportSnapshot,
            Command::CompareScans,
            Command::Rescan,
            Command::RescanEntireScan,
            Command::StopScan,
            Command::AddSelectionToPile,
            Command::ReviewPile,
            Command::UndoPile,
            Command::RedoPile,
            Command::SearchCurrentContents,
            Command::SearchEntireScan,
            Command::ShowSunburst,
            Command::ShowTreemap,
            Command::ToggleInspector,
            Command::Back,
            Command::Forward,
            Command::GoToPath,
            Command::GoToParent,
            Command::ZoomIntoSelection,
            Command::BackToScanRoot,
            Command::Settings,
            Command::About,
        ];
        for command in all {
            let listed = SHORTCUT_COMMANDS
                .iter()
                .filter(|listed| **listed == command)
                .count();
            assert_eq!(listed, usize::from(command.shortcut().is_some()), "{command:?}");
        }
        let position = |command| SHORTCUT_COMMANDS.iter().position(|listed| *listed == command);
        assert!(position(Command::RescanEntireScan) < position(Command::Rescan));
        assert!(position(Command::RedoPile) < position(Command::UndoPile));
        assert!(position(Command::SearchEntireScan) < position(Command::SearchCurrentContents));
    }
}
