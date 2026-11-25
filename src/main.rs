mod host;
mod model;
mod palette;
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
        self.state.selectable = configuration
            .get("selectable")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
        self.state.sessions_percent = configuration
            .get("sessions_percent")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map(|percent| percent.clamp(20, 80));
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
            // pane/tab manifests keep idle agents visible without polling;
            // SessionUpdate lists sessions that did not answer the attention
            // query, and exited ones.
            EventType::GlobalAttentionUpdate,
            EventType::PaneAttentionChanged,
            EventType::TabUpdate,
            EventType::PaneUpdate,
            EventType::SessionUpdate,
            EventType::ModeUpdate,
            EventType::Visible,
            EventType::PermissionRequestResult,
            EventType::Mouse,
            EventType::Key,
            EventType::Timer,
        ]);
    }

    fn update(&mut self, event: Event) -> bool {
        let redraw = self.state.handle_event(event, host::now_ms());
        self.flush_host_actions();
        redraw
    }

    fn pipe(&mut self, pipe_message: PipeMessage) -> bool {
        let redraw = self.state.handle_pipe(&pipe_message.name, host::now_ms());
        self.flush_host_actions();
        redraw
    }

    fn render(&mut self, rows: usize, cols: usize) {
        let out = self.state.frame(rows, cols, host::now_ms());
        self.flush_host_actions();
        // No trailing newline: the frame already fills exactly `rows` lines,
        // and an extra one would scroll the first row out of view.
        print!("{out}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
}

register_plugin!(AttentionRail);
