# Changelog

## v1.1.1 (2026-12-31)

- The bell hides while you're in a full-screen app, and requests are declined
  automatically instead of ringing (or being auto-allowed) unseen. The agent is
  told why. On by default; Settings → Behaviour turns it off.
- A request the agent has cancelled, or whose connection has closed, leaves
  the queue instead of ringing on and being allowed later.
- Actions an agent sends together run one at a time, in the order sent.
- The local endpoint only serves the user running the bell, not other accounts
  on the computer. Agents that are already set up need no changes.
- Requests over 1 MB are refused, and at most 64 calls run at the same time.
- Sessions unused for a day are dropped.
- After the bell restarts, calls that reconnect together share one session, so
  an agent no longer loses control it was just given.
- `deskbell mcp` turns replies that aren't valid MCP answers into proper errors.
- Taking control back, or the lease ending, now also stops an action that is
  still running (typing, key repeats, scrolling, drags), on every platform.
  The agent is told how far it got.
- A drag that fails partway no longer leaves the mouse button pressed, and a
  failed shortcut releases its modifier keys.
- `press_keys` can press `+` on its own, and types `A` as a capital.
- Windows: if the keyboard hook can't be installed, the bell no longer says
  that typing takes control back, and the settings say why.
- Dependencies updated for published security advisories (tiny_http, serde_json,
  curve25519-dalek).
- One invalid value in the settings file no longer resets every setting. The
  others are kept, automatic allowing stays off if its value can't be read, and
  the settings window opens to say what was wrong. Settings are now saved in
  one step, so a crash can't leave half a file.
- If deskbell can't start, for example because its port is taken, it says so in
  a message instead of closing silently.
- Linux: a missing `libxkbcommon-x11` is explained instead of crashing.
- If an install fails at the last step, the previous copy is put back.
- `deskbell uninstall` also removes leftover update files on macOS and Linux,
  works from the installed copy on Windows, and exits with an error if
  something could not be removed.
- Every request gets its own auto-allow countdown, which also restarts when an
  agent changes its name or task.
- Typing delays auto-allow on every platform, and nothing is allowed
  automatically while the bell can't read the cursor position.
- The bell, its menu and its settings ignore input made with Deskbell's own
  tools. On Windows, a click counts only together with a physical mouse button
  event in the same place; touch and pen don't work there in that mode.
- A click counts only for the request that was on screen, not for one that
  appeared just before it.
- Alt+F4 and Cmd+Q no longer close the bell; use its menu.
- Long names and tasks are shortened in the speech bubble, so the approval
  lines always stay visible.
- Moving the mouse no longer redraws the bell all the time.

## v1.0.1 (2026-11-24)

- Fix: the bell could start off screen on setups with monitors at different
  scales. Its position was saved in logical points and restored with the
  scale of the wrong monitor (the primary on Windows, the one under the
  cursor on Linux). Windows and Linux now save and restore it in physical
  pixels.
- A saved position that would put the bell on no monitor (for example one
  that was unplugged) falls back to the default spot, on every platform.

## v1.0.0 (2026-11-09)

First public release.

- Always-on-top desk bell that AI agents ring through MCP (`request_control`)
  to ask for the mouse and keyboard. A speech bubble shows which agent is
  asking and for what task.
- Click the bell to allow, right-click to deny. Leaving the computer alone for
  30 s allows it automatically (configurable, or off).
- Access is a 1-minute lease the agent renews, shown as a ring around the
  bell. Other agents wait in a queue (the `+N` badge).
- Moving the mouse (or typing, on Windows) takes control back at once; the
  agent goes to the front of the queue if it asks again.
- Hover menu: close, settings, move the bell, and auto-fire, which allows
  requests without asking while the mouse is idle.
- MCP over stdio (`deskbell mcp`, which starts the bell if needed) and
  Streamable HTTP at `http://127.0.0.1:47321/mcp`. The settings window has
  setup for Claude Code, Claude Desktop, Codex, Gemini CLI, VS Code, Cursor
  and Windsurf.
- Claude Code plugin with a skill for the etiquette: prepare, ring, renew,
  release, and stop when the user takes over.
- Built-in input tools (move, click, drag, scroll, type, shortcuts), refused
  unless the agent holds the lease.
- Windows: low-level input hooks tell physical input from software input, so
  software clicks can't approve a request or change settings.
- Single binary for Windows, macOS and Linux (X11), no admin rights. Install
  to a per-user location and start at login from settings or
  `deskbell install`.
- Signed self-updates: checked daily, downloaded in the background, installed
  on the user's click.
