mod host;
mod model;
mod render;
mod status;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use zellij_tile::prelude::*;

use crate::model::Rail;

#[derive(Default)]
struct AttentionRail {
    state: Rail,
    /// From the `selectable` configuration key: keep the pane focusable
    /// after permissions are granted so j/k/Enter reach it.
    selectable: bool,
}

impl AttentionRail {
    fn flush_host_actions(&mut self) {
        for action in self.state.pending.drain(..) {
            host::perform(action);
        }
    }
}

impl ZellijPlugin for AttentionRail {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        self.selectable = configuration
            .get("selectable")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
        self.state.own_plugin_id = Some(get_plugin_ids().plugin_id);
        // Stay selectable until permissions are granted, otherwise the
        // permission prompt cannot be focused to approve it.
        set_selectable(true);
        request_permission(&[
            PermissionType::ReadApplicationState,
            PermissionType::ChangeApplicationState,
        ]);
        subscribe(&[
            // Attention comes from global snapshots and pane deltas; local
            // pane/tab manifests also keep idle agents visible without polling.
            EventType::GlobalAttentionUpdate,
            EventType::PaneAttentionChanged,
            EventType::TabUpdate,
            EventType::PaneUpdate,
            EventType::PermissionRequestResult,
            EventType::Mouse,
            EventType::Key,
            EventType::Timer,
        ]);
    }

    fn update(&mut self, event: Event) -> bool {
        let redraw = match event {
            Event::PermissionRequestResult(status) => match status {
                PermissionStatus::Granted => {
                    self.state.permission_denied = false;
                    if !self.selectable {
                        // The rail is glance-and-click; keep it out of focus
                        // cycling so pane navigation skips it.
                        set_selectable(false);
                    }
                    true
                }
                PermissionStatus::Denied => {
                    // Stays selectable so the user can focus it to reload.
                    self.state.permission_denied = true;
                    true
                }
            },
            Event::GlobalAttentionUpdate(global) => {
                self.state.set_global_attention(global);
                true
            }
            Event::PaneAttentionChanged(pane_id, attention) => {
                self.state.update_pane_attention(pane_id, attention);
                true
            }
            Event::TabUpdate(tabs) => {
                self.state.set_tabs(tabs);
                true
            }
            Event::PaneUpdate(panes) => {
                self.state.set_panes(panes);
                true
            }
            Event::Mouse(mouse) => self.state.handle_mouse(mouse),
            Event::Key(key) => self.state.handle_key(&key),
            Event::Timer(_) => self.state.on_timer(),
            _ => false,
        };
        self.flush_host_actions();
        redraw
    }

    fn pipe(&mut self, pipe_message: PipeMessage) -> bool {
        let redraw = self.state.handle_pipe(&pipe_message.name);
        self.flush_host_actions();
        redraw
    }

    fn render(&mut self, rows: usize, cols: usize) {
        let out = render::render(&mut self.state, rows, cols);
        // No trailing newline: the render already fills exactly `rows`
        // lines, and an extra one would scroll the header out of view.
        print!("{out}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
}

register_plugin!(AttentionRail);
