# AgentMeter for Claude Code: status line, guard hook, MCP

The widget shows you the limits. These three commands show them to Claude Code, so the agent can see
its own budget and act on it:

| Command | Plugs into | What it does |
| --- | --- | --- |
| `agentmeter statusline` | Claude Code's `statusLine` | One line: `5h 78% ↻15:40 · wk 23% · $4.2 today` |
| `agentmeter hook pre-tool` | a `PreToolUse` hook | Before a heavy step near a limit: a one-line warning. Blocks only if you opt in |
| `agentmeter mcp` | an MCP server (stdio) | Tools the agent can call: `usage.status`, `usage.forecast`, `usage.would_fit` |

All three read the data folder the desktop app keeps and use the same calculation as the widget
(`crates/core/src/guard.rs` on top of the snapshot the widget renders), so they report the same
percentages, reset times and forecasts.

## The executable

The commands are part of the app's own executable. Started with one of them, it answers and exits
without opening the app (or disturbing the one that is running).

| | Where the installer puts it |
| --- | --- |
| Windows | `%LOCALAPPDATA%\AgentMeter\agentmeter.exe` (default install folder) |
| macOS | `/Applications/AgentMeter.app/Contents/MacOS/agentmeter` |
| Built from source | `target/release/agentmeter` |

`agentmeter help` lists the commands; if it starts the app instead, your version is older than this
feature. `agentmeter snippet` prints the configuration below with the full path of the executable
filled in, which is the easy way to get the paths and quoting right:

```bash
/Applications/AgentMeter.app/Contents/MacOS/agentmeter snippet
```

The examples below write `agentmeter` for short. Use the full path unless the folder is on your `PATH`.

**Without the desktop app** (a server, a Linux box): `cargo install --path crates/cli` builds the same
commands as `agentmeter-cli`. Nothing keeps the data current there, so see [Fresh data](#fresh-data).

## Status line

`~/.claude/settings.json`:

```json
{
  "statusLine": {
    "type": "command",
    "command": "agentmeter statusline --ansi"
  }
}
```

```text
5h 78% ↻15:40 · wk 23% · $4.2 today
5h 88% ↻15:40 out~14:55 · wk 23% · $4.2 today
```

- `5h 78%` is the share of the window **used**; `↻15:40` is when it resets (shown for resets within a
  day); `out~14:55` appears when, at the current pace, the limit is reached before the reset; `$4.2 today`
  is today's usage at API list prices (an estimate, as in the widget).
- It only reads the cache file: no network, nothing written, and stdin (Claude Code pipes session JSON
  there) is never waited for. Measured with the standalone build on Linux, it takes about 10 ms on a
  6 MB cache (30,000 usage events) and under 30 ms on a 20 MB one.
- It always prints one line and exits 0, also without data (`AgentMeter: no data yet (start the app)`),
  because Claude Code blanks the status line of a command that fails or prints nothing.
- The line is kept within the terminal's width (`COLUMNS`, which Claude Code sets; at most 120 columns,
  100 when unknown) by dropping, in this order, the age note, the cost and the later windows. The age
  note, such as `(50m old)`, appears when the limits were last read more than 15 minutes ago.

