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
| Current session's name | `SessionUpdate` (its current-session entry) |
| Every running session | `SessionUpdate`, refreshed by a `GetSessionList` read (see below) |
| Colours | `ModeUpdate` (your Zellij theme) |
| Jumping | `FocusTerminalPane` / `FocusPluginPane` / `FocusSessionPane` / `SwitchSession` |
| Marking seen, muting, watching | `MarkSessionPaneSeen` / `MarkAllSeen` / `ToggleSessionPaneMute` / `ToggleSessionPaneWatch` |
| Deleting, closing, renaming a session | `KillSessions`, `DeleteDeadSession`, `SwitchSession`, `SwitchToMode` |
| Live preview of an agent (opt-in) | `SetLiveView`, `LiveViewStateChanged` |

Zero polling and zero subprocesses. Apart from ending a session,
which only a confirmed key press or menu click does, the one blocking host call on an event
path is a synchronous session-list read (`GetSessionList`, covered by the
`ReadApplicationState` permission): Zellij's `SessionUpdate` lists other
sessions only as of the last such read, so the rail makes
one when permissions are granted, when its tab becomes visible, when the
set of sessions in the attention snapshot changes, and after it switches to
a session. Only a rail whose tab is visible reads, at most
once every 3 seconds; the result reaches every rail of the session. A rail
in a hidden tab keeps every update but rebuilds its list only when shown.
Zellij sends tab and pane updates only to the tab on screen, so a hidden
rail follows the active tab and the other rails from `SessionUpdate`.
The rail redraws only when what it shows changes. It arms a timer only for
the next time-based change: the working spinner, an elapsed time or a
session-list read waiting out that interval while its tab is visible, and
the end of a hover freeze, a delete question's expiry or a bottom-row
message's expiry whenever one is pending, even in a hidden tab.
One wasm runs on Linux and Windows alike.

The rail keeps one file, `agent-names.tsv` in the plugin's own folder under
Zellij's cache directory: the app name of each agent it has seen, by session
and pane. Zellij starts a new rail each time you attach to a session and
does not repeat the name of an agent you have already looked at.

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

The tests run natively: `cargo test`. On Linux the `zellij-tile` dependency
tree builds OpenSSL bindings for the host target, so install `pkg-config`
and the OpenSSL headers first (`libssl-dev` on Debian and Ubuntu); the wasm
build does not need them.

## Install

Linux:

```sh
mkdir -p ~/.config/zellij/plugins ~/.config/zellij/layouts
cp target/wasm32-wasip1/release/zellij-agent-rail.wasm \
   ~/.config/zellij/plugins/agent-rail.wasm
cp layouts/agent-rail.kdl ~/.config/zellij/layouts/
```

Windows does not use `~/.config/zellij`: Zellij keeps its configuration and
layouts in `%APPDATA%\Zellij\config` (layouts in its `layouts` folder), its
plugin directory is `%APPDATA%\Zellij\data\plugins`, and its cache is
`%LOCALAPPDATA%\Zellij\cache`. `zellij setup --check` prints the directories
your Zellij actually uses (`[CONFIG DIR]`, `[LAYOUT DIR]`, `[PLUGIN DIR]`,
`[CACHE DIR]`), including any override with `--config-dir` or
`ZELLIJ_CONFIG_DIR`. From the repository root in PowerShell:

```powershell
$config  = "$env:APPDATA\Zellij\config"
$plugins = "$env:APPDATA\Zellij\data\plugins"
New-Item -ItemType Directory -Force "$config\layouts", $plugins | Out-Null
Copy-Item target\wasm32-wasip1\release\zellij-agent-rail.wasm "$plugins\agent-rail.wasm"
Copy-Item layouts\agent-rail.kdl "$config\layouts\"
# Point the layout at the wasm's real path; ~/.config/zellij is the Linux location.
$wasm = "$plugins\agent-rail.wasm" -replace '\\', '/'
(Get-Content "$config\layouts\agent-rail.kdl") -replace 'file:~/.config/zellij/plugins/agent-rail.wasm', "file:$wasm" |
    Set-Content "$config\layouts\agent-rail.kdl"
```

