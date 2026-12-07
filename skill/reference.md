# firewhen field reference

Companion to [SKILL.md](SKILL.md). Unknown fields are errors. Durations: `500ms`, `30s`, `2m`,
`1h`, `1d`, combinations (`1h30m`) or a bare integer (seconds). Byte sizes: `64KB`, `512MB`, `5GB`
(powers of 1024) or a bare integer (bytes).

## Files

```
config/                 config_dir in the status; default ~/.local/share/firewhen/config
  firewhen.yaml         settings (optional)
  triggers/<name>.yaml  one trigger per file
  rules/<name>.yaml     one rule per file
  bin/                  scripts (mode 755); first on PATH for every exec
```

A file that stops parsing or validating keeps running its last valid version; `list` shows its
`error`. A broken file with no earlier valid version does not run.

## Trigger

| Field | Meaning |
|---|---|
| `every: 2m` | fixed interval; first wake one interval after start |
| `cron: "0 9 * * 1-5"` | 5 fields, or 6 with seconds first, in `tz` |
| `at: "2026-12-01T09:00:00Z"` | once; RFC 3339 or `YYYY-MM-DD HH:MM[:SS]` in `tz`; a time already past at start never fires |
| `file: ../inbox` or `[paths]` | changes under these paths, recursive; relative paths are from the config directory. A watched file keeps being watched through atomic saves (replaced by a rename) and delete-then-create. A path that doesn't exist yet, or a folder removed or moved away, is watched once it exists (checked every minute; a polled path every poll interval, and a polled path that went wakes the trigger when it is back, the wake naming only that path) |
| `stream: [argv]` | long-running command; each stdout line is a wake (lines over 64 KB are cut); runs like an exec step (`bin/` first on PATH, in the config directory) |
| (none of the above) | event-only: fires on emit |
| `if: <expr>` | skip the wake unless true; checked before the probe |
| `probe: <action>` | an action run on each wake: `exec` or `script` (+ `stdin` as text, `env`, `cwd`), `http` or `mcp`, plus `timeout` (default 60 s) |
| `value: <expr>` | the trigger's value; `probe` and `wake` in scope |
| `settle: 6m` | see Firing |
| `missed: once` / `skip` | after sleep: wake once for missed times (default) or skip to the next |
| `tz` | per-trigger time zone (e.g. `Europe/London`) |
| `poll: 2s` | file trigger: poll at this interval regardless of `file_watch` |
| `restart: 1s` | stream: base delay before restarting an exited command; doubles up to 5 m; resets after 60 s up |
| `enabled: false` | stop without deleting |
| `once: true` | fire once, then turn off: firewhen writes `enabled: false` into the file before any rule runs on the event; it counts as fired even with no rule; enabling it again (web page, `POST …/enabled`, an `enable:` step, the file) re-arms it |
| `page_key_file: ../page.key` | let pages opened from a file (`Origin: null`) emit this trigger, sending the file's key in `X-Firewhen-Key` (see Page emits below) |
| `description` | free text |

### Firing

- No `probe` and no `value`: every wake that passes `if` fires. With `settle`, a burst of wakes
  fires once, after `settle` with no new wake; the event carries the last wake's data plus
  `count`, the number of wakes merged.
- With `probe` or `value`: the value is `value`'s result, else the probe's parsed JSON output,
  else its trimmed text output. The trigger fires only when the value differs from the previous
  one (JSON equality). With `settle`, the new value must hold for `settle` first; a value that
  flips back within `settle` doesn't fire. The first value with no previous one is a baseline:
  stored, not fired (after a restart the previous value comes from history). A failed probe
  changes nothing and doesn't fire.
- Times missed while the service was down are not replayed.
- Wake data (`wake.data`, then `event.data`): time `{scheduled_ms}`; file `{paths, truncated?}`
  (sorted, deduplicated, at most 1,000; `truncated: true` when more changed or the OS lost
  events); stream `{line, json?}` (`json` when the line is valid JSON); emit: the payload.
