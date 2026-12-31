mod host;
mod menu;
mod model;
mod palette;
mod render;
mod status;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use zellij_tile::prelude::*;

use crate::model::{Config, Rail};

#[derive(Default)]
struct AttentionRail {
    state: Rail,
}

impl AttentionRail {
    /// Perform the queued host actions, feeding replies back to the state,
    /// which may queue further actions. Returns whether a reply changed the
    /// view.
    fn flush_host_actions(&mut self) -> bool {
        if let Some(names) = self.state.take_new_names() {
            host::save_agent_names(&names);
        }
        let mut redraw = false;
        while !self.state.pending.is_empty() {
            for action in std::mem::take(&mut self.state.pending) {
                if let Some(reply) = host::perform(action) {
                    redraw |= self.state.handle_reply(reply, host::now_ms());
                }
            }
        }
        redraw
    }
}

impl ZellijPlugin for AttentionRail {
    fn load(&mut self, configuration: BTreeMap<String, String>) {
        let config = Config::parse(&configuration);
        let permissions = config.permissions();
        let events = config.event_types();
        self.state.configure(config);
        self.state.known_names = host::load_agent_names();
        self.state.own_plugin_id = Some(get_plugin_ids().plugin_id);
        // Stay selectable until permissions are granted, otherwise the
        // permission prompt cannot be focused to approve it.
        set_selectable(true);
        request_permission(&permissions);
        subscribe(&events);
    }

    fn update(&mut self, event: Event) -> bool {
        let redraw = self.state.handle_event(event, host::now_ms());
        self.flush_host_actions() || redraw
    }

    fn pipe(&mut self, pipe_message: PipeMessage) -> bool {
        let redraw = match &pipe_message.source {
            PipeSource::Cli(pipe_id) => {
                self.state
                    .handle_cli_pipe(&pipe_message.name, pipe_id, host::now_ms())
            }
            _ => self.state.handle_pipe(&pipe_message.name, host::now_ms()),
        };
        self.flush_host_actions() || redraw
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