| Option | |
| --- | --- |
| `--provider claude` | Which agent (default `claude`). Several: `claude,codex`, or `all` |
| `--windows 5h,7d` | Which windows (default: the agent's main ones). Ids as in `--json` |
| `--value used\|remaining\|auto` | `remaining` prints `22% left`; `auto` follows the app's setting |
| `--reset clock\|relative\|none` | `↻15:40` (default), `↻1h40m`, or nothing |
| `--ansi` / `--no-color` | Colour the percentage yellow from the warning level and red from the limit. Without either, colour is used only when stdout is a terminal, so Claude Code needs `--ansi` |
| `--max-width N` | Cut to N columns |
| `--json` | The reading as JSON instead (tmux, waybar, Starship, scripts) |
| `--refresh [--timeout MS]` | See [Fresh data](#fresh-data) |

`--json` prints one line of this shape (`eta` and `ratePerHour` are `null` when there is no forecast):

```json
{
  "at": 1796365734523, "savedAt": 1796365734510, "ageSeconds": 0, "stale": false,
  "providers": [{
    "id": "claude", "name": "Claude", "plan": "Max 5x", "level": "ok",
    "costToday": 4.2, "tokensToday": 3100000, "limitsAt": 1796365714510,
    "windows": [{
      "id": "5h", "label": "5H", "usedPercent": 78.0, "remainingPercent": 22.0,
      "resetsAt": 1796371734510, "resetsInMinutes": 100,
      "ratePerHour": 16.0, "eta": 1796370684523, "etaInMinutes": 83,
      "exhaustBeforeReset": true, "level": "ok", "source": "api", "windowMinutes": 300
    }]
  }]
}
```

## Guard hook

`~/.claude/settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash|Write|Edit|MultiEdit|NotebookEdit|Agent|Task",
        "hooks": [
          { "type": "command", "command": "agentmeter hook pre-tool", "timeout": 10 }
        ]
      }
    ]
  }
}
```

**By default it never stops anything.** It lets the call through and adds one line, shown to you
(`systemMessage`) and given to the agent (`additionalContext`):

```text
AgentMeter: Claude 5H is at 86% (resets in 1h 40m, at 08:02); at this pace it runs out in 33m. This is a heavy step (subagent) — consider a smaller step, waiting for the reset, or a lighter model.
```

It makes no permission decision in that case, so Claude Code's own permission prompts work as before.
The same warning is given once per session and window, then not again for 5 minutes.

### What it looks at

Only **heavy** tool calls are judged. Everything else passes without a word, however full the window:

- a subagent (`Agent`, `Task`)
- `Bash` that runs in the background, has a timeout of 5 minutes or more, or starts a build, test run or
  install (`cargo build/test/check/clippy/run…`, `npm/pnpm/yarn/bun install/ci/test/build`, `make`,
  `pytest`, `go build/test`, `docker build`, `gradle`, `mvn`, `pip install`, `terraform plan/apply`, …)
- `Write`, `Edit` or `NotebookEdit` of 20 kB or more; `MultiEdit` with 10 or more edits, or 20 kB in all

For those, the agent's main windows (5-hour and weekly; not the model-specific ones) are checked:

| Level | When | Default | Strict mode |
| --- | --- | --- | --- |
| warn | used ≥ `warnPercent` (80), or the forecast reaches the limit within 60 minutes and before the reset | warning | warning |
| critical | used ≥ `maxPercent` (95), or the forecast reaches the limit within `minMinutes` (10) and before the reset | warning | **blocked** |

### Strict mode (opt-in)

Blocking has to be asked for, in one of two ways:

```json
{ "type": "command", "command": "agentmeter hook pre-tool --strict --max-percent 90 --min-minutes 15" }
```

or in AgentMeter's own `settings.json` (Dashboard → General → Data folder; edit it while the app is
closed, because the running app writes its settings back):

```json
{
  "guard": {
    "enabled": true,
    "mode": "block",
    "warnPercent": 80,
    "maxPercent": 95,
    "minMinutes": 10,
    "allowTools": ["Task"]
  }
}
```

A blocked call is denied the way Claude Code defines it (`permissionDecision: "deny"` with a
`permissionDecisionReason`), and the reason says what to do instead:

```text
AgentMeter guard blocked this Bash call (long command): Claude 5H is at 96% (resets in 12m, at 15:40). This window resets in 12m — wait for it, or switch to a lighter model or a smaller step. Light tools still run.
```

| Option | |
| --- | --- |
| `--strict` | Block at the critical level (`--warn-only` is the opposite, over the settings file) |
| `--max-percent N`, `--warn-percent N`, `--min-minutes N` | Thresholds for this hook, over the settings file. `--min-minutes 0` turns the forecast rule off |
| `--allow-tools A,B` | Tools never judged (also `mcp__*` style prefixes) |
| `--provider claude` | Whose limits to check |
| `--exit-code` | Block with exit code 2 and the reason on stderr instead of the JSON decision |

`"enabled": false` in the settings switches the guard off without touching Claude Code's configuration.
There is no switch for it in the dashboard yet.

### It cannot break a tool call

- Unreadable or missing input, no cache, an agent without limit data, an internal error: the call is
  allowed, with exit code 0 and no output.
- It waits at most 2 seconds for stdin and makes no network request.
- It judges from the last saved reading. With the app closed the percentages stop moving, so it may
  warn late; a reading whose reset time has passed no longer counts, so it does not block on a window
  that has already reset.
- Every warning and block is counted per day in `guard-state.json` in the data folder (two weeks are
  kept), together with the last one. Nothing else is recorded, and it stays on this computer.

### Session start (optional)

```json
{
  "hooks": {
    "SessionStart": [
      { "hooks": [ { "type": "command", "command": "agentmeter hook session-start" } ] }
    ]
  }
}
```

Adds one line to a new session's context, or nothing when there is no limit reading:

```text
AgentMeter budget — Claude: 5H 78% used (resets in 1h 40m) · WK 23% used (resets in 2d 22h) · $4.20 today (API-price estimate). At the current pace 5H runs out in 1h 23m, before it resets.
```

## MCP server

```bash
claude mcp add --scope user agentmeter -- agentmeter mcp
```

or in a project's `.mcp.json`:

```json
{
  "mcpServers": {
    "agentmeter": { "command": "agentmeter", "args": ["mcp"] }
  }
}
```

A stdio server speaking JSON-RPC 2.0 (`initialize`, `ping`, `tools/list`, `tools/call`). stdout carries
only protocol messages. Three tools:

| Tool | Arguments | Returns |
| --- | --- | --- |
| `usage.status` | `provider` (optional) | Per agent: each window's used and remaining %, reset time, burn rate, ETA, level; today's cost; a one-line summary |
| `usage.forecast` | `provider` (`claude`), `window` (`5h`) | `ratePerHour`, `eta`, `exhaustBeforeReset`, and `basis`: how many readings over how many minutes, and a confidence |
| `usage.would_fit` | `tokens` and/or `minutes`, `provider` | `fits` (`true`, `false`, or `null` when there is too little to go by), `remainingPercent`, per-window estimates and how they were made |

How the forecast's confidence is set: `high` for 4 or more readings spanning 30 minutes or more,
`medium` for fewer, `low` when there are no recent readings and the average pace since the window
began is used, `none` without a burn rate.

How `usage.would_fit` estimates, per window:

- **tokens**: `tokens × (used % ÷ tokens counted on this computer since the window began)`. Tokens are
  weighted as everywhere in AgentMeter (input + output + cache writes + 10% of cache reads). Use from
  other devices raises the percentage but not the local count, so this errs on the high side. It needs
  at least 20,000 tokens counted and 1% used in the window.
- **minutes**: `minutes × burn rate`, counting only the minutes before the window resets.
- With both, the larger estimate counts. `fits` is true when used + estimate stays within 100% in every
  window. It is an estimate from recent use, not a guarantee.

Errors (no data, an unknown window, a missing argument) come back as a tool result with `isError`
and a message; they don't end the server. The tool names contain a dot, which the MCP specification
allows; for a client that doesn't accept that, `agentmeter mcp --underscore-names` advertises
`usage_status` and so on (both spellings are always accepted in calls).

## Fresh data

The commands answer from the cache the desktop app writes about every 30 seconds while it runs. With
the app running there is nothing to set up.

When nobody keeps the cache current (the app is closed, or you only use the CLI), `agentmeter refresh`
collects once: it reads the agent's local logs and asks its usage API, exactly as the app's own polling
does, and saves the cache. It leaves a cache alone that is under a minute old, and does not ask an API
again within the app's polling interval (3 minutes by default) unless given `--force`.

Other commands can start that refresh for you, as a separate background process:

- `statusline --refresh` and `hook session-start --refresh`, when the cache is over 2 minutes old. They
  wait up to `--timeout` milliseconds (1500) for it and then print what they have; a slow refresh simply
  shows up on the next run.
- an MCP tool call, when there is no cache or it is over 2 minutes old: at most once a minute, waiting up
  to 4 seconds (`--timeout`). `agentmeter mcp --no-refresh` never does this. If there is still no cache,
  the tool returns an error saying so.

## Privacy

Nothing here adds a network destination or sends your usage anywhere.

- `statusline` and the hooks only read local files (and the hook writes `guard-state.json`). They make
  no network request.
- `refresh` (run by you, or started as described above) makes the requests the desktop app already
  makes: the official usage endpoints listed in the README, with the login each agent already stored.
  That includes renewing an expired Claude Code login the way the app does.
- `AGENTMETER_OFFLINE=1` keeps every command off the network; `refresh` then reads local logs only.
- These commands keep no key or token of their own and print none. (A renewed Claude Code login is
  written back to Claude Code's own credentials file, as the app does.)

## Environment

| | |
| --- | --- |
| `AGENTMETER_DATA_DIR` | Use this data folder instead of the app's |
| `AGENTMETER_OFFLINE=1` | Never use the network |
| `COLUMNS`, `NO_COLOR` | Honoured by `statusline` |