- File trigger status texts (`trigger_status[].error`): `<path> was removed or moved (watched
  again once back, checked every minute)`; `cannot watch <path>: no such file or folder
  (retrying every minute)` (a polled path: `retrying every 2s`, its poll interval); `<path>: the OS limit on file watches is reached (on Linux: sysctl
  fs.inotify.max_user_watches); polled every 2s instead` (polled until the trigger restarts);
  `<path>: its folder can't be listed, so the file itself is watched: replacing or deleting it
  ends the watch until the next minute check` (Linux, a file in a folder you can enter but not
  list).

Event: `{id, trigger, at, at_ms, kind, value, prev, data}`; `kind` is `time`, `file`, `stream`,
`manual` (an emit through the API, MCP, CLI or page), `rule` (an `emit` step, or a failed run
with `failures` set) or `test`; `at` is unix seconds.

## Rule

| Field | Default | Meaning |
|---|---|---|
| `on: name` or `[names]` | required | any one of these triggers starts the rule; unknown names are warnings |
| `if: <expr>` | | run only when true; false creates no run |
| `cooldown: 30m` | | after a run starts, events within this time become `skipped` runs |
| `concurrency: 1` | 1 | runs of this rule at once |
| `overlap` | `queue` | at the limit: `queue` (FIFO, 100 max, then `dropped`), `drop`, `replace` (cancel the oldest run) |
| `timeout: 10m` | none | whole run; exceeded: `timed_out` |
| `do: [steps]` | required | |
| `templates: {name: text}` | | named texts (prompts) for `stdin: {template: <name>}`; names: letters, digits, `_ . -`; unused ones are warnings |
| `enabled`, `description` | | as for triggers |

Run statuses: `running`, `ok`, `failed`, `skipped`, `dropped`, `cancelled`, `timed_out`.

## Step

| Field | Meaning |
|---|---|
| `id` | key in `steps`; default the 1-based position (`"1"`, `"2"`, nested `"2.1"`); unique per rule |
| `if: <expr>` | skip unless true; `steps` holds the results so far |
| `exec`, `script`, `http`, `mcp`, `enable`, `disable` or `emit` | the action, exactly one (or `parallel`) |
| `parallel: [steps]` | run the children at once; wait for all |
| `timeout` | per attempt; default 10 m |
| `retry: 3` or `{attempts: 3, backoff: 2s}` | total attempts; the backoff (default 1 s) doubles after each failure |
| `on_error: stop` / `continue` | after the last failed attempt: stop the run (default) or carry on |

- A run is `ok` unless a step failed with `on_error: stop` (`failed`).
- A parallel group is ok when every child with `on_error: stop` is ok; then the group's own
  `on_error` applies. Child results appear in `steps` under their own ids.
- Exec and script steps get env `FIREWHEN_RULE`, `FIREWHEN_RUN`, `FIREWHEN_STEP`,
  `FIREWHEN_EVENT_ID`, and, unless `stdin` is set, the event as JSON on stdin.

## Actions

All strings inside actions are templates, except `enable`/`disable`/`emit` trigger names and
`script` text.

```yaml
exec: [prog, arg, "{{ event.value }}"]   # argv; never a shell; bin/ first on PATH
stdin: "{{ json(event.data) }}"           # or {template: x.md}: the rule's own templates.x.md
env: {KEY: "{{ event.trigger }}"}         # a PATH here replaces the bin/-first PATH
cwd: ../work                              # default: the config directory; relative to it

script: |                                 # run by its shebang; stdin, env, cwd as for exec
  #!/usr/bin/env python3
  import os
  print(os.environ["LINE"])
env: {LINE: "{{ event.data.line }}"}       # the script is literal: values come in through env

http: {method: POST, url: "https://example.com/hook", headers: {Accept: application/json},
       json: {k: "{{ event.value }}"}, conditional: false}   # or body: "text" (not both)

mcp: {server: local-tools, tool: query, args: {q: "{{ event.value }}"}}

enable: [unlock, nightly]                 # steps only: turn triggers on; or one name
disable: deploy-watch                     # turn triggers off
emit: backup_done                         # steps only: fire a trigger, kind "rule"
data: {log: "{{ steps.backup.out }}"}     # optional, with emit: its wake data (any JSON)
```

