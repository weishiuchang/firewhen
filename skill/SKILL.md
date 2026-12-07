---
name: firewhen
description: Use when the user wants something done automatically when something happens, on a schedule or on a change ("when X happens do Y", "notify me when …", "watch this page", "run this every …", "set up a trigger"), or asks about firewhen triggers, rules or runs (why something ran, didn't run or failed). Creates, tests and inspects them through the firewhen MCP tools or its REST API at http://127.0.0.1:7790.
---

# firewhen

firewhen is a service on the user's machine that fires actions when something happens. A
**trigger** wakes (on a schedule, a file change, a line from a long-running command, or an emitted
event), can **probe** a value on each wake and then fires only when the value changes. A **rule**
listens to triggers, checks a condition and runs **steps**: `exec` (a command or existing
script), `script` (an embedded script with a shebang), `http` (a request), `mcp` (a tool call),
`enable`/`disable` (turn triggers on or off) or `emit` (fire a trigger). Each trigger and rule is one YAML file; the files are the source of truth and changes apply at once. Full field
list: [reference.md](reference.md).

## Reaching it

Check it is up: `curl -sS http://127.0.0.1:7790/healthz` prints `ok`. If the connection is
refused, the service is not running: tell the user (the install command in firewhen's README,
`curl -fsSL https://github.com/weishiuchang/firewhen/releases/latest/download/install.sh | bash`,
installs and starts it); don't start it yourself.

**The web page** at **http://127.0.0.1:7790/** shows every trigger and rule with its state, the
run history with each step's output, and an editor. Users can turn it off and work with
firewhen only through you, so check `web` in the status (MCP `settings` with no arguments, or
`GET /api/status`) before pointing them there:

- `web: false`: don't turn it on yourself. Answer in the conversation: summarise `list` (each
  trigger and rule, whether it is enabled and valid, its last run and status, any error) and
  `runs` (status, reason, the output of a failed step). Only if the user asks to see something
  in a browser, mention that the page can be turned on (`settings` with `web: true`, or
  `PATCH /api/settings {"web": true}`).
- `web: true`: when the user wants to see triggers, rules or runs for themselves (or a long
  listing would be easier to browse there), give them the URL, with a direct link where it
  helps: `/#/edit/trigger/<name>`, `/#/edit/rule/<name>`, `/#/runs/<id>`, `/#/runs?rule=<name>`.

**MCP** (preferred): when a `firewhen` MCP server is connected (`http://127.0.0.1:7790/mcp`), use
its tools. Harnesses may prefix the names (`firewhen_list`, `mcp__firewhen__list`).

| Tool | Arguments | Returns |
|---|---|---|
| `list` | | every trigger and rule: file info (`valid`, `error`, `hash`) and live status |
| `get` | `kind` (`trigger`/`rule`), `name` | `{info, text}` |
| `put` | `kind`, `name`, `yaml`, `if_match?` | `{info, created, warnings}`; invalid YAML returns `errors` and changes nothing |
| `delete` | `kind`, `name`, `if_match?` | `{deleted: true}` |
| `test` | `rule`, `event?` (`{trigger?, value?, prev?, data?}`), `execute?` | dry run report; `execute: true` really runs it |
| `emit` | `trigger`, `payload?`, `wait?` (`30s`, max `5m`: answer after the runs, with `runs`) | `{event_id, fired, note, runs?}` |
| `runs` | `id?`, `rule?`, `status?`, `since_ms?`, `limit?`, `stats?` | one run's detail, recent runs, or per-rule stats |
| `settings` | `paused?`, `web?`, `history_max_bytes?`, `failures?` | the status (`paused`, `web`, `failures`, `fired`, history size and cap); with arguments, changes them first |

**REST** otherwise, with `curl`. Send YAML with `--data-binary` (`-d` drops newlines). Leave out
`-f` so error bodies (`{"error", "errors"}`) show. When the service has a token, requests need it;
the helper below adds it from `FIREWHEN_TOKEN` without printing it. A 401 means the service has a
token and this shell lacks it: ask the user to export it; never echo it. One example per line:

