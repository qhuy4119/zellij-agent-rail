# zellij-agent-rail

A persistent sidebar rail for [Zellij](https://zellij.dev) 0.46+ that shows,
at a glance, which pane — in which tab, in which session — is working, done,
failed, or waiting for you. Click a row to jump there, switching sessions if
needed.

Unlike `multiplexer-sidebar` (which polls `list-sessions`/`list-panes`/`ps`
every 2–5 seconds as an external process), this is a **native Zellij wasm
plugin driven entirely by push events**:

| Data | Source |
|---|---|
| Pane/tab state | `TabUpdate`, `PaneUpdate` events |
| Agent status (working / blocked / done / failed) | `PaneAttentionChanged`, `GlobalAttentionUpdate` events — Zellij's own attention system, fed by the **OSC 7501** protocol that Claude Code (≥ 2.1.295), Pi (≥ 1.1.0), Codex, Crush, OpenCode 2.1+ and others emit natively |
| Other sessions + their counts | `GlobalAttentionUpdate` (cross-session, machine-wide) |
| Jumping | `FocusTerminalPane` / `FocusPluginPane` / `FocusSessionPane` / `SwitchSession` |
| Marking seen | `MarkSessionPaneSeen` |

Zero polling, zero subprocesses, zero blocking host calls on any event path.
One wasm runs on Linux and Windows alike.

## Build

Requires Rust with the `wasm32-wasip1` target:

```sh
rustup target add wasm32-wasip1   # not needed on Arch system rust: it ships the target
cargo build --release --target wasm32-wasip1
# → target/wasm32-wasip1/release/zellij-agent-rail.wasm
```

> Note: Zellij plugins are **command-style wasm** (a binary crate exporting a
> WASI `_start` entry). Do not add `[lib] crate-type = ["cdylib"]` — that
> produces a reactor module (`_initialize`) that Zellij cannot load.

## Install

```sh
mkdir -p ~/.config/zellij/plugins
cp target/wasm32-wasip1/release/zellij-agent-rail.wasm \
   ~/.config/zellij/plugins/agent-rail.wasm
cp layouts/agent-rail.kdl ~/.config/zellij/layouts/
```

Windows (PowerShell): same paths under `%USERPROFILE%\.config\zellij\`.
The wasm artifact is identical on both platforms — build once, copy the same
file.

## Use

```sh
zellij --layout agent-rail
```

Or fold the `new_tab_template` block from `layouts/agent-rail.kdl` into
your `layouts/default.kdl` so every tab gets the rail.

On first load, focus the rail pane and approve the two permissions it
requests (`ReadApplicationState`, `ChangeApplicationState`). They are
recorded per absolute wasm path in `~/.cache/zellij/permissions.kdl`.

| Glyph | Meaning |
|---|---|
| `◉` | needs you (permission prompt, question, notification, bell) |
| `✗` | failed (non-zero exit / error) |
| `✓` | done |
| `▸` | working |
| `✚` | new output while you were elsewhere |
| `◌` | gone quiet |
| `·` | idle |

Mouse: click a row to jump (tab row → tab, pane row → pane, session row →
session). Scroll over Sessions or Agents to move that list. Jumping marks the pane seen.
While the pointer moves over the Agents list, its row order is held so a
status change cannot slide a different row under your click.

If you deny the permissions, the rail says so; focus it and reload the
plugin (or restart the session) to be asked again.

### Keyboard

The rail accepts these pipe messages:

| Message | Action |
|---|---|
| `jump-urgent` | jump to the most urgent entry in any session (needs you → failed → done) |
| `rail-next` / `rail-prev` | move the cursor down / up the Agents list |
| `rail-open` | jump to the entry under the cursor |

Bind them in `config.kdl` with `MessagePlugin`. The plugin location (and
any configuration block) must match the layout's exactly, otherwise Zellij
starts a new rail instance instead of messaging the existing ones:

```kdl
keybinds {
    shared_except "locked" {
        bind "Alt u" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "jump-urgent"
            }
        }
        bind "Alt J" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-next"
            }
        }
        bind "Alt K" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-prev"
            }
        }
        bind "Alt O" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-open"
            }
        }
    }
}
```

With the `new_tab_template` layout every tab has its own rail and the
message reaches all of them; only the rail in the active tab acts, so each
tab keeps its own cursor.

To drive the cursor with `j`/`k`/`↓`/`↑`/`Enter` directly, set
`selectable "true"` in the plugin's configuration so the rail pane stays
focusable after permissions are granted (it is skipped by focus cycling
otherwise):

```kdl
plugin location="file:~/.config/zellij/plugins/agent-rail.wasm" {
    selectable "true"
}
```

## Agents

No hooks, no wrappers, no setup: Claude Code ≥ 2.1.295 and Pi ≥ 1.1.0 report
`working / blocked / done / error` to Zellij through OSC 7501, which this rail
displays as-is. Current-session agents stay listed while idle using Zellij's
pane inventory, even when the attention snapshot omits them. Other emitters
(Codex, Crush, Copilot CLI, Qwen Code, goose, …) work the same way. Programs
that don't emit anything still surface through Zellij's bell/notification/
prompt-marker detection.

## Status / roadmap

- [x] Event-driven rendering, cross-session jump, click navigation
- [x] Keyboard navigation (j/k + Enter, `MessagePlugin` keybinds, jump-to-urgent)
- [ ] Live pane preview (`SetLiveView`)
- [ ] Working spinner (`Timer`)
- [ ] Exited-session list (`SessionUpdate` resurrectable sessions)

## License

MIT