- exec: `ok` is exit code 0. A relative `cwd` resolves against the config directory; a program
  name with `/` resolves against the step's working directory (the config directory unless
  `cwd` is set). On timeout, and when the run is cancelled (pause, `overlap: replace`, the
  rule's `timeout`, shutdown), the process group gets a terminate signal, then is killed after
  2 s.
- script: the text is written to a private temporary file and run by its `#!` interpreter
  (`#!/bin/sh`, `#!/usr/bin/env python3`, anything), with `config/bin` first on `PATH` and the
  same `stdin`, `env`, `cwd`, timeout and process group as exec; the file is removed after the
  run. The first line must be a shebang. It is not a template, so event data can't become code:
  pass values through `env` (templates) and read them from the environment (`"$LINE"` in shell,
  `os.environ["LINE"]` in Python), or read the event from stdin. A `{{ … }}` reading firewhen's
  variables (`event`, `steps`, `state`, …) in a script is a warning at save; a script's own
  `{{ }}` (`docker inspect -f '{{.Id}}'`, a Python dict) is not. For shell, there is no `-e`:
  the result is the last command's exit code; add `set -e` to stop at the first failure. Runs
  and dry runs show it as an exec with the script text. `exec` remains the way to run an
  existing command or script by name or path (`exec: [my-script, arg]`).
- http: `method` default `GET`; `json` sends a JSON body, `body` a text one (not both); `ok` is status < 400; `out` is the body,
  `json` the parsed body when it is JSON. `conditional` (default true for probes, false for
  steps): GET with the URL's last ETag; a 304 returns the remembered body with `status: 304`.
  Certificates are checked against the system trust store. Redirects are followed (at most 10),
  except from https to plain http, which fails the step.
- mcp: `server` is a name under `mcp_servers` in settings; `args` default `{}`. `out` is the text
  content joined by newlines; `json` is the structured content, else `out` parsed as JSON; `ok`
  is "not an error result". A sent call is never repeated automatically; `retry` decides.
- enable/disable: set each trigger's `enabled:` line, then reload once; enabling a `once`
  trigger that fired re-arms it. Names are literal (unknown ones are warnings at save, like
  `on:`; the step fails on them when it runs). `out` has a line per trigger
  (`unlock: enabled`); `json` maps each name to `enabled`, `disabled`, `re-armed`,
  `already enabled`, `already disabled` or `failed`. Not for probes; no `stdin`, `env`, `cwd` or
  `timeout`.
- emit: wakes the trigger as an API emit does (its `if`, `value`, `settle`, `once` apply),
  `data` (default `{}`) as `wake.data`. `out` is `<trigger>: <note>`, `json` the EmitResult
  `{event_id, fired, note}`; not firing (disabled, value unchanged, paused) is still `ok`, an
  unknown trigger fails. Loops: an emit that would be the 9th in a row (rule → emit → rule …,
  failed-run events included) fails with `not emitted: 8 rule emits in a row already`. Not for
  probes; no `stdin`, `env`, `cwd` or `timeout`.
- Stored output per attempt is capped at `output_max_bytes` (first half + last half, with an
  omitted-bytes marker); `json` is only parsed from output that wasn't cut.

## Expressions (CEL) and templates

| Name | Where | Content |
|---|---|---|
| `event` | rules, steps | the event |
| `state` | everywhere | `state.<trigger>` = `{value, prev, at, fired}` (seconds; `fired` may be null); present once the trigger has had a value or fired |
| `steps` | steps | `steps.<id>` = `{ok, skipped, exit, status, out, err, json, error, duration_ms}` |
| `wake` | trigger `if`/`value`, probe | `{kind, at, at_ms, data}` |
| `probe` | trigger `value` | the probe's result, shaped like `steps.<id>` |
| `now`, `now_ms` | everywhere | current unix time, seconds / ms |
| `tz` | everywhere | time zone name: the trigger's `tz` in trigger expressions, else the settings `tz` |

Extra functions (global): `date(t, zone)` → `"2026-11-27"`, the date of `t` (unix seconds, int
or double, or a timestamp) in `zone` (IANA name, usually `tz`; `""` = UTC), `dur("10m")` →
seconds (int; `500ms` → 0), `json(x)` → JSON text,
`parse_json(s)`, `trim(s)`, `lower(s)`, `upper(s)`. Standard CEL includes `matches`, `contains`,
`startsWith`, `size`, `has`, `in`, `exists`, `all`, `filter`, `map`, `int()`, `double()`,
`string()`, `timestamp(seconds)` and its methods, which use UTC unless given a zone:
`timestamp(now).getHours(tz)`, `.getDayOfWeek(tz)` (0 = Sunday), `.getDate(tz)`.

```yaml
if: event.data.line.matches("(?i)sev[12]") && state.net.value == true
if: now - state.deploy.at < dur("10m")
value: size(probe.json.data.result) > 0
value: double(probe.json.used) / double(probe.json.total) > 0.9
value: date(wake.at - dur("4h"), tz)      # changes once a local day, at 04:00
if: timestamp(now).getHours(tz) >= 9 && timestamp(now).getDayOfWeek(tz) in [1, 2, 3, 4, 5]
```

Templates: `{{ expr }}` anywhere in an action string; strings render as-is, null as empty, other
values as compact JSON. A field that is exactly one `{{ expr }}` keeps the value's type in
`mcp.args` and `http.json`. `{{{{` renders a literal `{{`.

## Settings (`firewhen.yaml`)

| Field | Default | Meaning |
|---|---|---|
| `listen` | `127.0.0.1:7790`; env `FIREWHEN_LISTEN` overrides | listen address |
| `allowed_hosts` | `[]`; env `FIREWHEN_ALLOWED_HOSTS` (comma list) adds | extra accepted `Host` values |
| `history_max_bytes` | `5GB` | history cap; oldest records are deleted first |
| `output_max_bytes` | `64KB` | stored stdout/stderr per step attempt |
| `tz` | env `TZ`, else the system time zone, else `UTC` (names that aren't known zones are skipped; the service logs the zone it uses at start) | time zone for `cron`, local `at` times and `tz` in expressions |
| `max_concurrent_actions` | `16` | actions (steps and probes) running at once, all rules together |
| `file_watch` | `native`; env `FIREWHEN_FILE_WATCH` overrides | `native` or `poll` |
| `file_poll_interval` | `2s` | poll interval in poll mode |
| `sample_interval` | `5m` | how often the service records its own CPU and memory |
| `mcp_servers` | `{}` | `name: {url, headers: {K: V}, timeout}`; header values expand `${ENV_VAR}` |
| `paused` | `false` | the emergency stop: no trigger wakes, runs are stopped |
| `web` | `true` | serve the web page; with `false`, page paths answer 404 with how to turn it on, and the API and MCP still work |
| `failures` | none | a trigger firewhen emits for each run that ends `failed` or `timed_out` (not test runs, not runs on that trigger itself), kind `rule`, data `{rule, run, status, error, trigger, event}` |

`mcp_servers`, `tz`, `max_concurrent_actions`, `history_max_bytes`, `paused`, `web` and
`failures` apply on reload; other settings need a restart. `PATCH /api/settings` (MCP
`settings`) changes `history_max_bytes`, `paused`, `web` and `failures` (the API refuses a
trigger that doesn't exist; `null`, or `""` over MCP, removes it).

## Results

- **TestReport:** `rule`, `event`, `gate {expr, result, error}`, `steps [{id, skipped, gate,
  action, error, result}]`, `executed`, `run_id`. In a dry run, gates that depend on step results
  are best effort (earlier steps are assumed ok).
- **RunSummary:** `id, rule, rule_hash, trigger, event_id, queued_ms, started_ms, ended_ms,
  status, reason, duration_ms, queue_ms`. **RunDetail:** `run`, `event`, `steps` (one record per
  attempt: `step, attempt, kind, started_ms, duration_ms, wait_ms, ok, skipped, exit, status,
  error, out, err, out_truncated, err_truncated`), `rule_text` (the rule as it ran).
- **Listing:** `triggers`, `rules` (file info: `kind, name, path, hash, enabled, valid, error,
  running_hash, description`), `trigger_status` (`name, wake, source, next_ms, last_wake_ms,
  last_fired_ms, value, error, running, data_used?`), `rule_status` (`name, on, active_runs, queued,
  last_run_ms, last_status, cooldown_until_ms`).
- **`source`:** the trigger's type: `every`, `cron`, `at`, `file`, `stream` or `event`
  (event-only). `/api/templates` trigger entries carry it too, with `probe: true` when the
  example has a probe.
- **`data_used`:** what the trigger's enabled rules read of `event.data` (`true` = all of it, an
  object = these fields, nested; absent = nothing). An emit's payload replaces the trigger's own
  wake data, so give every field listed, e.g. `{"scheduled_ms": 0}` for a time trigger whose
  rule prints it; a missing one fails the step ("No such key").
- **EmitResult:** `event_id, fired, note` (`note` explains a baseline, an unchanged value or a
  false `if`), plus `runs` with `wait`: `[{id, rule, status, reason, out, out_truncated}]` for
  the runs that ended in time (`out`: the last step's stdout, first 1 KiB); `note` says how many
  were still going.
- **Page emits:** a page opened from a file can `POST /api/events/<trigger>` with
  `X-Firewhen-Key: <key>` when the trigger has `page_key_file` (a relative path is from the
  config directory). The key file is read at each request and counts only when it is a regular
  file of at least 16 bytes with mode 600 (no group/other bits); the rule that writes the page
  should write a fresh key into the file and the page. Every refusal is the same 403
  (`forbidden: page emit refused`); the service log says why. No token is needed for it, and
  nothing else in the API opens to `Origin: null`.
- Errors: `{"error", "errors"?, "current_hash"?}`.

## REST endpoints

| Method and path | Request | Response |
|---|---|---|
| `GET /healthz` | | `ok` |
| `GET /api/status` | | version, start time, memory, CPU, database status, config error count, MCP servers, `paused`, `web`, `failures`, `fired` |
| `GET /api/list` | | Listing |
| `GET /api/{triggers,rules}/{name}` | | `{info, text}`; `ETag: "<hash>"` |
| `PUT /api/{triggers,rules}/{name}` | YAML; optional `If-Match: "<hash>"` | 201 / 200 `{info, created, warnings}`; 409; 422 |
| `DELETE /api/{triggers,rules}/{name}` | optional `If-Match` | 204 |
| `POST /api/validate/{trigger,rule}` | YAML | `{ok, errors, warnings}` |
| `POST /api/rules/{name}/test` | `{event?, execute?}` | TestReport |
| `POST /api/events/{trigger}` | any JSON (empty = `{}`); `?wait=30s` (max 5m) answers once the event's runs end | EmitResult |
| `POST /api/{triggers,rules}/{name}/enabled` | `{"enabled": bool}` | PutOutcome (sets the file's `enabled:` line) |
| `PATCH /api/settings` | `{"history_max_bytes"?: "10GB", "paused"?: bool, "web"?: bool, "failures"?: "<trigger>" or null}` | DaemonStatus (`paused` = emergency stop, `web` = serve the page) |
| `GET /api/runs` | `rule, status, since, until, before, limit` (50, max 500) | [RunSummary] |
| `GET /api/runs/{id}` | | RunDetail |
| `GET /api/events`, `GET /api/probes` | `trigger, since, limit` | fired events / probe results |
| `GET /api/stats` | `rule, trigger, since, until` (last 24 h) | per rule and trigger: count, failures, p50/p95/max/mean ms, mean queue ms |
| `GET /api/samples` | `since, limit` | the service's own CPU, memory, database size, open files |
| `GET /api/templates` | | `[{kind, name, description, text}]`: the built-in example triggers and rules |
| `POST /api/mcp/{server}/{tool}` | JSON arguments | the tool's result (as an action result) |
| `GET /api/stream` | | server-sent events: `fired`, `probe`, `run_started`, `run_finished`, `step`, `config_reloaded`; notifications only: `step` out/err cut to 1 KiB (`*_truncated` set), `probe` without `output`, `fired` data over 1 KiB as `{truncated, bytes, head}`; read full records from `/api/runs/{id}`, `/api/probes`, `/api/events` |

Times are unix milliseconds. Requests need `Host` = `127.0.0.1`, `localhost` or `[::1]` with the
service's port (7790), or a listed `allowed_hosts` entry; non-GET requests that carry `Origin` must come
from one of those. With `FIREWHEN_TOKEN` set on the service, every request except `/healthz` needs
`Authorization: Bearer <token>` (or the cookie set by `GET /login?token=…`).