```bash
fw() { local p=$1; shift; curl -sS ${FIREWHEN_TOKEN:+-H "Authorization: Bearer $FIREWHEN_TOKEN"} "$@" "http://127.0.0.1:7790$p"; }
fw /api/list
fw /api/rules/morning-disk                                    # {info, text}; ETag = info.hash
fw /api/validate/rule -X POST --data-binary @- <<'EOF'        # {ok, errors, warnings}; also /api/validate/trigger
on: weekday_9am
do: [{exec: [df, -h, /]}]
EOF
fw /api/rules/morning-disk -X PUT -H 'If-Match: "<hash>"' --data-binary @- <<'EOF'
on: weekday_9am
do: [{exec: [df, -h, /]}]
EOF
# PUT: 201 created, 200 replaced, 409 stale If-Match (omit it to create or overwrite), 422 invalid
fw /api/rules/morning-disk -X DELETE
fw /api/rules/morning-disk/test -X POST -d '{}'                # dry run; add "execute": true to run it
fw /api/events/release -X POST -d '{"service": "api"}'          # emit
fw '/api/runs?rule=morning-disk&limit=10'                      # also status, since, until, before (ms, ids)
fw /api/runs/<id>                                              # event, step output, the rule as it ran
fw '/api/probes?trigger=status_page&limit=5'                   # probe values and errors
fw '/api/stats?rule=morning-disk'                              # count, failures, p50/p95 (last 24 h)
fw /api/status                                                 # paused, web, failures, fired, history size and cap
fw /api/settings -X PATCH -d '{"web": true}'                   # also "paused", "history_max_bytes", "failures"
```

## Workflow

1. `list` first: reuse existing triggers; note files with `valid: false` and their `error`.
2. Draft the trigger and rule. Name = file stem, `^[a-z0-9][a-z0-9_-]{0,63}$`.
3. If the rule posts, sends, deletes or changes anything (messages, tickets, files, `POST`/`PUT`/
   `DELETE` requests, MCP write tools), show the YAML to the user and get a yes first.
4. Validate (REST `POST /api/validate/…`; over MCP, `put` validates and refuses bad YAML).
5. `put` the trigger, then the rule; read `warnings` (e.g. an unknown trigger in `on:`).
6. `test` the rule (dry run): check `gate.result`, each step's `gate` and rendered `action`, and
   any `error`. Pass `event: {data: {...}, value: ...}` to test with realistic data.