The shipped layout loads `file:~/.config/zellij/plugins/agent-rail.wasm`, so
on Windows its `plugin location` must name the wasm's actual absolute path,
written with forward slashes, e.g.
`file:C:/Users/you/AppData/Roaming/Zellij/data/plugins/agent-rail.wasm`. The
last two lines above do that. Every other place that names the plugin — a
`MessagePlugin` keybind in `config.kdl`, a `plugin location` you add to your
own layouts — must use the same string, or Zellij treats it as a different
plugin. The permissions you approve on first load are recorded per absolute
wasm path in `permissions.kdl` in the cache directory:
`~/.cache/zellij/permissions.kdl` on Linux,
`%LOCALAPPDATA%\Zellij\cache\permissions.kdl` on Windows.

One wasm file serves both platforms: build it once, on either, and copy the
same file. (Builds on different machines differ in a few bytes, and either
one runs on both.)

## Use

```sh
zellij --layout agent-rail
```

To name the new session, use `zellij -s NAME -n agent-rail`: combined with
`--session`, `--layout` adds the layout as a tab to that session instead,
and fails when it is not running.

Or fold the `new_tab_template` block from `layouts/agent-rail.kdl` into
your `layouts/default.kdl` so every tab gets the rail.

On first load, focus the rail pane and approve the two permissions it
requests (`ReadApplicationState`, `ChangeApplicationState`; two more when
the [live preview](#live-preview) is enabled). They are recorded per
absolute wasm path in `permissions.kdl` (see [Install](#install) for its
location on each platform).

## What it shows

```text
 Sessions
 ● larder                  ◆2     the session you are in, on a soft band
 ◐ kilnworks               ◆1
 · dotfiles                       running; its attention state is unknown
 · scratch     delete? y/n        after d, waiting for y
──────────────────────────────
 Agents                     3
 ✻ claude    #2         4m ●
   needs approval                 what it is waiting for, or its task
 π pi        larder    now ◐
 ⊙ codex     #1         2h ✓
   watching                       a watched pane with nothing else to say
                                  hint row in tall panes
```

**Sessions** lists every running Zellij session, the one you are in first.
The dot is the session's most urgent status; the `◆n` count is how many of
its agents are active (needs you, failed, done or working), coloured by the
most urgent. A `·` dot means the session is running but did not answer
Zellij's cross-session attention query in time, so its state is unknown.
Exited sessions are not listed; Zellij's session manager can resurrect them.

**Agents** lists one row per agent, most urgent first and, within a status,
the most recent status change first (looking at a finished agent, which turns
it idle, does not count as a change). Each row shows the app's icon and name, where it is (the tab in this session, the session name for others),
the time since its status last changed, and its status. A second, muted row
shows what it needs, as Zellij words it (`needs approval`, `has a question`),
or the task it reports, or
`watching` when a Zellij watch is armed on the pane and there is nothing
else to say. An idle agent in the session you are in shows the message
(else the title) it last reported, so several agents of one app can be
told apart; Zellij does not share that text for other sessions' idle
agents. Panes that report no status of their own appear only while
they need attention (e.g. a failed command). The focused pane's row has a
soft band.

A pane you muted in Zellij is never treated as urgent: a muted agent stays
listed among the idle ones with `⊘` in place of its status, and `jump-urgent`
skips it; a muted pane that is not an agent is not listed. When Zellij's
attention tracking is turned off, an empty Agents list says
`attention disabled`.

| Glyph | Meaning |
|---|---|
| `●` | needs you (permission prompt, question, notification, bell) |
| `×` | failed (non-zero exit / error) |
| `✓` | done |
| `◐` | working (animated) |
| `✚` | new output while you were elsewhere |
| `◌` | gone quiet |
| `○` | idle |
| `⊘` | muted (shown in place of the status) |
| `·` | session state unknown |

Known apps get their own icon and colour: `✻` Claude Code, `π` Pi, `⊙` Codex,
`▣` OpenCode, `✦` Gemini/Antigravity; other agents show `•`.

Colours come from your Zellij theme, in dark and light themes alike; status
colours follow `attention.tray_badge_colors` when you set them. Until the
theme is known the rail uses the terminal's 16 colours.

A section that does not fit shows a thin scrollbar on its right edge. In a
pane fewer than 8 rows tall the rail lists only agents, one row each; in a
pane narrower than 12 columns it becomes a strip of status glyphs: a
numbered glyph per running session, a rule, and an
app icon and status glyph per agent. Both small layouts show the keyboard
cursor and keep it in view. The one-row-per-agent layout has no sessions,
so there the cursor stays in the Agents list.

A failed action (a session that could not be deleted) is reported on the
bottom row in the needs-you colour for 10 seconds.

Mouse: click a session to switch to it, click an agent to
jump to its pane, switching tab or session as needed; jumping marks the pane
seen. Scroll over Sessions or Agents to move that list. While the pointer
moves over the Agents list, its rows hold still: the order and each row's
height stay as drawn, and an agent that disappears leaves a blank,
unclickable gap, so a status change cannot slide a different row under your
click. The list settles 1.5 s after the pointer stops or as soon as it
leaves.

Right-click opens a menu for what is under the pointer:

| Right-click on | Menu |
|---|---|
| an agent | jump to its pane, mark seen, mute / unmute, watch / stop watching, and show / hide preview when [enabled](#live-preview) |
| the session you are in | rename it, or close it (asks first) |
| another session | switch to it, or delete it (asks first) |
| anywhere else | jump to the most urgent agent, mark all seen |

Click an item to run it. A click outside the menu only closes it, and it
also closes when you scroll or the pointer leaves the rail. The menu needs a
pane at least 12 columns wide and tall enough for its items. It is available
while the rail is not focusable, which is the default: with
`selectable "true"` Zellij opens its own pane menu on a right click instead.

**Rename…** starts Zellij's own rename prompt in the tab bar. It starts with
the current name, so delete that first, then type and press Enter. Zellij applies the name whenever that
prompt is left, so with custom keybinds make sure the `renamesession` mode
has `bind "Esc" { UndoRenameSession; SwitchToMode "Normal"; }` to cancel.
Zellij lets a plugin rename only the session it runs in; to rename another
session, switch to it first.

**Delete…** ends the session with everything running in it and removes its
saved state. **Close…** moves you to another session, if there is one, and
then ends the one you were in; if no other session is ready, or you do not
arrive there within 5 seconds, the session is kept. Its saved state stays, so it can be resurrected if
Zellij had saved it: Zellij saves a session periodically, so one closed
shortly after it started may be gone.

If you deny the permissions, the rail says so; focus it and reload the
plugin (or restart the session) to be asked again.

## Keyboard

The keyboard cursor is a band over a row of either list, Sessions or
Agents. Each list keeps its own cursor; only the one in the list you are
in is drawn. The cursor follows its session or agent when the list changes,
and moves to a neighbouring row when that row goes away.

The rail accepts these pipe messages, and the keys in the second column
while it has focus (see below):

| Message | Key | Action |
|---|---|---|
| `jump-urgent` | `u` | jump to the most urgent entry in any session (needs you → failed → done) |
| `next-urgent` | `n` | jump to the next urgent entry (needs you, failed or done) in list order, after the cursor's entry or else after the focused pane, wrapping around; repeat it to visit each in turn. It skips the focused pane while another urgent entry exists and does nothing when nothing is urgent |
| `rail-section` | `Tab` | move the cursor between Sessions and Agents |
| `rail-next` / `rail-prev` | `j` `k` `↓` `↑` | move the cursor down / up the list it is in. |
| `rail-open` | `Enter` | on an agent: jump to it. On a session: switch to it; nothing on the session you are in |
| `rail-seen` | `s` | mark the cursor's agent seen without going to it |
| `rail-seen-all` | `S` | mark every pane seen, in this session and in every other session that answered Zellij's attention query |
| `rail-mute` | `m` | mute or unmute the cursor's agent in Zellij |
| `rail-watch` | `w` | arm or disarm a Zellij watch on the cursor's agent |
| `rail-preview` | `p` | show or hide a live preview of the cursor's agent (needs `preview "true"`, see [Live preview](#live-preview)) |
| — | `d` | delete the session under the cursor (asks first, see below) |

Marking an agent seen makes Zellij hide its current status: a `working` or
`needs you` status until the agent next reports, a done or failed one for
good. Zellij still keeps the status the agent last reported, and the rail
shows that remembered status, so right after `rail-seen`, jumping to the
agent or `rail-seen-all` its row still shows `●`, `◐`, `✓` or `×`, while its
session's row, which counts only current statuses, can show `○`. Marking it
seen again once its current status is idle (a second `rail-seen` or jump)
makes Zellij forget the remembered status: the row then shows `○`, or leaves
the list if it is not an agent or is in another session. `rail-seen-all` never forgets
remembered statuses. A muted agent shows `⊘` and is never
treated as urgent. A watch makes Zellij report the pane when its command
finishes, exits or goes quiet; it stays armed until you turn it off.

Deleting ends a session, with everything running in it, and removes its
saved state, so it cannot be resurrected. With the cursor on a session other
than the one you are in, `d` puts `delete? y/n` on its row; `y` deletes it.
Any other key, a cursor move, a mouse click, switching away from the rail's
tab, or 5 seconds without an answer cancels. If Zellij cannot delete it, the
row stays and the error is shown on the bottom row. Deleting has no pipe
message: the `d` key needs `selectable "true"`, and without it the
right-click menu deletes instead.

Bind the messages in `config.kdl` with `MessagePlugin`. The plugin location (and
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
        bind "Alt n" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "next-urgent"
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
        bind "Alt T" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-section"
            }
        }
        bind "Alt Y" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-seen"
            }
        }
        bind "Alt A" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-seen-all"
            }
        }
        bind "Alt M" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-mute"
            }
        }
        bind "Alt W" {
            MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
                name "rail-watch"
            }
        }
    }
}
```

Zellij delivers a `MessagePlugin` keybind to every running rail whose
location and configuration match, in every tab, shown or not, and starts a
new instance only when none matches. With the `new_tab_template` layout
every tab has its own rail, so all of them receive the message; only one
acts on it: the rail in the active tab (the one with the lowest pane id if
the tab has several), so each tab keeps its own cursor. In a tab without a
rail (one opened from another layout), the lowest-id rail of the session
still carries out `jump-urgent`, `next-urgent` and `rail-seen-all`; the
commands that use the cursor do nothing there, since no cursor is on
screen. Keybinds reach the rails of the
session you are in. With several clients attached to one session and
looking at different tabs, a command that needs no cursor (`jump-urgent`,
`next-urgent`, `rail-seen-all`) may run once per client.

The same messages can be sent from a shell; the location (and
`--plugin-configuration`, for a configured rail) must match the layout's in
the same way:

```sh
zellij pipe --plugin file:~/.config/zellij/plugins/agent-rail.wasm --name jump-urgent
zellij pipe --plugin file:~/.config/zellij/plugins/agent-rail.wasm \
    --plugin-configuration "preview=true" --name rail-preview
