# firewhen: specification

The build prompt and source of truth for firewhen. When code and this file disagree, this file
wins until it is deliberately changed. Sections 1–13 describe behaviour; §14 records accepted
implementation decisions and their reasons; §15 holds platform facts measured during
development; §16 lists how the build is verified.

## 1. Purpose

firewhen is a long-running service for one user on one machine (macOS or Linux) that fires
actions when something happens: "when X happens (and Y holds), do Z".

- **Triggers** wake on time, file changes, lines printed by a long-running command, or an emitted
  event. An optional **probe** reads a value on each wake; the trigger fires on the wake itself,
  or when the probe's value changes.
- **Rules** listen to triggers, check a condition, and run **steps** in sequence or in parallel,
  checking earlier results.
- **Actions** are: run a command (`exec`), make an HTTP request (`http`), call an MCP tool (`mcp`).
- **Interfaces:** REST API, MCP server, web page and CLI, all backed by the same operations.

Priorities, in order: **performance**, **resource use**, **extensibility**.

### 1.1 Rationale

- Every event source considered reduces to four wake sources plus an optional probe. Webpage
  changes, metric thresholds and chat keywords are "time + probe + fire on change"; system events
  are "a command that prints a line per event"; incoming MCP is "emit".
- `exec` is the extension point: any script is a new action, probe or stream source, with no
  plugin API. `http` and `mcp` are built in only because they run often and a child process per
  call costs milliseconds (§15).
- Triggers are OR-ed. "A and B" and "not A" are written as conditions over each trigger's state
  (last value and time), which avoids time-window event correlation.
- One "settle" setting covers both file-change debouncing and "condition held for N".

### 1.2 Non-goals

- Not an agent orchestrator: starting an agent is an `exec` step.
- No built-in integrations for specific products (Chat, Calendar, tmux, KDE Connect).
- No built-in OS event sources (screen lock, network, power): a `stream` trigger running a
  watcher covers them, e.g. macOS distributed notifications (`scripts/macos-notifications`) or
  Linux `dbus-monitor` (README, "System events").
- No multi-user support, remote access, clustering or HA.
- No sign-in flows for MCP servers (static headers only, §13).

## 2. Deployment

- The desired running state: the program runs natively as the user under the OS's per-user
  service manager, started at login and restarted if it exits. `scripts/install.sh`:
  - checks the OS before changing anything: macOS, or Linux where `systemctl --user` works
    (otherwise it stops and points to `firewhen serve` or the Dockerfile); any other OS stops. It
    also needs `curl`;
  - gets the binary: run from a checkout (`scripts/install.sh`), it builds the release binary
    and takes it from cargo's target folder as `cargo metadata` gives it (so `CARGO_TARGET_DIR`
    and `build.target-dir` work). Otherwise (piped from `curl`, so the script has no file), or
    with `FIREWHEN_VERSION` set, it downloads `firewhen-<linux|macos>-<x86_64|aarch64>.tar.gz`
    from the latest GitHub release (or that version's), checks it against the release's
    `SHA256SUMS` before touching anything, and unpacks it into a temporary folder;
  - installs `~/.local/bin/firewhen` in one rename (a running service keeps its open copy until
    it restarts);
  - copies the agent skill (the checkout's or the archive's `skill/`) to
    `~/.agents/skills/firewhen`, replacing the copy there, so it matches the installed binary. A
    symlink there is the user's and is left alone;
  - writes or updates the service definition (below), (re)starts the service, and waits up to
    10 s for `GET /healthz`, which needs no token, at the `FIREWHEN_LISTEN` set in the service
    definition (`0.0.0.0` → `127.0.0.1`, `[::]` → `[::1]`), else `127.0.0.1:7790`. A `listen:`
    in `firewhen.yaml` isn't read (bash can't parse YAML reliably); the failure message names
    the URL it tried.