7. Run it once for real when that is safe: `test` with `execute: true` (skips cooldown and the
   rule's `if`), or `emit` the trigger to exercise the whole path, with a payload holding every
   field `list` shows in its `trigger_status[].data_used`. Then `runs` with the rule name,
   and `runs` with an `id` for exit codes and output.

Editing: `get`, change the text, `put` with `if_match` = `info.hash`. An error with
`current_hash` means someone changed the file since: `get` again and redo the edit. Copying:
`get`, then `put` under a new name; a copied rule runs on the same triggers as the original, so
each event runs both until its `on:` or steps change.

Why didn't it fire or run? `list` shows per trigger `next_ms`, `last_wake_ms`, `last_fired_ms`,
`value`, `error`, and per rule `last_run_ms`, `last_status`, `cooldown_until_ms`. Common causes: the
first probe value is a baseline (never fires); the value didn't change; the rule's `if` was false
(no run is recorded); cooldown (`skipped` runs) or overlap (`dropped` runs); `enabled: false`.

## Config in brief

- Trigger: at most one of `every`, `cron`, `at`, `file`, `stream`; none = event-only (fired by
  emit). Optional `if` (checked before the probe), `probe` (an action), `value` (an expression),
  `settle` (fire only once the value, or a burst of wakes, has been stable this long), `once: true`
  (fire once, then turn off: firewhen writes `enabled: false`; enabling it again re-arms it).
- Rule: `on` (trigger or list), `do` (steps), optional `if`, `cooldown`, `concurrency`,
  `overlap` (`queue`/`drop`/`replace`), `timeout`, `templates` (named texts, such as prompts).
- Step: one action (`exec` or `script` + `stdin` (text, or `{template: <name>}` from the rule's
  `templates`)/`env`/`cwd`, `http`, `mcp`, `enable`/`disable` with
  trigger names, or `emit: <trigger>` with optional `data:`) or `parallel: [steps]`; with `id`,
  `if`, `timeout` (10 m), `retry`, `on_error` (`stop`/`continue`).
- `emit` fires a trigger (its `if`, `value`, `settle`, `once` apply), kind `rule`, `data` as
  `event.data`; not firing is ok (`steps.<id>.json.fired`); a chain stops after 8 emits in a row.
- Failed runs: `failures: <trigger>` in the settings (MCP `settings`, `PATCH /api/settings`)
  makes firewhen emit that trigger, kind `rule`, data `{rule, run, status, error, trigger,
  event}`, whenever a run fails or times out (not test runs; not runs on that trigger itself).
  When you set up unattended rules for the user, offer this once, with a rule that tells them.
- Expressions are CEL; action strings are templates: `{{ expr }}`, except `script` text.
- Exec never uses a shell; `config/bin/` is first on `PATH`; steps get the event as JSON on stdin
  unless `stdin` is set. `exec` runs commands and existing scripts by name or path
  (`exec: [my-script, arg]`). `script:` embeds the text in the rule and runs it through its
  shebang (`#!/bin/sh`, `#!/usr/bin/env python3`, …), with the same `stdin`, `env` and `cwd`.
  The script is literal: pass values through `env` (`env: {FILE: "{{ event.data.paths[0] }}"}`,
  then `"$FILE"` in shell or `os.environ["FILE"]` in Python), never `{{ }}` in it. `note` below
  is the seeded `bin/note` script: it prints its arguments, and the output shows in the run.

## Examples

Each block holds one or two files, separated by `---`: put them one at a time, with the `kind`
and `name` from each file's first comment. The names avoid the built-in examples' names (the web page's templates).

```yaml
# 1. trigger weekday_9am: on a schedule
description: 09:00 Monday to Friday, in the service's time zone.
cron: "0 9 * * 1-5"
---
# rule morning-disk
on: weekday_9am
do:
  - exec: [df, -h, /]
    stdin: ""
```

```yaml
# 2. trigger status_page: a JSON endpoint changes (first fetch is a baseline)
every: 5m
probe:
  http: {url: "https://status.example.com/api/v2/status.json"}
  timeout: 20s
value: probe.json.status.indicator
---
# rule status-changed
on: status_page
do:
  - exec: [note, "status went from {{ event.prev }} to {{ event.value }}"]
    stdin: ""
```

Without `value`, the value is the whole response body, so any change fires (pages with
timestamps fire every time); extract what matters, e.g. `value: probe.out.contains("Sold out")`.

```yaml
# 3. trigger disk_full: a condition held for 10 minutes
every: 1m
probe:
  script: |
    #!/bin/sh
    df -P / | awk 'NR==2 {print $5+0}'
value: probe.json > 90
settle: 10m
---
# rule disk-alert: only the change to true
on: disk_full
if: event.value == true
cooldown: 1h
do:
  - exec: [note, "the disk has been over 90% full for 10 minutes"]
    stdin: ""
```

```yaml
# 4. trigger release: event-only; emit it with {"service": "api"}
description: Fired by a script or an agent after a release.
---
# rule after-release: parallel steps, then a check on a result
on: release
if: has(event.data.service)
do:
  - parallel:
      - id: health
        http: {url: "https://example.com/"}
        retry: {attempts: 3, backoff: 5s}
        on_error: continue
      - exec: [note, "released {{ event.data.service }}"]
        stdin: ""
  - if: "!steps.health.ok"
    exec: [note, "health check failed: HTTP {{ steps.health.status }} {{ steps.health.error }}"]
    stdin: ""
```

```yaml
# 5. trigger log_errors: each new log line that matches
stream: [tail, -n, "0", -F, /var/log/app.log]
if: wake.data.line.matches("(?i)error|fatal")
---
# rule log-error-note: at most one run per 15 minutes
on: log_errors
cooldown: 15m
do:
  - exec: [note, "{{ event.data.line }}"]
    stdin: ""
```

```yaml
# 6. rule inbox-ingest: combine trigger states; call an MCP tool (needs a trigger named inbox)
on: inbox
if: "!(has(state.disk_full) && state.disk_full.value == true)"
do:
  - mcp:
      server: local-tools # placeholder: an entry under mcp_servers in config/firewhen.yaml
      tool: ingest        # placeholder tool name
      args: {paths: "{{ event.data.paths }}"} # a lone {{ }} keeps the list type
    timeout: 2m
```

```yaml
# 7. trigger deploy_error: only the first error line after each deploy
stream: [tail, -n, "0", -F, /var/log/app.log]
if: wake.data.line.contains("ERROR")
once: true          # fires once, then firewhen writes enabled: false into this file
---
# rule rearm-on-deploy: each deploy turns it back on (needs an event-only trigger named deploy)
on: deploy
do:
  - enable: deploy_error    # a list for several; `disable:` turns triggers off
```

```yaml
# 8. trigger run_failed: event-only; firewhen fires it for every failed or timed-out run once
#    firewhen.yaml has `failures: run_failed` (MCP settings {failures: run_failed})
description: A run failed.
---
# rule tell-me: event.data = {rule, run, status, error, trigger, event}
on: run_failed
cooldown: 5m
do:
  - exec: [note, "{{ event.data.rule }} {{ event.data.status }}: {{ event.data.error }} (http://127.0.0.1:7790/#/runs/{{ event.data.run }})"]
    stdin: ""
```

```yaml
# 9. rule after-backup: one rule starts another with data (needs event-only backup_done)
on: weekday_9am
do:
  - id: backup
    exec: [note, "backed up"]
  - emit: backup_done                  # kind "rule"; a chain stops after 8 emits in a row
    data: {log: "{{ trim(steps.backup.out) }}"}
```

```yaml
# 10. trigger first_unlock (macOS): the first wake of each local day (days start at 04:00)
stream: [macos-notifications, com.apple.screenIsUnlocked]   # the user copies it into bin/
value: date(wake.at - dur("4h"), tz)
```

The day comes from each wake's own time, so a sleeping computer can't make it miss the first
wake. A `once` trigger re-armed by a daily cron can: a missed cron time is noticed up to a
minute after the computer wakes, which can be after the first unlock.

```yaml
# 11. trigger backup_overdue: something stopped happening (no backup_done for 26 hours)
every: 1h
value: "!has(state.backup_done) || state.backup_done.fired == null || now - state.backup_done.fired > dur('26h')"
---
# rule backup-alert: only the change to true (the first hourly value is a baseline)
on: backup_overdue
if: event.value == true
do:
  - exec: [note, "no backup for 26 hours"]
    stdin: ""
```

```yaml
# 12. rule errors-after-deploy: two things together (log_errors within 10 minutes of a deploy)
on: log_errors
if: has(state.deploy) && state.deploy.fired != null && now - state.deploy.fired < dur("10m")
do:
  - exec: [note, "error right after a deploy: {{ event.data.line }}"]
    stdin: ""
```

```yaml
# 13. rule morning-summary: an agent run, its prompt kept in the rule (needs first_unlock)
on: first_unlock
do:
  - exec: [pi, -p, --no-session]       # the prompt goes on stdin, not in argv
    stdin: {template: summary.md}       # one of this rule's templates
    timeout: 15m
templates:
  summary.md: |
    Write my summary for {{ date(now, tz) }} to ../summary.html. Only read; never post,
    send, approve or change anything.
```

Keep prompts in `templates`: they are written with the rule through `put`, versioned with it,
and checked on save. On stdin, a prompt also stays out of the command line that `ps` shows.

## Expression gotchas

- Extra functions are global: `trim(s)`, `lower(s)`, `upper(s)`, `dur("10m")`, `json(x)`,
  `parse_json(s)`; not `s.trim()`. Standard CEL string functions are methods:
  `s.contains("x")`, `s.startsWith("x")`, `s.matches("re")`, plus `size(x)`.
- JSON integers are `int`, other numbers `double`. Comparing them works (`x > 90`); arithmetic
  mixing them is an evaluation error: write `double(x) * 100.0`.
- A missing field or variable is an error, not false: guard with `has(event.data.x)`.
  `state.<trigger>` exists only once that trigger has had a value or fired:
  `has(state.net) && state.net.value == true`. A `-` in a name reads as minus: use `_` in
  trigger names that expressions refer to, or `state["my-trigger"]` with `"my-trigger" in state`.
- Unknown functions and wrong argument counts fail when the file is put; missing fields fail only
  when evaluated: `test` shows those.
- `steps.<id>` holds `{ok, skipped, exit, status, out, err, json, error, duration_ms}`; fields
  without a value are null (`json` too, so `steps.x.json.y` can fail). A skipped step has
  `ok: false`, so `!steps.x.ok` is also true when `x` was skipped: add `&& !steps.x.skipped`
  when it matters. Steps that have not run are absent: `has(steps.x)`.
- A failed step stops the run (later steps don't run) unless it has `on_error: continue`.
- Times: `now`, `event.at` and `state.<t>.at` are unix seconds; `now_ms` and `*_ms` are ms;
  `dur()` returns seconds.
- Times of day are UTC unless you give a zone: CEL's `timestamp(now).getHours()` is the UTC
  hour. Pass `tz` (the trigger's or the service's time zone name): `timestamp(now).getHours(tz)`,
  `timestamp(event.at).getDayOfWeek(tz)` (0 = Sunday), `date(now, tz)` → `"2026-11-27"`
  (`date` needs the zone).
- YAML: quote string values (expressions, templates, cron) that start with `!`, `*`, `&`, `{`
  or `[`, or contain `: ` or ` #` (`if: "!steps.a.ok"`, `cron: "*/5 * * * *"`,
  `- "{{ event.value }}"`). Lists such as `exec: [df, -h]` stay unquoted.
- Templates render strings as-is, null as empty, everything else as compact JSON.

## Where it runs

- Natively on the user's machine, as the user, started at login: a launchd agent on macOS, a
  systemd user unit on Linux (from boot, if lingering is on). It can also run in a container,
  where commands run inside the container. Commands (exec steps, probes, streams) run with
  `config/bin/` first on PATH, then those of `~/.local/bin`, `~/.pi/agent/bin`, `~/.cargo/bin`,
  Homebrew or Linuxbrew, `/usr/local/bin`, the system directories and `/snap/bin` that exist, in
  the config directory (`config_dir` in the status; by default
  `~/.local/share/firewhen/config`); relative paths are from there. Give programs elsewhere by
  full path.
- Other scripts can fire triggers: `curl -sS -X POST -d '{"k": "v"}'
  http://127.0.0.1:7790/api/events/<trigger>`.
- System events (screen lock, network, power) are not built in: a `stream` trigger runs a
  watcher that prints one line per event (JSON lines arrive as `wake.data.json`). On macOS:
  distributed notifications, watched by name (a watcher for every name receives none) with the
  firewhen repository's `scripts/macos-notifications <name>…`, which the user copies into
  `config/bin/`: `stream: [macos-notifications, com.apple.screenIsUnlocked]`, each line
  `{name, object, info}`. On Linux: `dbus-monitor` (several lines per message: narrow it with a
  match rule and `if:`, or join lines in a script). README "System events".
- The API writes trigger and rule files, and in `config/firewhen.yaml` only `paused`, `web`,
  `history_max_bytes` and `failures` (MCP `settings`). Scripts in `config/bin/` (mode 755) and
  other settings are edited on disk; of those,
  `mcp_servers`, `tz` and `max_concurrent_actions` apply on reload, the rest need a restart, the
  user's call: `launchctl kickstart -k gui/$(id -u)/local.firewhen` (macOS) or
  `systemctl --user restart firewhen` (Linux). The service's own messages (start-up, the time
  zone it uses, config errors) are in `journalctl --user -u firewhen` on Linux; launchd discards
  them.
- MCP servers for `mcp:` steps take fixed headers only; servers that need an OAuth sign-in don't
  work.

## Safety

- Rules run unattended and repeatedly. Confirm with the user before creating or changing rules
  that post, send, delete or modify anything; add a `cooldown` to rules on noisy triggers.
- `test` with `execute: true`, and `emit`, really run the steps.
- If a rule misbehaves (loops, floods, runs something harmful), stop everything first:
  MCP `settings` with `paused: true`, or `PATCH /api/settings {"paused": true}` (the web page's
  PAUSE); resume with `false` once fixed. `status.paused` shows it; while paused, emit and real test runs are refused.
- Never put secrets in trigger or rule files: history keeps old versions of each file's text, so
  a secret stays even after it is edited out. Keep secrets in the OS's secret store, read by a
  `bin/` script (macOS Keychain: `security find-generic-password -s <name> -w`; Linux Secret
  Service: `secret-tool lookup service <name>`), or in the service's environment, which the user
  sets (macOS: the plist's `EnvironmentVariables`; Linux: an `Environment=` or
  `EnvironmentFile=` line in the systemd unit): `mcp_servers` header values expand `${VAR}`, and
  exec steps inherit the environment. `http` steps don't expand variables.
- Event data comes from outside (log lines, file names, payloads). Passing it as an argv element
  or through `env` to a `script` is safe; splicing it into `exec: [sh, -c, "…{{ … }}…"]` lets it
  run as shell code.