```

On Windows `--plugin` takes the layout's `file:C:/…` location. When stdin
is not a terminal, `zellij pipe` also sends the end of stdin as a second
message; the rail acts once per `zellij pipe` command.

The rails tell each other apart by plugin location only, so all rails of a
session are assumed to share one configuration block. A rail with a
different configuration is a different `MessagePlugin` target (a keybind
reaches only the rails whose configuration it matches), which this
arbitration does not account for.

To use the keys in the table directly (and `d`, which has no pipe
message), set `selectable "true"` in the plugin's configuration so the rail
pane stays focusable after permissions are granted (it is skipped by focus
cycling otherwise). The hint row then lists the keys for the list the
cursor is in:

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

Values outside 20–80 are clamped. A value the rail cannot understand
(`selectable` or `preview` other than `true` or `false`, a
`sessions_percent` that is not a number) is reported on the rail's bottom
row, in the needs-you colour, and the default is used. Keys the rail does
not know are ignored.

### Live preview

The rail can show a live, view-only picture of the agent under the
Agents cursor. It is off unless you enable it:

```kdl
plugin location="file:~/.config/zellij/plugins/agent-rail.wasm" {
    preview "true"
}
```

With `preview "true"` the rail asks for two more permissions,
`ReadPaneContents` and `WriteToStdin`, so Zellij asks you again. Zellij's
live-view call requires both, even for a view that never sends input. The
rail only views: every preview it asks for is view-only, it never sends
keys or mouse input to the agent's pane, and it never lets Zellij resize
that pane to fit the preview (Zellij's default would shrink the agent's
pane to the rail's width). Without the key the default two permissions
are unchanged, and `p` only says that the preview is not enabled.

`p` (or the `rail-preview` message) turns the preview on or off. It takes
the bottom of the rail, under a line naming the agent and its pane, and
follows the cursor from agent to agent. The agent's pane is not scaled: the
preview shows its left columns, as many as the rail is wide, and its last
rows. It is shown only in the full layout, when the pane is at least 11
rows tall; it disappears while the cursor is in Sessions and while the
rail's tab is hidden, and comes back when it can, until you turn it off.
A plugin pane cannot be previewed; the rail says so instead. If Zellij
cannot show the preview (it cannot connect, say), the reason is shown on
the bottom row for a few seconds. Zellij counts a pane shown in a preview
for more than 0.4 seconds as seen, as if you had looked at it: Zellij hides
a done or failed status, but the rail keeps showing it as the agent's
remembered status, as for a pane you visited (see [Keyboard](#keyboard)).

A `MessagePlugin` keybind for `rail-preview` (or any other message) must
repeat the same configuration block, `preview "true"` included, or Zellij
starts a separate rail instead of messaging this one:

```kdl
bind "Alt P" {
    MessagePlugin "file:~/.config/zellij/plugins/agent-rail.wasm" {
        name "rail-preview"
        preview "true"
    }
}
```

## Agents

No hooks, no wrappers, no setup: Claude Code ≥ 2.1.295 and Pi ≥ 1.1.0 report
`working / blocked / done / error` to Zellij through OSC 7501, which this rail
displays as-is. Current-session agents stay listed while idle using Zellij's
pane inventory, even when the attention snapshot omits them. An agent that
clears its status or exits leaves the list with it, unless it left a final
done or error report; the shell left in its pane is not shown as that agent.
Other emitters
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
  "SessionStart":       [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py session-start"}]}],
  "UserPromptSubmit":   [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py working"}]}],
  "PostToolUse":        [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py working"}]}],
  "PostToolUseFailure": [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py working"}]}],
  "PermissionRequest":  [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py blocked"}]}],
  "Notification":       [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py notify"}]}],
  "Stop":               [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py done"}]}],
  "StopFailure":        [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py error"}]}],
  "SessionEnd":         [{"hooks": [{"type": "command", "command": "python -I ~/.claude/hooks/claude-zellij-status.py clear"}]}]
}
```

