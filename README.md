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
| Every running session, exited sessions | `SessionUpdate` |
| Colours | `ModeUpdate` (your Zellij theme) |
| Jumping, resurrecting | `FocusTerminalPane` / `FocusPluginPane` / `FocusSessionPane` / `SwitchSession` |
| Marking seen | `MarkSessionPaneSeen` |

Zero polling, zero subprocesses, zero blocking host calls on any event path.
The rail redraws only when what it shows changes, and arms a timer only while
something on screen changes with time (the working spinner, elapsed times)
and its tab is visible. One wasm runs on Linux and Windows alike.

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

## What it shows

```text
 Sessions
 ● larder                  ◆2     the session you are in, on a soft band
 ◐ kilnworks               ◆1
 · dotfiles                       running; its attention state is unknown
 exited
 ↺ old-project                    click to resurrect
──────────────────────────────
 Agents                     3
 ✻ claude    #2         4m ●
   permission?                    what it is waiting for, or its task
 π pi        larder    now ◐
 ⊙ codex     #1         2h ✓
                                  hint row in tall panes
```

**Sessions** lists every running Zellij session, the one you are in first.
The dot is the session's most urgent status; the `◆n` count is how many of
its agents are active (needs you, failed, done or working), coloured by the
most urgent. A `·` dot means the session is running but did not answer
Zellij's cross-session attention query in time, so its state is unknown.
Exited sessions that Zellij can resurrect are listed under **exited**.

**Agents** lists one row per agent, most urgent first: the app's icon and
name, where it is (the tab in this session, the session name for others),
the time since its status last changed, and its status. A second, muted row
shows what it needs (`permission?`, `exit 1`) or the task it reports. Panes
that report no status of their own appear only while they need attention
(e.g. a failed command). The focused pane's row has a soft band.

| Glyph | Meaning |
|---|---|
| `●` | needs you (permission prompt, question, notification, bell) |
| `×` | failed (non-zero exit / error) |
| `✓` | done |
| `◐` | working (animated) |
| `✚` | new output while you were elsewhere |
| `◌` | gone quiet |
| `○` | idle |
| `·` | session state unknown |

Known apps get their own icon and colour: `✻` Claude Code, `π` Pi, `⊙` Codex,
`▣` OpenCode, `✦` Gemini/Antigravity; other agents show `•`.

Colours come from your Zellij theme, in dark and light themes alike; status
colours follow `attention.tray_badge_colors` when you set them. Until the
theme is known the rail uses the terminal's 16 colours.

A section that does not fit shows a thin scrollbar on its right edge. In a
pane fewer than 8 rows tall the rail lists only agents, one row each; in a
pane narrower than 12 columns it becomes a strip of status glyphs.

Mouse: click a session to switch to it (or resurrect it), click an agent to
jump to its pane, switching tab or session as needed; jumping marks the pane
seen. Scroll over Sessions or Agents to move that list. While the pointer
moves over the Agents list, its row order is held so a status change cannot
slide a different row under your click.

If you deny the permissions, the rail says so; focus it and reload the
plugin (or restart the session) to be asked again.

## Keyboard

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

Zellij delivers a `MessagePlugin` keybind to every running rail whose
location and configuration match, and starts a new floating instance only
when none matches. With the `new_tab_template` layout every tab has its own
rail, so all of them receive the message; only the rail in the active tab
acts on it, so each tab keeps its own cursor. Keybinds reach the rails of
the session you are in.

The cursor is a band over an agent row. To drive it with
`j`/`k`/`↓`/`↑`/`Enter` directly, set
`selectable "true"` in the plugin's configuration so the rail pane stays
focusable after permissions are granted (it is skipped by focus cycling
otherwise):

```kdl
plugin location="file:~/.config/zellij/plugins/agent-rail.wasm" {
    selectable "true"
}
```

The Agents section starts at a fixed row: Sessions take 55% of the rail's
height by default. Set `sessions_percent` (20–80) to change the split:

```kdl
plugin location="file:~/.config/zellij/plugins/agent-rail.wasm" {
    sessions_percent "40"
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

### Claude Code on Windows

On Windows, Claude Code does not report its state to Zellij: it reports only
after Zellij answers its capability probe, and that answer does not get back
through ConPTY (`claude --debug` logs `programStatus=no (probe: no reply to
OSC 7501 ; ?)`). `contrib/claude-zellij-status.py` sends the same reports from
Claude Code hooks. Copy it to `~/.claude/hooks/` and add to
`~/.claude/settings.json`:

```json
"hooks": {
  "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py working"}]}],
  "PostToolUse":      [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py working"}]}],
  "PermissionRequest":[{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py blocked"}]}],
  "Notification":     [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py notify"}]}],
  "Stop":             [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py done"}]}],
  "StopFailure":      [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py error"}]}],
  "SessionEnd":       [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py clear"}]}]
}
```

The script does nothing outside Zellij or off Windows.

## Status / roadmap

- [x] Event-driven rendering, cross-session jump, click navigation
- [x] Keyboard navigation (j/k + Enter, `MessagePlugin` keybinds, jump-to-urgent)
- [x] Theme-matched colours, working spinner, elapsed times
- [x] Every running session (`SessionUpdate`), exited-session list with resurrect
- [ ] Live pane preview (`SetLiveView`)

## License

MIT
