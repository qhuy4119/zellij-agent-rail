//! The right-click menu.
//!
//! A right click opens a menu for what is under the pointer: an agent, a
//! session, or the rail itself anywhere else. It is drawn over the rail's
//! own rows (`render::overlay_menu`), so it needs no further permission.
//! The menu remembers its target by identity, never by row, so a list that
//! changes underneath cannot redirect an action, and it closes when its
//! target goes away.
//!
//! Zellij sends a rail that cannot take focus neither keys nor clicks made
//! in other panes, so the menu also closes when the pointer leaves the
//! rail; otherwise it could stay open unnoticed.

use zellij_tile::prelude::*;

use crate::host::HostAction;
use crate::model::{entry_key, Entry, EntryKey, Hit, Rail, RailCommand, Section};

/// What a menu acts on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MenuTarget {
    Agent(EntryKey),
    /// A running session, the current one included.
    Session(String),
    /// No row in particular: actions on the whole rail.
    Rail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MenuAction {
    /// Jump to the agent, or switch to the session.
    Open,
    Seen,
    Mute,
    Watch,
    Preview,
    /// Rename the current session: the only one Zellij lets a plugin rename.
    Rename,
    /// Ask whether to end the session.
    AskEnd,
    /// Delete another session, or close the current one.
    End,
    Cancel,
    JumpUrgent,
    SeenAll,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Menu {
    pub target: MenuTarget,
    /// Pane row that was clicked; the menu opens next to it.
    pub anchor: usize,
    /// Index of the item under the pointer.
    pub hovered: Option<usize>,
    /// The menu is asking whether to end its session.
    pub confirming: bool,
}

/// Where the last frame drew the menu, borders included, and its items in
/// order, one per row below the top border.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuArea {
    pub top: usize,
    pub rows: usize,
    pub items: Vec<MenuAction>,
}

impl MenuArea {
    fn contains(&self, row: usize) -> bool {
        row >= self.top && row < self.top + self.rows
    }

    fn item_at(&self, row: usize) -> Option<usize> {
        row.checked_sub(self.top + 1)
            .filter(|index| *index < self.items.len())
    }

    pub fn overlaps(&self, top: usize, rows: usize) -> bool {
        self.top < top + rows && top < self.top + self.rows
    }
}

impl Rail {
    /// The open menu's items with their labels, in order.
    pub fn menu_items(&self) -> Vec<(MenuAction, &'static str)> {
        let Some(menu) = &self.menu else {
            return Vec::new();
        };
        match &menu.target {
            MenuTarget::Agent(key) => {
                let Some(entry) = self.menu_entry(key) else {
                    return Vec::new();
                };
                let mut items = vec![
                    (MenuAction::Open, "Jump to pane"),
                    (MenuAction::Seen, "Mark seen"),
                    (
                        MenuAction::Mute,
                        if entry.attention.is_muted() {
                            "Unmute"
                        } else {
                            "Mute"
                        },
                    ),
                    (
                        MenuAction::Watch,
                        if entry.attention.watched {
                            "Stop watching"
                        } else {
                            "Watch"
                        },
                    ),
                ];
                // Zellij cannot show a plugin pane in a live view.
                if self.preview_enabled && matches!(key.1, PaneId::Terminal(_)) {
                    let label = if self.previews(key) {
                        "Hide preview"
                    } else {
                        "Show preview"
                    };
                    items.push((MenuAction::Preview, label));
                }
                items
            }
            // "Cancel" takes the row the question was asked from, so a
            // double click there ends nothing.
            MenuTarget::Session(name) => {
                let current = *name == self.current_session;
                match (menu.confirming, current) {
                    (true, _) => vec![
                        (MenuAction::End, "Yes, end its programs"),
                        (MenuAction::Cancel, "Cancel"),
                    ],
                    (false, true) => vec![
                        (MenuAction::Rename, "Rename…"),
                        (MenuAction::AskEnd, "Close…"),
                    ],
                    (false, false) => vec![
                        (MenuAction::Open, "Switch to session"),
                        (MenuAction::AskEnd, "Delete…"),
                    ],
                }
            }
            MenuTarget::Rail => vec![
                (MenuAction::JumpUrgent, "Jump to most urgent"),
                (MenuAction::SeenAll, "Mark all seen"),
            ],
        }
    }

    pub fn menu_entry(&self, key: &EntryKey) -> Option<&Entry> {
        self.entries().iter().find(|e| entry_key(e) == *key)
    }

    /// The preview is on and `key` is the agent it follows.
    fn previews(&self, key: &EntryKey) -> bool {
        self.preview_on && !self.cursor_in_sessions() && self.selected.as_ref() == Some(key)
    }