- **macOS:** a launchd agent (macOS's per-user service manager),
  `~/Library/LaunchAgents/local.firewhen.plist` (`RunAtLoad`, `KeepAlive`; launchd waits 10 s
  between starts). A new plist is written whole. An existing one is edited in place with
  `plutil`: `ProgramArguments`, `EnvironmentVariables.PATH`, and `LANG` only when it has none
  (the `EnvironmentVariables` dictionary is created if missing). Other variables the user added
  (tokens, header secrets, `FIREWHEN_DATA`, `FIREWHEN_CONFIG`) are kept and never pass through a
  command line, which other accounts can see with `ps`. `ProgramArguments` is always
  `[<bin>, serve]`, so the data and config folders are set with those variables, not flags. A
  running agent is booted out, waited for, and bootstrapped again.
- **Linux:** a systemd user unit, `${XDG_CONFIG_HOME:-~/.config}/systemd/user/firewhen.service`:
  `ExecStart=<bin> serve`, `Environment="PATH=…"`, `Restart=always`, `RestartSec=10` (launchd's
  `KeepAlive`), `KillMode=mixed` (a stop signals only firewhen, which soft-stops its runs as
  under launchd; processes left after it exits are killed), `WantedBy=default.target`.
  - Each install rewrites the file, keeping every `Environment=` and `EnvironmentFile=` line
    except `PATH`; other changes belong in drop-ins (`systemctl --user edit firewhen`), which
    `scripts/uninstall.sh` keeps (it says so).
  - Then `daemon-reload`, `enable`, `restart` (which also starts a stopped unit).
  - Without lingering, the user manager runs from the first login to the last logout. The script
    prints how to turn it on (`loginctl enable-linger <user>`) when it is off, and doesn't
    change it: that changes the machine.
- `scripts/uninstall.sh` stops and removes the service (macOS: `bootout`, the plist; Linux:
  `disable --now`, the unit, `daemon-reload`, `reset-failed`), the binary and the skill copy (not
  a symlink), and keeps the data.
- **Builds and releases** (`.github/workflows/ci.yml`), on every push:
  - Tests: `cargo fmt --check`, clippy, tests, docs and `node --check` (§16) on Linux; clippy
    and tests on macOS. Rust is pinned to the MSRV, so a newer toolchain's lints can't fail a
    build that passed before.
  - Linux: `docker/Dockerfile` on a native runner per architecture (amd64, arm64) builds the
    image and, from the same cached builder stage, the static musl binary (target `binary`).
    The image `ghcr.io/weishiuchang/firewhen` is tagged, once the tests pass, with the short
    commit hash and branch name; `latest` on main; the version, `<major>.<minor>` and `<major>`
    on a release.
  - macOS: `aarch64` and `x86_64` binaries, built on the arm64 runner for macOS 11 and later.
    macOS has no fully static binaries; the build fails if one links anything outside
    `/usr/lib` and `/System/Library`, or if the arm64 binary's ad-hoc signature is invalid.
  - Archives `firewhen-<os>-<arch>.tar.gz` (the binary, `skill/`, LICENSE, README.md) are kept
    as run artifacts for 14 days, so a branch's build can be tried.
  - A release: push a tag equal to the workspace version (`0.2.0`; `0.2.0-rc.1` makes a
    pre-release, which `latest` skips) on a commit already on main. A tag that isn't on main or
    doesn't match the version fails the run, and nothing is published. The GitHub release gets
    the four archives, `SHA256SUMS`, `install.sh` and `uninstall.sh`, under names without the
    version, so `releases/latest/download/<name>` always works.
- `scripts/macos-notifications` (macOS only; installed by neither script) is an optional watcher
  for a `stream` trigger: it prints each named macOS distributed notification as a JSON line
  `{name, object, info}`.
- **PATH:** a service manager's default `PATH` lacks the user's directories (launchd's is
  `/usr/bin:/bin:/usr/sbin:/sbin`), so the install sets `PATH` for the service, and so for every
  command it starts (after `config/bin`): those that exist of `~/.local/bin`, `~/.pi/agent/bin`,
  `~/.cargo/bin`, Homebrew (macOS: `/opt/homebrew/bin`, `/opt/homebrew/sbin`) or Linuxbrew
  (`/home/linuxbrew/.linuxbrew/bin`, `…/sbin`), `/usr/local/bin`, `/usr/bin`, `/bin`,
  `/usr/sbin`, `/sbin`, `/snap/bin`.
- **LANG:** launchd sets none, and programs started without one may print non-ASCII text as
  `_`. When the plist or unit has no `LANG`, the install adds one: the installing shell's `LANG`
  if it is a UTF-8 locale, else `en_US.UTF-8` (macOS) or `C.UTF-8` (Linux). One the user set is
  kept.
- **The binary** is self-contained: every library is compiled in except, on macOS, the system
  ones (`libSystem`, `libiconv`, CoreFoundation, CoreServices, Security), which macOS can't link
  statically, and, on Linux, glibc and the runtime libraries Rust's `*-linux-gnu` targets link
  dynamically. The container's musl build is fully static.
- **Data directory:** `$XDG_DATA_HOME/firewhen` when `XDG_DATA_HOME` is set to an absolute path
  (the XDG base directory rule), else `~/.local/share/firewhen`; `--data` or env `FIREWHEN_DATA`
  overrides both. The config directory is `<data>/config`; `--config` or env `FIREWHEN_CONFIG`
  overrides it. It listens on `127.0.0.1:7790`. Web page: `http://127.0.0.1:7790/`.
- **Permissions:** the history holds step output, event payloads and rule text, so the data
  directory and a new config directory are created 0700 and a new `firewhen.db` 0600 (SQLite
  gives its `-wal` and `-shm` files the database's mode). At every start, group and other
  permissions are taken off the data directory, `firewhen.db` and its `-wal`/`-shm`, and the
  default `<data>/config`, with a warning naming each path and its old mode. A config directory
  chosen with `--config` (or `FIREWHEN_CONFIG`) elsewhere is left as its owner set it. Config files written later (§4)
  get the umask default and are kept private by their directory.
- **No log files:** the service's own messages go to stderr: launchd discards it, systemd keeps
  it in the journal (`journalctl --user -u firewhen`); runs, their output and errors are in
  `firewhen.db` (§9). Run `firewhen serve` in a terminal to see stderr. At start-up it logs the
  time zone it uses and where that came from (§4.1).
- **Container:** `docker/Dockerfile` builds a static musl binary on busybox, for CI or a host
  where a container suits. It listens on all interfaces inside the container, polls for file
  changes (`FIREWHEN_FILE_WATCH=poll`: when Docker runs in a VM, host edits in a bind mount may
  give no file events; on a Linux host with a local folder or volume, `native` works), and runs
  as the unprivileged user 65534, which owns `/data` (a bind-mounted host folder needs
  `--user <its owner>`). It needs an init (`docker run --init`, compose `init: true`): firewhen
  doesn't reap orphaned processes, so as process 1 the background processes that steps leave
  behind would stay zombies; it logs a warning at start-up when it is process 1. Without `TZ`
  or `tz:`, schedules use UTC (the image has no zone configured). A host port other than 7790
  must be added to `FIREWHEN_ALLOWED_HOSTS` (§11). An optional extra root certificate (for a
  TLS-inspecting proxy) is a build secret.
- Data directory contents: `config/` (all configuration; files on disk are the only source of
  truth) and the SQLite database `firewhen.db` (§9). Missing directories are created at start-up.
- A new `config/` (one that didn't exist) gets `firewhen.yaml` (every setting, at its default or
  commented out, with notes) and `bin/note` from `examples/config`, and no triggers or rules: the
  example triggers and rules are templates only (§10.4). Files are never overwritten.

## 3. Data flow

```
wake ─► trigger `if` ─► probe ─► value ─► changed? ─► settle ─► event
event ─► rules listening to that trigger ─► rule `if` ─► cooldown / concurrency ─► run
run ─► steps (sequence, parallel, if, retry, on_error) ─► actions
every probe, event, run and step ─► history (written asynchronously, batched)
```

## 4. Configuration

```
config/
  firewhen.yaml         settings (optional)
  triggers/<name>.yaml  one trigger per file
  rules/<name>.yaml     one rule per file
  bin/                  scripts; first on PATH for every exec
```

- Names (file stem) match `^[a-z0-9][a-z0-9_-]{0,63}$`; other files are reported as errors.
- YAML; unknown fields are errors. Parsing has a budget: at most 4 MiB of scalar text, 4 MiB of
  anchored text and 100,000 events replayed from aliases (text replayed from aliases counts too).
  A file over it is refused with the parser's error (`budget breached: …`): without it, a 1.3 KB
  file of nested anchors and aliases made the parser use about 85 MB before refusing it (§15).
- **Reload:** changes are picked up automatically, debounced 200 ms (a burst that never goes
  quiet still reloads every 2 s). Writes through the API apply immediately.
  - Only `firewhen.yaml` and the `*.yaml`/`*.yml` files directly in `triggers/` and `rules/`
    are read (hidden files are not), so only changes to those, and `triggers/` or `rules/`
    appearing, going or being replaced, reload. Writes elsewhere under `config/` (`bin/`, files
    rules write, editor swap files) don't: commands run in the config directory, so a rule
    writing a relative file, or a script keeping state beside itself, used to reload everything.
  - Native mode watches the config folder, `triggers/` and `rules/`, none recursively; poll
    mode scans those three folders every `file_poll_interval`. A folder that appears, goes or
    is replaced is watched again (the config folder together with the other two); one that is
    missing isn't scanned.
  - While the config folder itself is missing (moved away, say), nothing is watched: it is
    looked for every `file_poll_interval`, only then, and the service logs one warning. The
    reload when it went found no trigger or rule files, so they stop until it is back.
- **Writes through the API** (PUT, `enabled:` lines, settings, a `once` trigger turning itself
  off) are atomic: a hidden temp file beside the target, fsync, rename, fsync of the folder. An
  existing file keeps its permissions; a new file gets the umask default (the default config
  directory is private, §2). A symlink is written through: the file it leads to is replaced and
  the link stays a link; a link loop is an error.
- **Broken files:** an object whose file stops parsing or validating keeps running its last valid
  version, and its error is shown by the API and the web page. A broken file without an earlier
  valid version does not run.
- **Config cache:** the database keeps, per file, its path, modification time, size, content hash
  and parsed form. At start-up a file whose time, size and hash match is not re-parsed. Rows for
  deleted files are removed. The cache can be deleted at any time without losing anything.
- Durations: `500ms`, `30s`, `2m`, `1h`, `1d`, combinations (`1h30m`), or a bare integer (seconds).
  Byte sizes: `64KB`, `512MB`, `5GB` (powers of 1024), or a bare integer (bytes).

### 4.1 Settings (`firewhen.yaml`)

| Field | Default | Meaning |
|---|---|---|
| `listen` | `127.0.0.1:7790`; env `FIREWHEN_LISTEN` overrides | listen address |
| `allowed_hosts` | `[]`; env `FIREWHEN_ALLOWED_HOSTS` (comma list) adds | extra accepted `Host` values (§11) |
| `history_max_bytes` | `5GB` | history cap (§9.4) |
| `output_max_bytes` | `64KB` | stored stdout/stderr per step attempt: first half + last half |
| `tz` | env `TZ`, else the system time zone, else `UTC` | time zone for `cron`, local `at` times and `tz` in expressions (below) |
| `max_concurrent_actions` | `16` | actions (steps and probes) running at once, all rules together |
| `file_watch` | `native`; env `FIREWHEN_FILE_WATCH` overrides | `native` (OS events: FSEvents on macOS, inotify on Linux) or `poll` |
| `file_poll_interval` | `2s` | poll interval in poll mode |
| `sample_interval` | `5m` | how often the service records its own CPU and memory |
| `mcp_servers` | `{}` | `name: {url, headers: {K: V}, timeout}`; header values expand `${ENV_VAR}` |
| `paused` | `false` | the emergency stop (§8.1) |
| `web` | `true` | serve the web page (§10.4); the API, MCP and `/healthz` are served either way |
| `failures` | none | a trigger firewhen emits when a run fails or times out (§8.2) |

`mcp_servers`, `tz`, `max_concurrent_actions`, `history_max_bytes`, `paused`, `web` and
`failures` apply on reload; other settings need a restart. The API sets `history_max_bytes`,
`paused`, `web` and `failures` by editing their lines in the file (§10.1), so comments and the
rest of the file stay as they are.

**Time zone:** settings `tz`, else env `TZ` (a leading `:` ignored), else the system's zone,
else UTC. A name in `TZ` or from the system that isn't a known zone falls through to the next
source (`TZ=:/etc/localtime` gives the system's zone); an unknown `tz` in the file is a settings
error. The system's zone is macOS's own setting, or on Linux the target of the `/etc/localtime`
symlink, then `/etc/timezone`: a copied or bind-mounted `/etc/localtime`, as in many containers,
names no zone, so set `TZ` or `tz` there. At start-up the service logs one line naming the zone
and its source, e.g. `time zone Europe/London (from the TZ environment variable)`; with none
found, the line says so and suggests setting one. Service managers set no `TZ`, so a native
install follows the system's zone.

### 4.2 Triggers (`triggers/<name>.yaml`)

At most one wake source. With none, the trigger is **event-only** (fired by emit).

| Field | Meaning |
|---|---|
| `every: 2m` | fixed interval; first wake one interval after start |
| `cron: "0 9 * * 1-5"` | cron schedule (5 fields, or 6 with seconds first) in `tz` |
| `at: "2026-12-01T09:00:00Z"` | once; RFC 3339, or `YYYY-MM-DD HH:MM[:SS]` in `tz` |
| `file: [paths]` | changes under these paths (recursive); a string is one path. A watched file keeps being watched when replaced by a rename (an atomic save) or deleted and created again. A path that doesn't exist yet, or a folder (or a file's folder) that was removed or moved away, is watched once it exists (checked every minute; a polled path every poll interval, and a polled path that went wakes the trigger when it is back). §4.2.5 |
| `stream: [argv]` | a long-running command; each stdout line is a wake |
| `if: <expr>` | skip the wake unless true (checked before the probe) |
| `probe: <action>` | run an action on each wake (§6) |
| `value: <expr>` | compute the trigger's value (§4.2.1) |
| `settle: 6m` | report a new value (or a burst of wakes) only once unchanged for this long |
| `missed: once \| skip` | time triggers after sleep: wake once for missed times (default), or skip |
| `tz` | per-trigger time zone |
| `poll: 2s` | file trigger: poll with this interval regardless of `file_watch` |
| `restart: 1s` | stream: base delay before restarting an exited command; doubles up to 5 m; resets after 60 s of uptime |
| `enabled: false` | stop the trigger without deleting it |
| `once: true` | fire once, then turn off (§4.2.4) |
| `page_key_file: ../page.key` | let web pages opened from a file emit this trigger, with the key held in this file (§4.2.6) |
| `description` | free text |

Any trigger can also be woken manually by **emit**; the emitted JSON becomes `wake.data`.

#### 4.2.1 Firing

- **No `probe` and no `value`:** every wake that passes `if` fires. With `settle`, wakes are
  debounced: one event fires once no new wake arrived for `settle`; it carries the last wake's
  data and `count`, the number of wakes merged.
- **With `probe` or `value`:** each wake computes a value:
  - with `value`: the expression's result (`probe` and `wake` in scope);
  - without `value`: the probe's parsed JSON output if it parsed, else its trimmed text output.
  - The trigger fires only when the value differs from the previous value (JSON equality). With
    `settle`, the new value must stay unchanged for `settle` first; a value that flips back within
    `settle` does not fire.
  - The first value when there is no previous value is a **baseline**: stored, not fired. After a
    restart the previous value comes from history (§9.3).
  - A failed probe changes nothing and does not fire; it is recorded.
- Wake data by source: time `{scheduled_ms}`; file `{paths, truncated?}` (sorted, at most 1,000
  paths; `truncated: true` when more changed or events were lost, §4.2.5); stream
  `{line, json?}` (`json` when the line is valid JSON); emit: the payload.
- An event is `{id, trigger, at, at_ms, kind, value, prev, data}`; `kind` is
  `time | file | stream | manual | rule | test`; `at` is unix seconds. `manual` is an emit
  through the API, MCP, CLI or web page; `rule` an `emit` step (§6.5) or a failed run (§8.2).

#### 4.2.2 Time and sleep

Schedules follow the wall clock. A single clock watcher checks once a minute for wall-clock jumps
(sleep, wake, clock changes) and makes time triggers recompute their next due time; the same check
retries natively watched file paths that don't exist (yet, or any more: §4.2.5; polled ones are
retried every poll interval). It runs only while a time trigger has a time ahead or a file
trigger has a missing natively watched path; otherwise nothing wakes the service (but for the
check for a missing config folder, §4, and for a missing polled path, §4.2.5). Missed times:
`missed: once` wakes once, `skip` moves on to the next future time. Accuracy: within 1 s while
awake.

#### 4.2.3 Streams

A stream command starts with the trigger and is restarted after it exits (see `restart`). It
runs as `exec` steps do (§6.1): `config/bin` first on `PATH`, in the config directory, so
relative paths in its arguments are from there. Lines longer than 64 KB are cut. When the
trigger is removed or changed, the command's process group is killed.

#### 4.2.4 Once

A trigger with `once: true` fires once, then turns itself off:

- Any type can be once: the first event it fires (a schedule, a file change, a stream line, a
  changed value, an emit) is its only one. It counts as fired whether or not a rule runs.
- Right after firing it stops: its schedule, watcher or stream command ends, and later wakes and
  emits don't fire: `not fired: it fired once already (once: true)` until its file says
  `enabled: false` (or if writing that failed), then `not fired: the trigger is disabled`.
- firewhen then writes `enabled: false` into its file (as `POST …/enabled` does, §10.1), and
  only after that hands the event to the rules: no rule runs before the trigger is off.
- Enabling it again (the web page, `POST …/enabled`, an `enable:` step, §6.4, or editing the
  file) re-arms it: it fires once more. If the file could not be changed, the trigger stays off
  and shows the error until it is enabled.
- `TriggerStatus.wake` ends in `, once`.

#### 4.2.5 File watching

- **Native** (`file_watch: native`, no `poll:`): each path has its own watch, which reports
  changes made after it started (a change in the few milliseconds before may be reported too).
  - A watched folder reports changes at and below it, including files created in a new
    subfolder right after the subfolder itself.
  - A watched file reports changes to that file, including being replaced by a rename (an
    atomic save, as editors and `sed -i` do) or deleted and created again; a symlink is followed
    to the file it names.
  - A folder (or a file's folder) removed or moved away ends its watch; the status reads
    ``<path> was removed or moved (watched again once back, checked every minute)``, and the path
    is watched again on the next minute check after it exists. A path missing at start:
    ``cannot watch <path>: no such file or folder (retrying every minute)``.
  - **macOS:** an FSEvents stream per watch, started from the event id taken before setup.
  - **Linux:** one inotify watcher for the whole process (one inotify instance, its thread and
    one thread that lists new folders), whatever the number of triggers. A file is watched
    through its folder (non-recursively), filtered to its name, so replacing it keeps the watch.
    inotify needs read permission on what it watches: a file in a folder that can be entered
    but not listed (Debian's `/etc/ssl/private`, say) is watched itself instead, so replacing
    or deleting it ends the watch, and the status reads ``<path>: its folder can't be listed,
    so the file itself is watched: replacing or deleting it ends the watch until the next
    minute check``. A recursive watch takes one inotify watch per folder; a new subfolder gets
    its watch and is then listed (at most 1,000 entries per folder and 256 folders waiting;
    past either, the wake is marked `truncated`), since inotify never reports files created
    before their folder's watch.
  - Lost events (an OS queue overflow) mark the wake `truncated: true`.
  - **Watch limit:** when the OS refuses more watches (Linux: `fs.inotify.max_user_watches`),
    that path is polled instead at the trigger's poll interval (`poll:`, else
    `file_poll_interval`) until the trigger restarts, with the status
    ``<path>: the OS limit on file watches is reached (on Linux: sysctl
    fs.inotify.max_user_watches); polled every <interval> instead``; if it goes, as under
    **Poll** below. On Linux, a watcher that can't start at all names
    `fs.inotify.max_user_instances`.
- **Poll** (`file_watch: poll` or `poll:`): one notify poll watcher per trigger scans its paths at
  the interval. A path that a scan finds gone (its removal is reported) is no longer scanned:
  like a path missing at start, it is looked for every poll interval, by a timer that runs only
  while a polled path is missing, with the status ``cannot watch <path>: no such file or folder
  (retrying every <interval>)`` meanwhile. Once back it is scanned again, and its return is a
  change: a wake with that path (not what is below it). (notify's poll watcher would keep
  scanning it, with a warning and an error on every scan.)
- Events within 100 ms of the first one become one wake.

#### 4.2.6 Pages

A web page opened from a file (`file://`), such as a summary a rule wrote, can't run commands,
but it can send requests. A trigger with `page_key_file` takes emits from such pages, so a
button on the page can start a rule.

- Browsers send a file page's requests with `Origin: null`, as they do for sandboxed frames on
  any website, so the Origin check (§11) refuses them. The exception is a
  `POST /api/events/<name>` carrying the header `X-Firewhen-Key` equal to the trigger's key file
  (surrounding whitespace ignored), and its CORS preflight (`OPTIONS`). Websites can't read the
  user's files, so they can't send the key.
- The key file is read at each request, so a rule can rotate it (write a fresh key, and the page
  that holds it, each morning). It counts only as a regular file of at least 16 bytes that only
  its owner can read or write (no group or other permission bits, on Unix); otherwise every page
  emit of the trigger is refused. A relative path is from the config directory.
- Every refusal is the same 403 (`forbidden: page emit refused`), whatever the reason: no such
  trigger, no `page_key_file`, a missing, short or shared key file, or a wrong key. A page can't
  probe for trigger names; the log names the reason.
- A page emit is an ordinary emit (kind `manual`, the JSON body as `wake.data`). It needs no
  token (§11): the key stands in for it, for that trigger only. Every other request with
  `Origin: null` is still refused.
- Replies to page requests, refusals included, carry `Access-Control-Allow-Origin: null` and
  `Vary: Origin`, so the page can read them. The preflight answers 204, allowing `POST` and the
  headers `Content-Type` and `X-Firewhen-Key` (plus `Access-Control-Allow-Private-Network: true`
  when the browser asks for it); it is the same for every trigger name.
- With `?wait=<duration>` (§10.1), the reply comes once the event's runs end, with each run's
  status and its last step's output, so a button can show whether its action worked.

### 4.3 Rules (`rules/<name>.yaml`)

| Field | Default | Meaning |
|---|---|---|
| `on: [triggers]` | required | trigger names; any one fires the rule |
| `if: <expr>` | none | run only when true; a false result creates no run |
| `cooldown: 30m` | none | after a run starts, events within this time become `skipped` runs |
| `concurrency: 1` | 1 | runs of this rule at once |
| `overlap` | `queue` | at the limit: `queue` (FIFO, 100 max, then `dropped`), `drop`, `replace` (cancel the oldest run) |
| `timeout: 10m` | none | whole run; exceeded → `timed_out` |
| `do: [steps]` | required | §5 |
| `templates: {name: text}` | none | named texts for `stdin: {template: <name>}` (§6.1) |
| `enabled`, `description` | | as for triggers |

Unknown trigger names in `on:` are warnings, not errors.

`templates` keeps a rule's longer texts (prompts) in its own file, versioned with it. A name is
letters, digits, `_ . -` (at most 64); each text is a template (§7), checked on save even if no
step uses it. A name no step uses is a warning.

## 5. Steps

A step is either one action or a `parallel:` group.

| Field | Meaning |
|---|---|
| `id` | key in `steps`; default is the 1-based position (`"1"`, `"2"`, nested `"2.1"`) |
| `if: <expr>` | skip unless true; `steps` holds results so far |
| `exec` or `script` (+ `stdin`, `env`, `cwd`), `http`, `mcp`, `enable`, `disable` or `emit` (+ `data`) | the action (§6), exactly one |
| `parallel: [steps]` | run children at once |
| `timeout` | per attempt; default 10 m |
| `retry: 3` or `{attempts: 3, backoff: 2s}` | total attempts; backoff doubles after each failure (default 1 s) |
| `on_error: stop \| continue` | after the last failed attempt: stop the run (default) or carry on |

- `steps.<id>` is `{ok, skipped, exit, status, out, err, json, error, duration_ms}`. Skipped steps
  have `ok: false, skipped: true`; steps not yet run are absent.
- A run's status is `ok` unless a step failed with `on_error: stop` (`failed`).
- A parallel group waits for all its children. It is ok when every child with `on_error: stop`
  is ok; then the group's own `on_error` applies. Child results also appear in `steps`.
- Exec and script steps get env `FIREWHEN_RULE`, `FIREWHEN_RUN`, `FIREWHEN_STEP`,
  `FIREWHEN_EVENT_ID`, and, unless `stdin` is set, the event as JSON on stdin.

## 6. Actions

All strings inside actions are templates (§7), except `script` scripts (§6.1.1).

### 6.1 exec

```yaml
exec: [pi, -p, "Investigate the alert above."]   # argument list; never run through a shell
stdin: "{{ event.value }}"                       # or {template: triage.md}: the rule's templates
env: {KEY: "{{ event.trigger }}"}
cwd: ../work                                     # default: the config directory; relative to it
```

- `stdin: {template: <name>}` is one of the rule's own `templates` (§4.3). Probes have no
  `templates`; their `stdin` is text.
- The program is looked up on `PATH` with `config/bin` first. A program name containing `/`
  resolves against the step's working directory (the config directory unless `cwd` is set); a
  relative `cwd` resolves against the config directory.
- The command runs in its own process group. On timeout, and when its run is cancelled
  (`replace`, the rule's `timeout`, pause, shutdown): terminate signal to the group, kill once
  the program exits or after 2 s (a soft stop, like `docker stop`).
- `ok` is exit code 0. Stored output is capped (`output_max_bytes`).

#### 6.1.1 script

```yaml
script: |                                  # run by its shebang; literal, not a template
  #!/usr/bin/env python3
  import os
  print(os.environ["LINE"])
env: {LINE: "{{ event.data.line }}"}       # values come in through env or the event on stdin
```

- The text is written to a private temporary file (mode 0700) and executed as it is: the kernel
  reads the first line's `#!` and runs that interpreter, so a script can be shell, Python or
  anything else with an interpreter. The file is removed when the run ends. The first line must
  start with `#!`; an empty script or one without a shebang is an error.
- It runs as an exec runs a program (§6.1): the same `stdin` (the event as JSON by default),
  `env`, `cwd`, timeout, process group, output cap and result. `config/bin` is first on `PATH`,
  so `#!/usr/bin/env python3` finds a `bin/python3` first; the working directory is the config
  directory unless `cwd` is set. Interpreter arguments work as the kernel supports them
  (`#!/usr/bin/env -S python3 -u`).
- `exec` still runs commands and existing scripts by name or path (`exec: [deploy.sh]`,
  `exec: [python3, script.py]`): embed a script only when the rule should carry it.
- The script is not a template: `{{ }}` in it stays as written, so event data (file names, log
  lines, page emits) can't become code (§11). Values go in through `env`, whose values are
  templates, read from the environment (`"$LINE"` in shell, `os.environ["LINE"]` in Python),
  or the event on stdin. A `{{ … }}` in a script that reads firewhen's variables (`event`,
  `steps`, `state`, `wake`, `probe`, `now`, `now_ms`, `tz`) is a warning on save; other `{{ }}`,
  such as a Go template for `docker inspect -f` or a Python dict, is not.
- For steps and probes; an action has exactly one of `exec`, `script`, `http` and `mcp`.
- For a shell script there is no `-e`: the result is the last command's exit code; `set -e` in
  the script stops it at the first failure.
- History, dry runs and the API show it as an exec with the `script` text; the web page shows
  the script as written.

### 6.2 http

```yaml
http: {method: POST, url: "https://example.com/hook", headers: {Accept: application/json},
       json: {k: "{{ v }}"}}      # or body: "text"; and conditional (GET only, below)
```

- `body` (text) and `json` (a JSON body) are exclusive; `method` defaults to `GET`.

- Connections are reused (idle connections kept 10 minutes; no keep-alive pings).
- Certificates are checked against the operating system's trust store.
- Redirects are followed as reqwest does by default (at most 10 hops), except that a redirect
  from `https` to plain `http` fails the step (`refused to follow a redirect from https to plain
  http`). On a hop to another host reqwest drops `Authorization`, `Cookie` and
  `Proxy-Authorization`; other headers, and the body of a 307/308, go to the new host.
- `conditional` (default true for probes, false for steps): GET with the last ETag of that URL;
  a 304 reply returns the remembered body.
- `ok` is status < 400. Output is the body; `json` is the parsed body when it is JSON.

### 6.3 mcp

```yaml
mcp: {server: local-tools, tool: query, args: {q: "{{ event.value }}"}}
```

- Servers are configured in settings. One session per server, opened on the first call and reused
  by the next ones. After 5 minutes without a call it is closed (ended on the server too): an open
  session keeps an event stream from the server, whose keep-alives would wake the service. The
  next call, or the next one after an error, opens a new session. A dropped event stream is
  reconnected at most 3 times; calls work without it. A call that was sent is never repeated automatically (it may have taken
  effect); `retry` on the step decides.
- Output is the text contents joined by newlines; `json` is the structured content, else the
  output parsed as JSON; `ok` is "not an error result".

### 6.4 enable and disable (steps only)

```yaml
- enable: [unlock, nightly]   # or one name: enable: unlock
- disable: deploy-watch
```

- Sets each trigger's top-level `enabled:` line in its file (as `POST …/enabled` does, §10.1),
  then reloads once. Enabling a `once` trigger that fired re-arms it (§4.2.4).
- Names are literal (no templates); an unknown name is a warning when the rule is saved, like
  `on:`, and fails the step when it runs.
- `out` has a line per trigger (`unlock: enabled`); `json` maps each name to `enabled`,
  `disabled`, `re-armed`, `already enabled`, `already disabled` or `failed`. `ok` is no
  failure; `error` names the failed triggers. A dry run only shows the names.
- Not for probes; `stdin`, `env`, `cwd` and `timeout` don't apply.

### 6.5 emit (steps only)

```yaml
- emit: summary_ready                    # fire this trigger
  data: {file: "{{ steps.write.out }}"}  # optional: its wake data (any JSON; strings are templates)
```

- Wakes the trigger as an API emit does (§4.2): its `if`, `value`, `settle` and `once` apply,
  and `data` (default `{}`) becomes `wake.data`. The event's `kind` is `rule`.
- Not firing (the trigger is disabled, its value is unchanged, firewhen is paused) is a
  result, not a failure: `out` is `<trigger>: <note>`, `json` the EmitResult (§10.2), so
  `steps.<id>.json.fired` tells. An unknown trigger fails the step.
- **Loops:** an event emitted by a run of an event that came from `d` emits in a row is at
  depth `d + 1`; an emit that would make it more than 8 fails the step (`not emitted: 8 rule
  emits in a row already`). Failed-run events (§8.2) count too.
- The name is literal (no templates); an unknown name is a warning when the rule is saved.
- Not for probes; `stdin`, `env`, `cwd` and `timeout` don't apply.
- With an event-only trigger that has a `value: wake.data.x`, an emit stores a value other
  rules read as `state.<trigger>.value`.

### 6.6 Action result

`{ok, exit, status, out, err, json, error, started_ms, duration_ms, wait_ms, out_truncated,
err_truncated, out_bytes, err_bytes}`; `error` describes spawn, timeout, connection or template failures.

## 7. Expressions and templates

- Conditions and values use **CEL** (Common Expression Language: small, safe, always terminates).
  Expressions are compiled when config loads, not per event.
- In scope:

| Name | Where | Content |
|---|---|---|
| `event` | rules, steps | the event (§4.2.1) |
| `state` | everywhere | `state.<trigger>` = `{value, prev, at, fired}` (unix seconds; `fired` may be null) |
| `steps` | steps | results so far |
| `wake` | trigger `if`/`value`, probe | `{kind, at, at_ms, data}` |
| `probe` | trigger `value` | the probe's result |
| `now`, `now_ms` | everywhere | current unix time, seconds / ms |
| `tz` | everywhere | the time zone name: the trigger's `tz` in trigger expressions, else the settings `tz` (§4.1) |

- Extra functions: `date(t, zone)` → `"2026-11-27"`, the date of `t` (unix seconds or a
  timestamp) in `zone` (an IANA name, usually `tz`; `""` is UTC); `dur("10m")` → seconds;
  `json(x)` → JSON text; `parse_json(s)`; `trim(s)`, `lower(s)`, `upper(s)`.
- CEL's own date methods use UTC unless given a zone: `timestamp(now).getHours(tz)`,
  `timestamp(wake.at).getDayOfWeek(tz)` (0 = Sunday). Standard CEL includes `matches`, `contains`, `startsWith`, `size`, `has`,
  `exists`, `all`, `filter`, `map`.
- JSON ↔ CEL: objects ↔ maps, arrays ↔ lists, integers ↔ int, other numbers ↔ double, null ↔ null.
- **Templates:** `{{ <expr> }}` inside any action string but a `script` (§6.1.1). Strings render
  as-is, null as empty, other values as compact JSON. A field that is exactly one `{{ expr }}`
  keeps the value's type where JSON is accepted (`mcp.args`, `http.json`). `{{{{` renders a
  literal `{{`.

```yaml
if: event.data.line.matches("(?i)sev[12]") && state.net.value == true
if: now - state.deploy.at < dur("10m")
value: size(probe.json.data.result) > 0
value: date(wake.at - dur("4h"), tz)     # changes once a day, at 04:00 local time
```

## 8. Execution

- An event evaluates only the rules that listen to its trigger.
- Starting actions never waits on history: records go to a queue bounded by 10,000 records and
  32 MiB of record data (step output, event data); past either, records are dropped and counted
  (`dropped_records`). A record always goes into an empty queue, however large.
- Live events (§10.1) are built only while something subscribes to `/api/stream`.
- `max_concurrent_actions` caps actions across everything. A run's queue time is the wait for
  the rule's own concurrency limit; the wait for a free action slot is recorded per step
  attempt (`wait_ms`).

### 8.1 Pause (emergency stop)

`paused: true` in `firewhen.yaml` (the web page's PAUSE button, `PATCH /api/settings`):

- Every trigger stops as if disabled: no schedules, file watches, stream commands or probes.
  Trigger state is kept; files are not changed (`enabled:` stays as it is).
- Queued runs are cancelled; running runs are soft-stopped: no further step starts, running
  commands get the terminate signal and are killed 2 s later; they end `cancelled`, reason
  `paused`.
- Emit answers `not fired: firewhen is paused`; real test runs are refused; dry runs, config
  edits and history still work.
- It stays on across restarts until set back to `false`; then the triggers start again (missed
  schedules are not made up).

### 8.2 Failed runs (`failures`)

`failures: run_failed` in `firewhen.yaml` (`PATCH /api/settings`, MCP `settings`) names a
trigger, usually event-only, that firewhen emits whenever a run ends `failed` or `timed_out`:

- Data: `{rule, run, status, error, trigger, event}` (`run` and `event` are ids; `error` is the
  run's reason, such as ``step `work` failed: exit 3``); kind `rule`. One rule on it can
  notify the user, with a link to `/#/runs/<run>`.
- Test runs (Run now, `firewhen test --execute`) are not reported; nor are `cancelled`, `skipped`
  and `dropped` runs.
- A failed run of an event of the `failures` trigger itself is not emitted again (a failing
  alert rule would loop); the chain limit of §6.5 applies to longer cycles.
- The API refuses a name with no trigger file; a trigger that is missing or invalid at reload
  is logged and nothing is emitted. `{"failures": null}` (MCP: `""`) removes the line.

## 9. History and metrics

The database has exactly two jobs: the config cache (§4) and history/metrics.

### 9.1 What is recorded

| Record | One per | Fields |
|---|---|---|
| probe | probe run | trigger, time, duration, ok, value, changed, error, output (only when the value changed or the probe failed) |
| event | fired event | id, trigger, time, kind, value, prev, data (≤ 64 KB; larger data is stored as `{truncated: true, bytes, head}`); a stream event is stored as its line, and `data.json` is parsed again on read (same API shape) |
| run | rule run | id, rule, rule version hash, trigger, event id, queued/started/ended times, status, reason; a run whose start record was lost starts at the time its id was taken |
| step | step attempt | run id, step id, attempt, kind, start, duration, ok, skipped, exit, status, error, stdout/stderr (capped) |
| sample | self-sample | time, CPU user/system ms, memory, database size, open files |
| rollup | rule or trigger per hour | count, failures, total and max duration, 32 log-scale duration buckets |
| snapshot | config version | content hash and file text, so a run shows the rule as it ran |

Run statuses: `running | ok | failed | skipped | dropped | cancelled | timed_out`.

### 9.2 Writing

Records are written by one writer, in transactions of at most 250 ms, 500 records, or a tenth
of the cap (at most 8 MiB) of record data. Rollups update in the same transaction. Percentiles
come from rollup buckets. Reads never block writes.

The schema is versioned (`PRAGMA user_version`, now 2) and upgraded when the database is
opened: version 2 adds an index on probe times, built once at the first start after the
upgrade (seconds on a large database). Runs, and events of all triggers, queried with `since`
use the id index, since ids are time-ordered (§14).

### 9.3 Trigger state

After a restart, each trigger's state comes from its newest event and newest probe with a value.
Trimming never removes the newest probe or event of any trigger. Losing the database only means
triggers start from a baseline; nothing fires twice.

### 9.4 The cap (`history_max_bytes`, default 5 GB)

- Used space is measured after each batch. Above 90 % of the cap, the oldest records are deleted
  in small batches until below 80 %: step outputs first, then probes, steps, runs, events and
  samples. Rollups, and snapshots still referenced, are kept.
- A batch deletes the oldest rows whose estimated size reaches what is still to be freed, but at
  least 1 % of the cap and at most 1,000 rows (and at least one row), so a small cap doesn't
  lose every step output at once.
- The file levels off under the cap (freed space is reused); `firewhen vacuum` shrinks it.
- A hard limit stops the file from ever exceeding the cap; hitting it triggers a trim and retry.
  A batch that still doesn't fit is written in pieces: the records other than steps first, then
  each step attempt alone, its output halved until it fits (`out_truncated`/`err_truncated`).
  Only what can't fit even then is dropped and counted.

## 10. Interfaces

Times are unix milliseconds (`*_ms`). Errors are JSON `{"error", "errors"?, "current_hash"?}`.

### 10.1 REST API

| Method and path | Request | Response |
|---|---|---|
| `GET /healthz` | | `ok` |
| `GET /api/status` | | DaemonStatus |
| `GET /api/list` | | Listing |
| `GET /api/{triggers,rules}/{name}` | | ObjectFile; `ETag: "<hash>"` |
| `PUT /api/{triggers,rules}/{name}` | YAML text; optional `If-Match: "<hash>"` | 201 created / 200 PutOutcome; 409 hash mismatch; 422 invalid |
| `DELETE /api/{triggers,rules}/{name}` | optional `If-Match` | 204 |
| `POST /api/{triggers,rules}/{name}/enabled` | `{enabled}` | PutOutcome: sets the file's top-level `enabled:` line (adds `enabled: false` when missing); 422 when the file is invalid or laid out so the line can't take effect |
| `PATCH /api/settings` | `{history_max_bytes?, paused?, web?, failures?}` (size string or bytes; bools; a trigger name, or null to remove) | DaemonStatus after the reload; 422 invalid |
| `POST /api/validate/{trigger,rule}` | YAML text | `{ok, errors, warnings}` |
| `POST /api/rules/{name}/test` | `{event?, execute?}` | TestReport |
| `POST /api/events/{trigger}` | any JSON (empty body = `{}`); optional query `wait` (a duration, at most 5 m) | EmitResult; with `wait`, once the runs the event started have ended, or `wait` has passed. Page emits (`Origin: null`, §4.2.6) need `X-Firewhen-Key` |
| `OPTIONS /api/events/{trigger}` | a page's CORS preflight (`Origin: null`) | 204 with the headers of §4.2.6; without `Origin: null`, 405 |
| `GET /api/runs` | `rule, status, since, until, before, limit` (50; max 500) | [RunSummary] |
| `GET /api/runs/{id}` | | RunDetail |
| `GET /api/events` | `trigger, since, limit` | [EventRecord] |
| `GET /api/probes` | `trigger, since, limit` | [ProbeRecord] |
| `GET /api/stats` | `rule, trigger, since, until` (last 24 h) | [Stats] |
| `GET /api/samples` | `since, limit` | [SampleRecord] |
| `GET /api/templates` | | [Template]: the example triggers and rules (`examples/config`, built in), triggers first |
| `POST /api/mcp/{server}/{tool}` | JSON arguments | ActionResult |
| `GET /api/stream` | | server-sent events; event name = LiveEvent `type`, data = JSON |

### 10.2 Data shapes

| Shape | Fields |
|---|---|
| ObjectInfo | kind (`trigger`/`rule`), name, path, hash, enabled, valid, error, running_hash, description |
| ObjectFile | info (ObjectInfo), text |
| Template | kind, name, description, source? and probe? (triggers: the type, as in TriggerStatus, and whether it has a probe), text |
| TriggerStatus | name, wake (text, e.g. `every 2m`), source (the type: `every`/`cron`/`at`/`file`/`stream`/`event`), next_ms, last_wake_ms, last_fired_ms, value, error, running, data_used? (what its enabled rules' conditions and templates read of `event.data`: `true` = all, an object = those fields, nested; absent = nothing) |
| RuleStatus | name, on, active_runs, queued, last_run_ms, last_status, cooldown_until_ms |
| Listing | triggers [ObjectInfo], rules [ObjectInfo], trigger_status [TriggerStatus], rule_status [RuleStatus] |
| PutOutcome | info, created, warnings |
| TestReport | rule, event, gate `{expr, result, error}`, steps [`{id, skipped, gate, action, error, result}`], executed, run_id |
| EmitResult | event_id, fired, note, runs? (only with `wait` and a fired event: [EmitRun] for the runs that ended within `wait`, in the order they ended; `note` says how many were still going) |
| EmitRun | id, rule, status, reason, out (stdout of the last step the run ran, cut to its first 1 KiB as in live events), out_truncated |
| DaemonStatus | version, build (hash of the running executable, read at start; absent if unreadable), started_ms, config_dir, data_dir, listen, file_watch, rss_bytes, cpu_ms, config_errors, store (StoreStatus), mcp_servers [`{name, url, connected (a session is open now), error}`], paused, web, failures (the trigger name, or null), fired (events fired since start) |
| StoreStatus | path, db_bytes, used_bytes, max_bytes, dropped_records, runs, events, probes, oldest_ms, last_trim_ms |
| RunSummary | id, rule, rule_hash, trigger, event_id, queued_ms, started_ms, ended_ms, status, reason, duration_ms, queue_ms |
| RunDetail | run (RunSummary), event (EventRecord), steps [StepRecord], rule_text |
| StepRecord | run_id, step, attempt, kind, started_ms, duration_ms, wait_ms, ok, skipped, exit, status, error, out, err, out_truncated, err_truncated |
| EventRecord | id, trigger, at_ms, kind, value, prev, data |
| ProbeRecord | trigger, at_ms, duration_ms, ok, value, changed, error, output |
| Stats | kind (`rule`/`trigger`), key, count, failures, p50_ms, p95_ms, max_ms, mean_ms, mean_queue_ms |
| SampleRecord | at_ms, cpu_user_ms, cpu_sys_ms, rss_bytes, db_bytes, open_fds |
| LiveEvent | `type` plus one field: `fired {event}`, `probe {probe}`, `run_started {run}`, `run_finished {run}`, `step {step}`, `config_reloaded {errors}`, `dispatched {event_id, rules}` (once the engine has handled an event: the rules that got a run for it, started, queued or refused; rules whose `if` was false are not listed, so each listed rule ends one run for the event). Live events are notifications: a `step`'s out/err are cut to 1 KiB (with `out_truncated`/`err_truncated` set), a `probe` has no `output`, and `fired` data over 1 KiB becomes `{truncated: true, bytes, head}`; the full records come from `/api/runs/{id}`, `/api/probes` and `/api/events` |

### 10.3 MCP server

Streamable HTTP at `/mcp`; server name `firewhen`. Results are JSON text plus structured content.
The server's instructions summarise the config format, point to the web page (for the user to
see triggers, rules and runs; with `web: false`, the agent answers in the conversation instead
and mentions `settings` `web: true` only if the user asks to see the page) and name the
`firewhen` skill.

| Tool | Arguments | Returns |
|---|---|---|
| `list` | | Listing |
| `get` | `kind`, `name` | ObjectFile |
| `put` | `kind`, `name`, `yaml`, `if_match?` | PutOutcome |
| `delete` | `kind`, `name`, `if_match?` | `{deleted: true}` |
| `test` | `rule`, `event?` (`{trigger?, value?, prev?, data?}` with at least one of trigger, value, data; any other JSON becomes `data`; other fields beside those are refused), `execute?` | TestReport |
| `emit` | `trigger`, `payload?`, `wait?` (a duration, as REST's `wait`) | EmitResult |
| `runs` | `id?`, `rule?`, `status?`, `since_ms?`, `limit?`, `stats?` | RunDetail, [RunSummary] or [Stats] |
| `settings` | `paused?`, `web?`, `history_max_bytes?`, `failures?` (`""` removes it) | DaemonStatus; with no arguments it changes nothing (the status) |

### 10.4 Web page

Served at `/`, self-contained (no external resources), updated live from `/api/stream` (never
polls).

- **Off:** with `web: false`, every page path answers 404 with a short text naming the
  `PATCH /api/settings {"web": true}` and MCP `settings` ways to turn it back on; `/api/*`,
  `/mcp`, `/healthz` and `/login` keep working.

- **Header:** a PAUSE button (the emergency stop, §8.1; one click) left of the live
  indicator; while paused it reads RESUME, and a banner on every page says so. The live
  indicator reads `live` while connected, or, in yellow, `update ready` (click: reload) once a
  status reports another `build` than the first one the page saw.
- **Overview:** events fired since start (the start shown in UTC), CPU, memory, database size vs
  cap (a gear changes the cap), dropped records, config errors, history counts; triggers (wake, next wake, value,
  last fired, error, Emit); rules (on, last run, status, active runs). Every trigger name on
  the page (tables, runs, editor) has its type's icon before it, with the type as tooltip;
  the icon is drawn by the page and is not part of the name or the file. Both tables sort by any
  column and have a selection column (the header box selects all or none) with Disable, Enable
  and Delete for the selection (Delete asks first).
- **Emit:** when a trigger's rules read none of `event.data`, its Emit button emits `{}` at once;
  otherwise it opens a box for the payload, prefilled with each field they read: `""`, or for a
  field the trigger's own source supplies, a typed sample (every/cron/at `scheduled_ms` = now, file
  `paths` = `[""]`, stream `line` = `""`), since a manual emit replaces the source's data. The
  outcome (`note`) shows as a notice. Disabled or unloaded triggers can't be emitted.
- **Editor:** YAML per object; Validate, Save (with `If-Match`), Revert, Duplicate, Delete; rules:
  Test (dry run) and Run now; triggers: Emit, with the payload prefilled as above. Duplicate opens
  a new object (`#/new/<kind>?copy=<name>`) with that one's saved text and the first free name of
  `<name>-copy`, `<name>-copy-2`, …; nothing is saved until Save, and a note says a saved copy runs
  beside the original (a rule's copy on the same triggers). Web page only: an agent copies with
  `get` then `put`. A new object starts from a
  Template menu: a starter with the common options, commented, or one of the examples
  (`/api/templates`; trigger examples are named by type, e.g. "Cron: a schedule, with a probe
  (fires when a value changes)");
  picking one replaces the text (asking first if it was edited); a new rule opened for one
  trigger keeps that trigger as its `on:`. The starters mention `once` and `enable`/`disable`;
  a rule test shows an `enable`/`disable` step's triggers as links.
- **Runs:** filterable list; run detail with the event, the rule as it ran, a step timeline
  (parallel steps side by side), exit codes and output (an `enable`/`disable` step's output is
  a line per trigger).
- **Performance:** per rule and trigger: count, failure rate, p50/p95/max duration, queue time;
  service CPU and memory over time; database size vs cap.

### 10.5 CLI

`firewhen serve | validate | emit <trigger> [json] [--wait <duration>] | call <server> <tool> [json] |
test <rule> [json] [--execute] | status | vacuum`, with global `--data` (env `FIREWHEN_DATA`;
default as in §2) and `--config` (env `FIREWHEN_CONFIG`; default `<data>/config`); `serve` takes
`--listen`. Client
commands use `FIREWHEN_URL` (default `http://127.0.0.1:7790`) and `FIREWHEN_TOKEN` when set.
`FIREWHEN_LOG` sets the log filter (default `info`).

## 11. Security

- The API can create `exec` and `script` rules, so it can run any command the service can run.
- Loopback only (`127.0.0.1:7790`).
- **Host check:** `Host` must be `127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>` or listed
  in `allowed_hosts`; else 403. Stops DNS rebinding.
- **Origin check:** requests other than GET/HEAD that carry `Origin` must come from an allowed
  host; else 403. Stops cross-site posts. Requests without `Origin` (CLI, MCP clients) pass.
  The one exception: page emits (§4.2.6), `Origin: null` with the trigger's own key, to
  `POST /api/events/<name>` only (and its preflight).
- **Optional token:** with env `FIREWHEN_TOKEN` set, every request except `/healthz` needs
  `Authorization: Bearer <token>` or cookie `firewhen_token`; `GET /login?token=…` sets the cookie.
  A page emit needs the trigger's key instead.
- **Response headers:** every response, the guard's 401 and 403 included, carries
  `X-Content-Type-Options: nosniff`. The page's files also carry `X-Frame-Options: DENY` and
  `Content-Security-Policy: default-src 'self'; img-src 'self' data:; object-src 'none';
  base-uri 'none'; form-action 'self'; frame-ancestors 'none'` (defence in depth: the page
  builds its DOM from text nodes only).
- **Files:** the data directory and history are private to the user (§2); API writes keep a
  file's permissions (§4).
- **Parsing:** YAML has a size budget (§4); request bodies are capped (2 MB REST, 4 MB MCP).
- **http steps:** an https → http redirect fails the step (§6.2).
- Templates never pass through a shell or an interpreter: `script` text is literal (§6.1.1), so
  event data reaches it only as environment variables or stdin. Secrets belong in the service's
  environment or the OS's secret store (macOS Keychain, Linux Secret Service), read by a `bin/`
  script, not in config. Commands run as the user, with the user's files and programs.
- **Embedded scripts:** a `script` is written to a temporary file with mode 0700 (owner only)
  and removed when the run ends; it is never written into the config directory or history.
- **No `unsafe`** outside two audited places (§14).

## 12. Performance and resource targets

| Target | Value |
|---|---|
| idle CPU | ~0 % |
| idle wakeups | < 1 per second |
| memory | < 30 MB resident when idle |
| event → start of an in-process action | < 1 ms (p99) |
| history writes | never delay a trigger or run |

## 13. Known limits

- **Login session:** a launchd agent, and a systemd user unit without lingering, run only while
  the user is logged in. On Linux, `loginctl enable-linger <user>` starts the user manager at
  boot and keeps it after logout; `scripts/install.sh` only prints that hint.
- **File changes while not watching:** a file trigger wakes only on changes made while its watch
  runs. Changes made while firewhen is stopped are not reported, nor, in principle, one made in
  the few milliseconds a new watch takes to start (none missed in 450 tries on macOS, §15).
- **Linux file watching:**
  - inotify needs one watch per folder of a recursive tree, from `fs.inotify.max_user_watches`
    (8,192 by default on kernels before 5.11; newer kernels scale it with memory). Past it, the
    path is polled (§4.2.5): it keeps working, at the cost of a scan per interval.
  - A folder root whose parent folder is renamed keeps being watched, but its changes are
    reported under the old paths: inotify gives no signal for it (macOS notices).
  - Network filesystems (NFS, SMB) and WSL's Windows drives (`/mnt/c`) usually give no inotify
    events: use `poll:` there.
- **Data directory default:** it follows `XDG_DATA_HOME` in each process's own environment. A
  service manager rarely has the shell's value, so with `XDG_DATA_HOME` set only in a shell, the
  CLI's local commands (`validate`, `vacuum`) look in another folder than the service: pass
  `--data`, or set the variable for the service too.
- **Container (Dockerfile):** commands run in busybox; when Docker runs in a VM, host edits in a
  bind mount may give no file events (Colima `mountInotify: false`), so the image polls, and
  each scan blocks on virtiofs once per entry (§15). It needs `--init` (§2). As uid 65534 it
  can't write a bind-mounted host folder owned by someone else: run it with
  `--user <owner uid>:<gid>`.
- **MCP sign-in:** only static headers; servers that need OAuth sign-in are not supported yet.

## 14. Accepted implementation decisions

| Decision | Reason |
|---|---|
| Rust (edition 2024, toolchain 1.100) | lowest idle footprint, no GC; direct access to FSEvents and inotify |
| Cargo workspace, one crate per component, shared core crate of types and traits | components can be built and changed without touching each other's files |
| tokio, 2 worker threads; one SQLite writer thread | bursts or slow templates can't stall timers; fixed, small thread count |
| `cel` crate for CEL | maintained, has regex/JSON/time features |
| `serde-saphyr` for YAML, with a parse budget (§4) | `serde_yaml` is deprecated; serde-saphyr's default budget (64 MiB of text, a million replayed alias events) let a 1.3 KB file reach 85 MB resident before refusing it; the budget refuses it at 7.6 MB |
| `fw-watch`: our own native watching. macOS: an FSEvents stream per watch, callbacks on a dispatch queue, from the event id taken before setup. Elsewhere: one process-wide notify watcher (inotify on Linux) that routes events by path, watches file roots through their folder (the file itself when the folder can't be listed) and lists new folders. Poll mode: notify's poll watcher | notify's FSEvents watcher runs a thread per watcher and wakes it every 0.5 s to check for a stop (9.0.0, added for its issue #1013): ~11 context switches/s each while idle; ours has no thread and no timer. One inotify instance per watch hit the per-user default of 128 (`fs.inotify.max_user_instances`, shared with editors) at about 128 file triggers, each with its own thread. inotify watches a file by inode, so an atomic save ended the watch. notify never reports files created in a new folder before it watches that folder (notify 9.0.0 `inotify.rs`), so the new folder is listed |
| `objc2-core-services`, `objc2-core-foundation`, `dispatch2` (macOS) | the objc2 project's bindings to FSEvents, CoreFoundation and GCD; notify already uses the first two; existing safe FSEvents crates run their own run-loop thread or are unmaintained |
| `unsafe_code = "deny"` for the whole workspace; allowed only in `fw-watch/src/fsevents.rs` (FSEvents, its context kept alive by FSEvents' own retain and release callbacks) and firewhen's `sampler::rusage_self` (`getrusage`) | the user-facing crates stay safe Rust. `getrusage` has no safe wrapper in std or rustix (1.1.6); `nix` would be a new dependency. Process groups are signalled with rustix's `kill_process_group`, and the data directory is locked with std's `File::try_lock` |
| `croner` for cron, `chrono-tz` for time zones, `iana-time-zone` for the system zone | maintained; the zone database is built in (the container has none); service managers set no `TZ` |
| `rusqlite` with bundled SQLite; WAL, `synchronous=NORMAL` | no system library; an app crash loses nothing |
| History queue bounded by bytes as well as records; batches commit at a byte budget; a batch that doesn't fit is written in pieces (§8, §9) | a step record carries up to 2 × `output_max_bytes`, so 10,000 queued records could hold about 1.3 GB at the default cap while the writer was stuck; one batch larger than the free space lost all its records, rollups included |
| Stream events stored without `json`; it is parsed from the line on read | storing both kept a JSON line about 2.2 times over, so lines from about 30 KB on exceeded the 64 KB event limit and were lost |
| Live events carry slim payloads, built only while someone subscribes | each SSE subscriber got its own copy of every step's full output (up to 2 × 64 KiB), and trigger tasks built them with no subscriber; the page reads only ids and names from them |
| `reqwest` + rustls with the aws-lc-rs provider + `rustls-platform-verifier`; redirects as reqwest's default, minus https → http | some TLS-inspecting proxies sign with ECDSA P-521, which ring cannot verify (§15); the platform verifier trusts the OS store, and so a proxy's root installed there. A downgrade would send the request, and any custom headers, in clear text |
| `rmcp` (official SDK) for MCP client and server | streamable HTTP both ways |
| `axum` for HTTP, `TCP_NODELAY` on every accepted connection; `rust-embed` for web files | one server for REST, SSE, MCP and the page. MCP and SSE replies go out as several small writes: with Nagle's algorithm and Linux's delayed ACK each MCP call took about 45 ms, with `TCP_NODELAY` 0.36 ms (§15) |
| `memory-stats` with `always_use_statm` | on Linux one 32-byte read of `/proc/self/statm` per sample instead of parsing all of `/proc/self/smaps` |
| Private data directory: created 0700, database 0600, tightened at each start (§2) | on macOS every account shares the `staff` group, so 0755/0644 let other accounts read history (step output, event data) |
| launchd agent (macOS), systemd user unit (Linux); binary in `~/.local/bin` | starts at login without a terminal; restarts after a crash; no daemon of our own. The plist is edited in place so kept secrets never pass through `plutil`'s arguments; the unit is rewritten but keeps its `Environment=` lines; `KillMode=mixed` gives the same soft stop as launchd (systemd's default signals every process at once, so runs would end killed rather than cancelled) |
| No reaping as process 1; containers use an init (`--init`) and firewhen warns without one | reaping with `waitpid(-1)` would take the exit statuses tokio waits for |
| Dockerfile: builder `rust:1.100-alpine` → runtime `busybox:1.37-musl`, user 65534; an optional extra root CA as a build secret | static musl binary for CI or any Linux host; unprivileged at run time; builds behind a TLS-inspecting proxy |
| IDs: unix ms × 1024 + counter (time-ordered integers), taken after a run's start time | ids before the row is written; time order for trimming, and for bounding `since` queries by id |
| Page emits: a key file per trigger, read at each request, written by the user's own rule; `wait` follows live events, ended by `dispatched` | the rule that writes the page can rotate the key with it, and firewhen keeps no key store; config holds a path, never the secret (§11). Without `dispatched`, a waiter can't tell "no rule will run" from "not started yet" |
| `script:` runs the literal text as a temporary file through its `#!` interpreter | event data spliced into code runs as code; passed through env it stays data, so templates never reach an interpreter (§11). A file with a shebang is the one way to run shell, Python or anything else without a runner and API shape per language; the file is private and removed after the run |

## 15. Verified platform notes

Measured during development on macOS 26 (Apple silicon) and, where marked, Linux (Debian bookworm,
aarch64, in containers under Colima). Dates are 2026-11-26 to 2026-11-28.

- Colima (Virtualization.framework, virtiofs, `mountInotify: false`): host edits inside a virtiofs
  bind mount produced no inotify events in a container (tested with `inotifyd`).
- Process start cost per run: `/usr/bin/true` 1.9 ms, `bash -c :` 2.5 ms, `curl --version` 6.7 ms.
- Behind a TLS-inspecting proxy whose chain had an ECDSA P-521 signature, rustls with the ring
  provider failed `https://example.com/` in a container with
  `UnsupportedSignatureAlgorithmForPublicKeyContext` (ecdsa-with-SHA256 by a P-521 key); ring
  has no P-521. Containers also need such a proxy's root certificate added.
- Native (2026-11-27, release build under launchd): links only `libSystem`, `libiconv`,
  CoreFoundation, CoreServices and Security; 18 MB resident. Idle, with no client: empty config
  10.8 context switches/s, the six example triggers 22/s; macOS's idle-wakeup counter stayed at
  0–1 for both, against 0 for `sleep`. Those switches came from notify's FSEvents watcher
  (below). Under launchd with no `TZ` and the system zone Europe/London, an `at` time of 09:00 on
  2027-07-01 was due 08:00 UTC (BST).
- Idle wakeups (2026-11-27, `top` `csw` over 120 s): with notify 9.0.0's FSEvents watcher, about
  11 switches/s per watcher (empty config 10.3/s, three file triggers 35/s); a test program
  watching one folder with notify 8.2 had 0 in 60 s, with notify 9.0 669. With file watching
  set to poll at 1 h, the rest of the service was 0.07–0.09/s (time and stream triggers add
  nothing; an open web page 0.19/s; a standing MCP session 0.11/s). With `fw-watch`: empty
  config under launchd 0.16/s (one web page open), three file and three time triggers
  0.075/s; 5 threads; about 17–22 MB resident. The container on Linux (inotify, a file trigger)
  had 2 switches in 60 s.
- FSEvents: starting a watch through `fw-watch` took 1–4 ms (release and debug builds), at most
  20 ms with six starting at once or with 40,000 writes running. Of 450 changes made right after
  `watch()` returned, none were missed; 208 of 210 made just before it were still reported.
  Debug test runs on the day `fw-watch` was written measured 104–154 ms (notify's `watch`
  160–360 ms); that did not reproduce, cause unknown. After `FSEventStreamRelease`, FSEvents
  released the stream's context asynchronously (within milliseconds, not on the stream's queue).
- BSD `tail -F` wakes once a second to check for a replaced file (1.34 switches/s); `tail -f`
  had none. The examples keep `-F`, which follows rotated logs.
- Container at idle, `file_poll_interval: 2s`, with the examples (then seeded) as objects: 11.5
  context switches/s over 40 s, all in the two poll threads (config folder 8.5/s, `/data/inbox`
  3/s); every other thread ~0; CPU 0.01–0.12 %; 17.8 MB resident; 6 threads.
- YAML alias bomb (serde-saphyr 2.2.0, a throwaway program): 1.3 KB of nested anchors reached
  85.5 MB maximum resident under the default budget before being refused; under firewhen's
  budget it was refused at 7.6 MB (3.8 MB baseline).
- **Linux** (2026-11-28, `rust:1.95-bookworm`, non-root user, repository mounted read-only):
  - The build needs only Rust and a C compiler (gcc; no cmake). `cargo test --workspace --locked`:
    321 passed, 0 failed; `cargo clippy --workspace --all-targets -- -D warnings` clean.
  - MCP `tools/list` over one connection: 45.5 ms per call without `TCP_NODELAY` (0.5 ms on
    macOS), 0.36 ms with it. `GET /api/status`: 0.9 ms.
  - inotify: with one watcher per trigger, 140 file triggers made 128 inotify instances and 187
    threads, and 13 triggers failed (`Too many open files`); with the shared watcher, 50 watches
    use 1 instance, 1 inotify thread and 1 lister thread. An atomic save
    (`printf two > .tmp && mv .tmp watched.txt`) used to leave a watched file unwatched until the
    next minute check; it now keeps waking.
  - As process 1 without an init, 5 runs of `sh -c "sleep 0.2 &"` left 5 zombie `sleep`
    processes; with `docker run --init`, none. The start-up warning prints; the time zone line
    read `time zone Etc/UTC (from the system's time zone)`; data directory 0700, database 0600;
    SIGTERM stopped it cleanly.
  - Memory readings: `/proc/self/smaps` was 1,675 lines (49 KB) for an idle service; `statm` is
    one short line.
- **Linux, `scripts/install.sh`** against systemd 252 as process 1 (a privileged Debian bookworm
  container, a test user with lingering, the Linux binary and a stub cargo):
  - Without a user manager it refused and wrote nothing.
  - Fresh install: `systemd-analyze --user verify` clean; the unit active; `LANG` and `PATH` in
    the process environment.
  - Re-install over the user's lines (a token, `"FOO=bar baz" LANG=de_DE.UTF-8`, an
    `EnvironmentFile=` with a secret, `FIREWHEN_LISTEN` on port 7791): all kept, the user's `LANG`
    won, a new process; the `/healthz` wait used port 7791 while the API answered 401. A drop-in
    `FIREWHEN_LISTEN=0.0.0.0:7792` was honoured; re-running added no second `LANG` line.
  - Without lingering (a `su -l` session) the hint printed.
  - A restart during `sleep 300 & sleep 300` recorded the run `cancelled` (`shutdown`), with no
    `sleep` left.
  - Uninstall removed the unit, its symlink and the binary, kept the data and named the drop-in
    folder.
- **macOS, `scripts/install.sh`** on a copy with a temporary `HOME` and stub `cargo`,
  `launchctl` and `curl`: an existing plist with secrets, a user `LANG`, an extra key and
  `FIREWHEN_LISTEN=0.0.0.0:7795` kept all of them, got new `ProgramArguments` and `PATH`, and the
  readiness check used `127.0.0.1:7795`; no secret appeared in `plutil`'s arguments.
- **Docker image** (built, run with `--init` and a new volume): `/healthz` answered `ok` and the
  `HEALTHCHECK` reported healthy; firewhen ran as uid 65534 and every file in `/data` was owned by
  it. A bind mount of a folder owned by another user failed as 65534 and worked with
  `--user <owner>`.

## 16. Verification

- `cargo fmt --check`; `cargo clippy --workspace --all-targets -- -D warnings`;
  `cargo test --workspace` on macOS and on Linux (a `rust:1.100-bookworm` container);
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`; `node --check web/app.js`.
- Each component has unit tests for its behaviour.
- End-to-end test (temp data dir, real HTTP): an `every` trigger fires a rule; a probe fires only
  on change; `settle`; emit; parallel and conditional steps; history, stats and cap trimming; PUT
  `If-Match` conflict; `script` steps run literal text through their shebang (event data
  through `env` stays text, the event on stdin, an arbitrary interpreter, a failing exit code);
  Host and Origin rejection; the token; page emits (`Origin: null` with the trigger's key fires, and with `wait` returns the run's status and output; a wrong key, a
  key file others can read, a trigger without `page_key_file`, and other paths from
  `Origin: null` get the same 403; the preflight's CORS headers); `wait` on a plain emit
  (a run's result; no listening rule returns at once); MCP `list`/`put`/`emit`; trigger
  state survives a restart and `vacuum` waits for the service to stop; pause survives a
  restart; `enabled:` lines and the history cap through the API; a `once` trigger turns itself
  off before its rule runs (and counts as fired without one) and `enable`/`disable` steps turn
  triggers back on; `web: false` and back through the API; a new data dir has no triggers or
  rules; the data dir and database are private (0700/0600, and tightened at start); `emit` steps
  chain rules (kind `rule`, data, `tz` and `date()`) and a self-emitting rule stops after 8
  emits; with `failures` set, a failed run emits that trigger once (a failing alert rule and test
  runs don't), and removing it stops that.
- Native, macOS: `scripts/install.sh` → it answers at `/healthz`; `launchctl print` shows the
  agent running with the plist's PATH; `otool -L` lists only macOS system libraries; with an
  empty environment it uses the system time zone; a variable added to the plist survives a
  re-install; the examples' `file: ../inbox` and `tail -F ../app.log` fire, and the inbox rule's
  `bin/note` runs. A new data dir lists no triggers or rules, and the Template menu lists the
  examples.
- Native, Linux: `scripts/install.sh` under a systemd user manager → the unit is active and
  passes `systemd-analyze --user verify`, its process has the unit's `PATH` and `LANG`,
  `Environment=`/`EnvironmentFile=` lines survive a re-install, and `scripts/uninstall.sh` keeps
  the data and drop-ins (§15).
- Container: the image builds, runs as uid 65534 with `--init`, and answers `/healthz` (§15).