`session-start` reports `idle` when a session starts, resumes or is cleared,
so a new Claude Code is listed before its first prompt; it reports nothing
after a compaction, which happens mid-turn. `PostToolUseFailure` puts the
row back to `working` after a failed tool, because Claude carries on.

If the same `settings.json` is shared with a Linux or macOS machine, the
hook commands must name an interpreter that exists there too (`python` is
often missing there); the script itself does nothing off Windows.

The script does nothing outside Zellij or off Windows, never writes to
stdout, and always exits 0. It writes to the console of the nearest
`claude.exe` ancestor of the hook, or of a `node.exe` ancestor whose script
is the `@anthropic-ai/claude-code` npm package (older npm versions run Claude
Code that way; current ones install the native `claude.exe`). Other `node.exe`
processes are never used.

If nothing shows up, set `CLAUDE_ZELLIJ_STATUS_LOG` to a file path in the
environment Claude Code starts from; the script then appends one line per
report it sends and per failure (no Claude Code ancestor, console attach or
write errors, unknown arguments) to that file.

Known limitations: `Stop` does not run when you interrupt a turn, and Claude
Code documents no hook for an interrupt, so the rail shows `working` until
your next prompt. No hook is documented between approving a permission
prompt and the tool finishing, so `permission?` stays shown while a
long-running approved tool runs.

The script's logic is tested with `python -m unittest discover -s contrib`
(`python3` on Linux, where the script itself does nothing).

## Status / roadmap

- [x] Event-driven rendering, cross-session jump, click navigation
- [x] Keyboard navigation over sessions and agents (j/k, Tab, Enter, `MessagePlugin` keybinds, jump-to-urgent)
- [x] Seen, mute and watch from the rail; deleting, closing and renaming sessions
- [x] Theme-matched colours, working spinner, elapsed times
- [x] Every running session (`SessionUpdate`)
- [x] Live pane preview of the cursor's agent (`SetLiveView`, view-only, opt-in)

## License

MIT