    pub(crate) fn close_menu(&mut self) {
        self.menu = None;
        self.menu_area = None;
    }

    /// Close the menu once its target is no longer listed.
    pub(crate) fn close_stale_menu(&mut self) {
        let listed = match self.menu.as_ref().map(|menu| &menu.target) {
            None | Some(MenuTarget::Rail) => true,
            Some(MenuTarget::Agent(key)) => self.menu_entry(key).is_some(),
            Some(MenuTarget::Session(name)) => self.session_targets().contains(name),
        };
        if !listed {
            self.close_menu();
        }
    }

    /// A right click at `line`: open the menu of what is there. A click on
    /// the open menu itself changes nothing.
    pub(crate) fn open_menu(&mut self, line: isize, column: usize) {
        if self.permission_denied || self.outside_pane(line, column) {
            return;
        }
        let row = line as usize;
        if self.menu_area.as_ref().is_some_and(|a| a.contains(row)) {
            return;
        }
        let target = match self.hit_at(row, column) {
            Some(Hit::Item { session, pane_id }) => MenuTarget::Agent((session.clone(), *pane_id)),
            Some(Hit::Session { name }) => MenuTarget::Session(name.clone()),
            None => MenuTarget::Rail,
        };
        self.menu_area = None;
        self.menu = Some(Menu {
            target,
            anchor: row,
            hovered: None,
            confirming: false,
        });
    }

    pub(crate) fn hover_menu(&mut self, line: isize) {
        let hovered = usize::try_from(line)
            .ok()
            .and_then(|row| self.menu_area.as_ref()?.item_at(row));
        if let Some(menu) = &mut self.menu {
            menu.hovered = hovered;
        }
    }

    /// A left click while the menu is open: run the item clicked, or close
    /// the menu when the click is outside it. Such a click does nothing
    /// else, so dismissing the menu never jumps anywhere.
    pub(crate) fn click_menu(&mut self, line: isize) {
        let row = usize::try_from(line).ok();
        let (inside, action) = match (&self.menu_area, row) {
            (Some(area), Some(row)) => (
                area.contains(row),
                area.item_at(row).map(|index| area.items[index]),
            ),
            _ => (false, None),
        };
        match action {
            Some(MenuAction::AskEnd) => {
                if let Some(menu) = &mut self.menu {
                    menu.confirming = true;
                }
                // Until the question is drawn, no click may answer it.
                self.menu_area = None;
            }
            Some(action) => {
                let target = self.menu.take().map(|menu| menu.target);
                self.close_menu();
                if let Some(target) = target {
                    self.run_menu_action(action, target);
                }
            }
            None if inside => {}
            None => self.close_menu(),
        }
    }

    fn run_menu_action(&mut self, action: MenuAction, target: MenuTarget) {
        match (action, target) {
            (MenuAction::JumpUrgent, _) => self.run_command(RailCommand::JumpUrgent),
            (MenuAction::SeenAll, _) => self.run_command(RailCommand::SeenAll),
            (MenuAction::Open, MenuTarget::Session(name)) => self.activate(&Hit::Session { name }),
            (MenuAction::Rename, _) => self.pending.push(HostAction::StartRename),
            (MenuAction::End, MenuTarget::Session(name)) if name == self.current_session => {
                let switch_to = self
                    .session_targets()
                    .into_iter()
                    .find(|other| *other != name);
                self.pending
                    .push(HostAction::CloseOwnSession { name, switch_to });
            }
            (MenuAction::End, MenuTarget::Session(name)) => self.delete_session(&name),
            (action, MenuTarget::Agent(key)) => self.run_agent_action(action, key),
            _ => {}
        }
    }

    fn run_agent_action(&mut self, action: MenuAction, key: EntryKey) {
        let (session, pane_id) = key.clone();
        match action {
            MenuAction::Open => self.activate(&Hit::Item { session, pane_id }),
            MenuAction::Seen => self.pending.push(HostAction::MarkSeen { session, pane_id }),
            MenuAction::Mute => self
                .pending
                .push(HostAction::ToggleMute { session, pane_id }),
            MenuAction::Watch => self
                .pending
                .push(HostAction::ToggleWatch { session, pane_id }),
            MenuAction::Preview if self.previews(&key) => self.preview_on = false,
            MenuAction::Preview => {
                // The preview follows the keyboard cursor.
                if let Some(index) = self.entries().iter().position(|e| entry_key(e) == key) {
                    self.cursor_section = Section::Agents;
                    self.select(index);
                    self.preview_on = true;
                }
            }
            _ => {}
        }
    }
}
