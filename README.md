# herdr-usage

A [Herdr](https://herdr.dev) plugin that shows, at a glance:

- your **Claude** and **Codex** plan limits: the 5-hour and weekly windows,
  how far into each window you are, the pace you are on and when they reset;
- **CPU, memory, swap, disk, network and agents** for this machine and every
  saved Herdr machine, with live graphs.

```
 Plan limits

  Claude   5h     █░│░░░░░░░░░░░░░░░░░░░░░   3%  pace 35%   resets in 4h 33m · 01:10
           week   ██░░░░░░░░│░░░░░░░░░░░░░   9%  pace 20%   resets in 3d 21h · Fri 18:00
  Codex    week   ████████░░░░░░░│░░░░░░░░  34%  pace 53%   resets in 2d 12h · Thu 09:30

 Machines

  ● thor        linux · load 3.2/24  2 blocked · 6 idle
    CPU   ██░░░░░░░░░░  14%                       ▃▆▅▂               peak 71%
                                      ▁▁▂▁▁▂▂▁▂▃▅█████▆▃▂▁▁▂▁▂▁▁▂▃▂▂▁
    Mem   ██░░░░░░░░░░  20.4/125 GB                                  peak 17%
                                      ▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃▃
    Swap  ░░░░░░░░░░░░  0.0/64 GB     Disk  ██████████░░  354 GB free
    Net ↓ 1.2 MB/s                                ▂▇█▅               peak 1.9 MB/s
                                      ▁▁▁▁▁▁▁▁▁▁▅████▆▂▁▁▁▁▁▁▁▁▁▁▁▁▁▁
        ↑ 340 KB/s                                                   peak 412 KB/s
                                      ▁▁▁▁▁▁▁▁▁▁▂▃▅▃▂▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁▁
                                      -10m          -5m           now

  ○ heimdall    offline  ssh: connect to host heimdall port 22: Connection timed out
```

The `│` on a limit bar marks how much of the window has passed. *Pace* is
where use ends at the reset if it goes on at this rate. A bar turns yellow
from 70% used or a pace of 85%, and red from 90% used or a pace of 100%.

The graphs cover the last ten minutes, oldest on the left; each column is the
average of its slice of time, and a gap means the machine was not sampled.
CPU and memory go to 100%; the network scales to its peak. While the popup is
open, machines are sampled every three seconds (offline ones every fifteen).
To open on full graphs, keep `herdr-usage sample` running, for example as a
user service: it samples every five seconds and shares its history through
`~/.cache/herdr-usage/history.json`, and the popup shows it. Press `r` to refresh, `j`/`k` to scroll and
`q` or `Esc` to close. The layout narrows down to about 46 columns, so it also
fits in a split next to your agents.

## Install

As a Herdr plugin (builds with `cargo`):

```bash
herdr plugin install MagnusBVillumsen/herdr-usage
```

Then bind keys and add the limits to the tab bar in `~/.config/herdr/config.toml`:

```toml
[[keys.command]]
key = "prefix+u"
type = "plugin_action"
command = "herdr-usage.open"
description = "usage and machines"

[[keys.command]]
key = "prefix+shift+u"
type = "plugin_action"
command = "herdr-usage.panel"
description = "usage and machines in a split"

[ui]
tab_bar_right = [
  { type = "command", command = "herdr-usage bar", interval_seconds = 60, timeout_seconds = 20 },
]
```

`herdr-usage bar` prints one line such as
`Claude 5h 3% wk 9% · 🟡 Codex 5h 72% wk 34%`. Herdr's tab bar shows no colors,
so a yellow or red dot marks a plan in trouble. The tab bar runs the command
by name, so put the binary on your `PATH` too (see below).

Or install the binary and open it as a plain popup:

```bash
cargo install --git https://github.com/MagnusBVillumsen/herdr-usage
# or
nix profile install github:MagnusBVillumsen/herdr-usage
```

```toml
[[keys.command]]
key = "prefix+u"
type = "popup"
command = "herdr-usage"
description = "usage and machines"
width = 100
height = "90%"
```

`herdr-usage --once` prints the overview once, for scripts.

## Where the numbers come from

| | |
| --- | --- |
| Claude | `api.anthropic.com/api/oauth/usage` with Claude Code's login (`~/.claude/.credentials.json`, or the keychain on macOS) |
| Codex | `chatgpt.com/backend-api/wham/usage` with Codex's ChatGPT login (`~/.codex/auth.json`) |
| Machines | `/proc` and `df` on Linux; `top`, `vm_stat`, `sysctl`, `df` and `netstat` on macOS; read over Herdr's saved SSH targets with a shared SSH connection |
| Agents | `herdr agent list`, with `--machine` for saved machines |

These are the endpoints Claude Code and Codex use for their own usage
displays. They are not public APIs and may change. The logins are only read,
never refreshed: if one has expired, start that agent once. `CLAUDE_CONFIG_DIR`
and `CODEX_HOME` are honoured.

The numbers are cached in `~/.cache/herdr-usage/limits.json` and fetched at
most every five minutes, however many popups and tab bars read them. After a
failed request the next one waits for the server's `Retry-After`, or two to
five minutes. Disk is the filesystem that holds your home folder.

A subscription is shared by all your machines, so the limits are read on the
machine running the popup. RAM counts what is not available to new programs
(`MemTotal - MemAvailable` on Linux; active, wired and compressed pages on
macOS).

## License

MIT ([LICENSE-MIT](LICENSE-MIT)) or Apache-2.0 ([LICENSE-APACHE](LICENSE-APACHE)), at your option.
