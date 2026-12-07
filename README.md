# firewhen

I wanted to trigger a canned prompt based on some qualifying event and not waste tokens.

**Start an agent when something happens, not to check whether it has.**

firewhen is a small service on your computer (macOS or Linux) that waits for things to happen
and then acts: when a file lands in a folder, when a log line appears, when your screen
unlocks, when a web page or a number changes, or when a script or an agent says so. And yes, it
can fire like cron too. Acting can mean running a command (an agent, a script), calling a web
API or calling an MCP tool. Each trigger and rule is a few lines of YAML that your agents can
write for you, and every run is kept in a history you can browse.

Firewhen runs as you, starts when you log in, and only this machine can reach it:
**http://127.0.0.1:7790/**

The human-styled webpage can be toggled on/off so access is only via mcp/api for agents.

## Why use it with your agents

An agent works while you talk to it: it doesn't notice a new file, see an error in a log, or
hear from your scripts while no session is open. Asking one to keep checking means paying for
every check, even when nothing changed. firewhen does the watching and the cheap checks itself,
and starts an agent only when there is something for it to do.

- **Tokens go to the work, not the waiting.** Cheap checks come first: a condition (`if:`),
  "only when the value changed", "only once it has settled". The agent gets only what passed.
- **Your agents set it up.** Say "when a container on my homelab's Docker host or Raspberry Pi
  k3s cluster crashes, find out why and get it running again: fix it if you can, or work around
  it until I can look tonight; then tell me what you did". The agent writes the trigger and the
  rule, dry-runs them, and asks you first if they would post, send, change or delete anything.
  From then on it happens without anyone asking.
- **It reacts to events:** a file landing or changing, a line from a log or any command, your
  screen unlocking, a web page or a number that changed, and events sent by your scripts and
  agents.
- **It remembers, so your checks don't have to:** the last value of each check, cooldowns,
  "fire once, then wait to be re-armed", and when each trigger last fired, so "the screen
  unlocked after being locked for over an hour" is one condition.
- **You can see and stop everything.** Every run is on a web page with its output, errors and
  timing; a failed run can fire a rule of yours (to ping your phone, say); one PAUSE button
  stops it all until you resume. Triggers and rules are plain files you can read, test and keep
  in git, and one with a mistake keeps its last good version running.
- **It costs next to nothing while waiting:** about 20 MB of memory and next to no CPU. It
  sleeps until a file changes, a watched command prints a line or an event arrives, and checks
  on a timer only where you ask (a web page every 10 minutes, say).

**When you don't need it:** if all you want is one prompt at a fixed time, a scheduled job that
runs your agent's command line is enough. firewhen earns its place when the "when" is an event
or a condition, when you have several of them, or when you'd rather have your agents set them
up.

## When something breaks

When something on your homelab crashes, a container on the Docker host or a pod on the k3s
cluster of Raspberry Pis, have an agent find out why, get it running again, and leave you a
report:

```yaml
# config/triggers/homelab-crash.yaml: a container exited with an error, or ran out of memory
stream: [docker, events, --filter, event=die, --filter, event=oom, --format, "{{json .}}"]
# 0: a clean exit; 137 and 143: stopped or killed (a docker stop gives one of the three)
if: 'wake.data.json.Action == "oom" || !(wake.data.json.Actor.Attributes.exitCode in ["0", "137", "143"])'
```

```yaml
# config/rules/homelab-crash.yaml
on: homelab-crash
cooldown: 30m           # a crash loop is one investigation, not one per restart
do:
  - exec: [pi, -p, --no-session]
    stdin: {template: fix.md}
    timeout: 20m
templates:
  fix.md: |
    Something on my homelab just crashed: a container on the Docker host, or a pod on the
    Raspberry Pi k3s cluster. The event:
    {{ json(event.data.json) }}
    Find out why and get it running again. Fix it if you can; if a proper fix would take
    long, work around it so things keep running until I look tonight. Prefer changes that
    are easy to undo, and if you can't get it running, leave things as they were.
    Then write ../homelab-report.md: what broke and why, what you changed and how to undo
    it, and what I should do tonight.
```

The trigger says when; the rule says what. No timer could know when this needs doing: the crash
itself is the trigger. Containers that exit cleanly or are stopped on purpose never start the
agent, and you come back to a report instead of a pile of alerts. Any command works in place of
`pi`: another agent's CLI, a script, `curl`.

The k3s cluster can feed the same rule: a second trigger runs a small `bin/` script that prints
`kubectl get events --watch` one line per event (its JSON output spans several lines), and the
rule listens to both (`on: [homelab-crash, k3s-crash]`). A pod stuck in `CrashLoopBackOff` then
gets the same treatment.

Run firewhen on the homelab machine itself (the Docker host, or a Raspberry Pi with a 64-bit
OS), with the install command: in the container image, commands run inside the container and
can't reach the host's Docker.

## Install

On macOS or Linux (x86_64 or arm64), with `curl`:

```bash
curl -fsSL https://github.com/weishiuchang/firewhen/releases/latest/download/install.sh | bash
```

This, the install command, downloads firewhen, puts it at `~/.local/bin/firewhen` and its skill
for agents at `~/.agents/skills/firewhen` (see
[Letting your agents use it](#letting-your-agents-use-it)), and registers it with the system's
service manager, so it starts at every login and restarts if it stops. Then open
http://127.0.0.1:7790/.

- **macOS:** a launchd agent (launchd is macOS's service manager),
  `~/Library/LaunchAgents/local.firewhen.plist`.
- **Linux:** a systemd user unit, `~/.config/systemd/user/firewhen.service`. You need systemd
  with a user session: `systemctl --user status` must work. It runs while you are logged in. To
  start it at boot and keep it running after you log out (on a server, say), turn on lingering
  for your account once: `loginctl enable-linger "$USER"`. The script reminds you when it is
  off.
- Run the same command again to update. Environment variables you added to the plist or the
  unit (such as a token) are kept. For a particular version instead of the latest, end it with
  `| FIREWHEN_VERSION=0.2.0 bash`.
- To remove it, which stops it and removes the program, the skill (unless it's a symlink of
  yours) and the service:

  ```bash
  curl -fsSL https://github.com/weishiuchang/firewhen/releases/latest/download/uninstall.sh | bash
  ```

  Your triggers, rules and history stay (on Linux, so do drop-ins made with
  `systemctl --user edit firewhen`).

### From source

You need:

- Rust 1.100 or newer, with `cargo` ([rustup.rs](https://rustup.rs/)).
- A C compiler: on macOS the Xcode Command Line Tools (`xcode-select --install`), on Linux
  `gcc` (Debian and Ubuntu: `build-essential`).
- `curl`, and on Linux a systemd user session, as above.

In the repository directory:

```bash
scripts/install.sh
```

This builds firewhen (a minute or two the first time) and installs it as above. It is your
install command: run it again to update after pulling new code, and wherever this README says
to re-run the install command. `scripts/uninstall.sh` removes it.

### In a container

A small image, for CI or a host where a container suits better (linux/amd64 and linux/arm64):

```bash
docker run -d --init -p 127.0.0.1:7790:7790 -v firewhen:/data -e TZ=Europe/London \
  ghcr.io/weishiuchang/firewhen:latest
```

- Tags: `latest` follows the main branch; each release has its version (`0.2.0`), and `0.2`
  and `0` follow the newest release in that series.
- To build it yourself instead, from the repository directory:
  `docker build -f docker/Dockerfile -t firewhen .`
- Keep `--init` (compose: `init: true`): without it, background processes that your commands
  leave behind pile up as zombies. firewhen warns about this when it starts.
- It runs as an unprivileged user (uid 65534, "nobody"), which owns `/data` in a new volume. To
  keep the data in a folder of a Linux host instead, run it as that folder's owner:
  `--user "$(id -u):$(id -g)" -v "$PWD/data:/data"`.
- File triggers poll every 2 s, because when Docker runs in a virtual machine (as on macOS),
  edits on the host may give no file events. On a Linux host with a volume or a local folder,
  add `-e FIREWHEN_FILE_WATCH=native`.
- Schedules use UTC unless you set `TZ` (as above) or `tz:` in `firewhen.yaml`.
- Commands run inside the container (a minimal busybox system), not on the host.
- Publish it on the same port, as above; for another host port, add it to
  `FIREWHEN_ALLOWED_HOSTS` (`-e FIREWHEN_ALLOWED_HOSTS=127.0.0.1:7793`), or requests are
  refused.

## Letting your agents use it

Add firewhen as an MCP server. For pi:

```bash
pi mcp add firewhen --url http://127.0.0.1:7790/mcp
```

Other MCP clients: add a streamable HTTP server at `http://127.0.0.1:7790/mcp`. Its tools list,
read, write, delete and dry-run triggers and rules, fire triggers, change settings and read the
history.

The install command also gives your agents the skill, which teaches them the format and a safe
way to work: ask you first before saving anything that posts, sends, changes or deletes things,
dry-run every rule, and offer failure alerts for anything unattended. It goes to
`~/.agents/skills/firewhen`, where pi and other agents that read `~/.agents/skills` find it, and
is replaced on every update so it matches the installed version (a symlink you put there instead
is left alone). Only an agent that reads skills from another folder needs a step from you: link
it there, for example for Claude Code:

```bash
ln -s ~/.agents/skills/firewhen ~/.claude/skills/firewhen
```

Agents and scripts can also fire a trigger directly, with data for the rules:

```bash
curl -sS -X POST -d '{"service": "api"}' http://127.0.0.1:7790/api/events/deploy
```

## Day to day

| What | macOS | Linux |
|---|---|---|
| Is it up? | `firewhen status` | `firewhen status` |
| Stop for now | `launchctl bootout gui/$(id -u)/local.firewhen` | `systemctl --user stop firewhen` |
| Start again | `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.firewhen.plist` | `systemctl --user start firewhen` |
| Restart (after changing settings) | `launchctl kickstart -k gui/$(id -u)/local.firewhen` | `systemctl --user restart firewhen` |
| The service's own messages | stop it, then run `firewhen serve` in a terminal | `journalctl --user -u firewhen` |
| Update | the install command (Install) | the install command (Install) |

Once stopped, it starts again at your next login (on Linux with lingering on, at the next
boot). To stop everything it does without stopping the service, use **PAUSE** on the web page.

There are no log files: every run, with its output and errors, is in the history on the web
page. The service's own messages (start-up, config errors) go to the journal on Linux; on macOS
launchd discards them.

## The web page

http://127.0.0.1:7790/ updates live:

- **Overview:** every trigger and rule with its state, last run and any error, and the service's
  memory, CPU and history size. Tick several to disable, enable or delete them together. Each
  trigger has an **Emit** button that fires it now (asking first for any data its rules use).
- **Editor:** each file, with Validate, Save, Revert, Duplicate (a new file starting from this
  one's saved text) and Delete; **Test** (a dry run) and **Run now** for rules. New files can
  start from a template: a starter with the common options, commented, or a working example
  (a heartbeat, a web page watch, a deploy check, an inbox folder, a log follower).
- **Runs:** the history: each run's event, the rule as it ran, and every step's timing, exit code
  and output.
- **Performance:** durations, failure rates and queue times per rule and trigger; CPU and memory
  over time.
- **PAUSE** (top right) stops every trigger and running rule at once. Running commands are asked
  to stop, then killed 2 s later. It stays paused, even across restarts, until you click
  **RESUME**.
- **live** (top right) turns yellow and reads **update ready** after firewhen was updated while
  the page was open; click it to reload.

You can turn the page off and keep everything else running:
`curl -X PATCH -d '{"web": false}' http://127.0.0.1:7790/api/settings` (`true` brings it back).

## Writing triggers and rules

Everything lives in `~/.local/share/firewhen/` (or in `$XDG_DATA_HOME/firewhen/`, if the
service's environment sets `XDG_DATA_HOME`):

```
config/
  firewhen.yaml         settings (optional)
  triggers/<name>.yaml  one trigger per file: when
  rules/<name>.yaml     one rule per file: what to do
  bin/                  your scripts; rules call them by name (make them executable)
firewhen.db             the history
```

To keep `config/` somewhere else, put its path in the service's environment as
`FIREWHEN_CONFIG` (re-running the install command keeps it), and in your shell too, for
`firewhen validate`:

- macOS: `plutil -insert EnvironmentVariables.FIREWHEN_CONFIG -string "$HOME/my-config"
  ~/Library/LaunchAgents/local.firewhen.plist`, then re-run the install command.
- Linux: an `Environment=FIREWHEN_CONFIG=/home/you/my-config` line in the `[Service]` section
  of `~/.config/systemd/user/firewhen.service`, then
  `systemctl --user daemon-reload && systemctl --user restart firewhen`.

The files are the only source of truth. Edit them any way you like: on the web page, in an
editor (changes are picked up within a couple of seconds), or through an agent. A file with a
mistake keeps its last good version running, and the web page shows the error. Deleting
`firewhen.db` (with the service stopped) loses only history. The folder is private to your
account: if other accounts could read it, or the history in it, firewhen takes that away when
it starts and says so in its messages.

The full format is in [skill/reference.md](skill/reference.md), and
[skill/SKILL.md](skill/SKILL.md) has many more examples. The main ideas:

**Triggers** wake on file changes (`file`), on each line from a long-running command
(`stream`), only when something fires them (no source, just a `description`), or on a schedule
(`every`, `cron`, `at`). A trigger can also check something on each wake (`probe`, such as
fetching a page) and fire only when the result changed:

```yaml
# config/triggers/example-com.yaml: fires when the page changes
every: 10m
probe:
  http: {url: "https://example.com/"}
```

**Rules** run steps in order, or several at once, with conditions, retries, timeouts and
fallbacks. A step runs a command (`exec`) or an embedded script (`script`), calls a web API
(`http`) or an MCP tool (`mcp`). It
can also turn triggers on or off (`enable`, `disable`), or fire another trigger (`emit`), so one
rule can start the next.

**Prompts in the rule.** A rule keeps longer texts, such as an agent's prompt, in its own file
under `templates:`, and feeds one to a command with `stdin: {template: <name>}`, as the homelab
rule above does. Without `stdin:`, a command gets the event as JSON on stdin; `stdin: ""` gives
it nothing.

**Scripts.** `exec` runs one program with its arguments, never through a shell, so it can run a
script you keep in `bin/` (`exec: [my-script, arg]`). To keep the script in the rule instead,
use `script:` with a shebang. firewhen writes it to a private temporary file and runs it, so it
can be shell, Python or anything else with an interpreter:

```yaml
# config/rules/error-log.yaml: keeps the errors from app.log, shows the last five
on: app-errors
do:
  - script: |
      #!/bin/sh
      printf '%s %s\n' "$(date +%H:%M)" "$LINE" >> ../errors.txt
      tail -n 5 ../errors.txt
    env: {LINE: "{{ event.data.line }}"}
```

`{{ }}` isn't filled in inside a script, so a file name or log line can't run as code: hand
values over in `env:` and read them from the environment (`"$LINE"` in shell,
`os.environ["LINE"]` in Python).

**Only once.** `once: true` makes a trigger fire once and turn itself off; a rule can arm it
again with an `enable:` step. For example, catch the first error after each deploy:

```yaml
# config/triggers/deploy-error.yaml
stream: [tail, -n, "0", -F, ../app.log]
if: wake.data.line.contains("ERROR")
once: true
```

```yaml
# config/rules/watch-after-deploy.yaml
on: deploy
do:
  - enable: deploy-error
```

**Handing it to a pi you have open.** A rule can type a prompt into a pi running in tmux, as if
you had typed it. Start pi as the session's own program, in the folder it should work in:

```bash
cd ~/src/app && tmux new -d -s agent pi    # then: tmux attach -t agent
```

Then, for example, give it that first error after a deploy:

```yaml
# config/rules/ask-pi.yaml
on: deploy-error
do:
  - exec: [tmux, send-keys, -t, agent, -l,     # -l: type the text as is
           "This error appeared after the deploy: {{ event.data.line }} Find the cause."]
  - exec: [tmux, send-keys, -t, agent, M-Enter] # Alt+Enter: send it
```

- If pi is idle, Alt+Enter sends the prompt at once. If pi is busy, the prompt waits until pi
  has finished (plain Enter would instead change the task in progress). Alt+Enter needs tmux's
  extended keys, as pi's
  [tmux guide](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/tmux.md)
  sets up.
- When pi quits, its session closes, so the rule fails (on the web page, and through
  `failures`) instead of typing into a shell.
- It types as you would: anything half-typed in that pi is sent along, and a vim-style editor
  must be in insert mode.
- End the prompt with fixed words: tmux drops a `;` at the very end.

**Hearing about failed runs.** Set `failures: run_failed` in `firewhen.yaml` (or have an agent do
it), and every run that fails or times out fires `run_failed`, with the rule, the run and the
error. One rule can then tell you, for example on your phone through KDE Connect:

```yaml
# config/triggers/run_failed.yaml
description: A run failed (fired by firewhen; see failures in firewhen.yaml).
```

```yaml
# config/rules/tell-me.yaml
on: run_failed
do:
  # macOS; on Linux, kdeconnect-cli is on the PATH: [kdeconnect-cli, -n, ...]
  - exec: ["/Applications/KDE Connect.app/Contents/MacOS/kdeconnect-cli", -n, "<phone>",
           --ping-msg, "firewhen: {{ event.data.rule }} {{ event.data.status }}"]
    stdin: ""
```

Runs you start yourself (Run now) don't count, and a failure of the rule that tells you doesn't
fire it again.

**Times of day.** Schedules use the system's time zone, unless `tz:` is set in `firewhen.yaml`
or `TZ` in the service's environment (a `TZ` it doesn't know is skipped). The service names the
zone it uses, and where it came from, when it starts. In conditions, `tz` is that zone and
`date(t, tz)` the local date; CEL's own time methods count in UTC unless given the zone
(`timestamp(now).getHours(tz)`).

**Good to know:**

- Relative paths (`file: ../inbox`, a command's working directory) are from the `config/`
  folder.
- Put an expression that starts with `!` in quotes (`if: '!(...)'`): YAML reads a leading `!`
  as a tag and drops it, and the error then names only the rest of the line.
- Commands find programs in `config/bin/` first, then on the usual PATH (`~/.local/bin`,
  `~/.cargo/bin`, Homebrew or Linuxbrew, `/usr/local/bin`, `/usr/bin`, `/snap/bin` and the
  like). A program elsewhere needs its full path.
- Never write tokens or passwords into trigger or rule files: the history keeps old versions of
  each file. Keep them where your system keeps secrets, and have a script in `bin/` read them:
  on macOS the Keychain (`security find-generic-password -s <name> -w`), on Linux the Secret
  Service (`secret-tool lookup service <name>`) or a file only you can read. `mcp_servers`
  headers can use `${NAME}` from the service's environment (stored in plain text there;
  the install command keeps what you add):
  - macOS: the `EnvironmentVariables` section of `~/Library/LaunchAgents/local.firewhen.plist`;
    then re-run the install command to restart with it.
  - Linux: in the `[Service]` section of `~/.config/systemd/user/firewhen.service`, an
    `EnvironmentFile=` line naming a file only you can read (`chmod 600`, one `NAME=value` per
    line), or an `Environment=NAME=value` line; then
    `systemctl --user daemon-reload && systemctl --user restart firewhen`.
- File triggers keep working when an editor saves a watched file by replacing it, when a
  watched file is deleted and created again, and when a watched folder is removed and comes
  back (noticed within a minute). When more than 1,000 files change at once, a wake lists the
  first 1,000 and says the list was cut.
- In `firewhen.yaml`, `mcp_servers`, `tz`, `max_concurrent_actions`, `history_max_bytes`,
  `paused`, `web` and `failures` apply at once; other settings need a restart.

### System events

firewhen has no built-in watchers for the operating system. A `stream` trigger running a small
watcher covers them: each line the watcher prints is a wake, and a line of JSON arrives as
`wake.data.json`.

- **On macOS**, distributed notifications cover things like the screen locking or unlocking.
  `scripts/macos-notifications` in this repository prints one JSON line per notification. Copy
  it into your `bin/` folder (`cp scripts/macos-notifications ~/.local/share/firewhen/config/bin/`)
  and name the notifications to watch:

  ```yaml
  # config/triggers/first-unlock.yaml: the first unlock of each day (days start at 04:00)
  stream: [macos-notifications, com.apple.screenIsUnlocked]
  value: date(wake.at - dur("4h"), tz)
  ```

  Each notification arrives as `wake.data.json`, with `name`, `object` (the sender's text, or
  null) and `info` (its data, or null). Watching needs the names: on macOS 26 a watcher that asked
  for every notification received none.
- **On Linux**, `dbus-monitor` can feed stream triggers (for example `dbus-monitor --system`
  with a match rule). It prints each message over several lines and each line is a wake, so
  narrow it with the match rule and the trigger's `if:`, or have a script print one line per
  message.

### Buttons on a page opened from a file

A web page opened from a file, such as a morning summary one of your rules writes, can't run
commands, but it can ask firewhen to fire a trigger. Give the trigger a key file:

```yaml
# config/triggers/phone-alarm.yaml: fired by buttons on the morning page
page_key_file: ../phone-alarm.key
```

Have the rule that writes the page also write a fresh key, both into that file (readable only by
you: `chmod 600`) and into the page. A button then sends:

```js
fetch("http://127.0.0.1:7790/api/events/phone-alarm?wait=30s", {
  method: "POST",
  headers: { "Content-Type": "application/json", "X-Firewhen-Key": KEY },
  body: JSON.stringify({ start: "17:00", on: true }),
}).then((r) => r.json()); // {fired, runs: [{rule, status, out, …}]}
```

The JSON body becomes `event.data`. With `?wait=` (up to 5 minutes), the answer comes once the
trigger's rules have run, with each run's status and the output of its last step, so the button
can show whether it worked.

- Websites you visit can't fire the trigger: they can't read the key from your disk. Don't share
  a page that holds a key; rotate the key with the page.
- The key file must hold at least 16 characters and be readable only by you; otherwise every
  request for that trigger is refused. Every refusal reads `forbidden: page emit refused`;
  firewhen's log says why.
- Firing that one trigger is all such a page can do: the rest of the API still refuses it.

## Command line

The `firewhen` program is also a client for the running service:

| Command | What it does |
|---|---|
| `firewhen status` | show the service's status |
| `firewhen validate` | check the configuration |
| `firewhen emit <trigger> [json] [--wait 30s]` | fire a trigger, optionally with data; `--wait` prints the runs' results once they end |
| `firewhen test <rule> [json]` | dry-run a rule, optionally with an event; `--execute` runs it for real |
| `firewhen call <server> <tool> [json]` | call a tool on an MCP server from your settings |
| `firewhen vacuum` | shrink the history file; only while the service is stopped |
| `firewhen serve` | run the service (what launchd or systemd runs) |

A second copy for trying things out can run beside the service, with its own folder and port:
`firewhen serve --data /tmp/fw-try --listen 127.0.0.1:7791`. Client commands talk to
`FIREWHEN_URL` (default `http://127.0.0.1:7790`).

The history grows up to its cap (5 GB by default) and then stays about that size. To shrink the
file, stop the service, run `firewhen vacuum`, and start it again.

## Requiring a token (optional)

Anything on this machine that can reach port 7790 can make firewhen run commands. To require a
token, add a random one to the service's environment (stored there in plain text) and restart
it.

On macOS:

```bash
plutil -insert EnvironmentVariables.FIREWHEN_TOKEN -string "$(openssl rand -hex 32)" \
  ~/Library/LaunchAgents/local.firewhen.plist
curl -fsSL https://github.com/weishiuchang/firewhen/releases/latest/download/install.sh | bash
# (from source: scripts/install.sh)
export FIREWHEN_TOKEN="$(plutil -extract EnvironmentVariables.FIREWHEN_TOKEN raw \
  ~/Library/LaunchAgents/local.firewhen.plist)"
```

On Linux, in a file only you can read:

```bash
mkdir -p ~/.config/firewhen
(umask 077; printf 'FIREWHEN_TOKEN=%s\n' "$(openssl rand -hex 32)" >~/.config/firewhen/env)
sed -i '/^\[Service\]/a EnvironmentFile=%h/.config/firewhen/env' \
  ~/.config/systemd/user/firewhen.service
systemctl --user daemon-reload && systemctl --user restart firewhen
export FIREWHEN_TOKEN="$(sed -n 's/^FIREWHEN_TOKEN=//p' ~/.config/firewhen/env)"
```

The last line of each gives your shell the token. Then:

- Browser: open `http://127.0.0.1:7790/login?token=<the token>` once.
- pi: `pi mcp add firewhen --url http://127.0.0.1:7790/mcp --bearer-token-env-var FIREWHEN_TOKEN`
  (with `FIREWHEN_TOKEN` exported where pi runs).
- curl and the `firewhen` client: send `Authorization: Bearer $FIREWHEN_TOKEN` (the client does
  when `FIREWHEN_TOKEN` is set; without it, `firewhen status` answers `401 Unauthorized`).
- The install command keeps the token when you update, and doesn't need it in your shell.

To remove it: on macOS, `plutil -remove EnvironmentVariables.FIREWHEN_TOKEN
~/Library/LaunchAgents/local.firewhen.plist`, then re-run the install command; on Linux,
delete the `EnvironmentFile=` line from the unit, then
`systemctl --user daemon-reload && systemctl --user restart firewhen`.

## Limitations

- It is reachable only from this machine, for one user. There is no remote access.
- It runs while you are logged in. On Linux, lingering (`loginctl enable-linger "$USER"`) lets it
  start at boot and keep running after you log out; on macOS it runs only while you are logged
  in.
- Schedules missed while the computer slept run once on wake (or are skipped, if a trigger says
  so). Times missed while firewhen was stopped are not made up.
- File triggers notice changes only while firewhen is running: a file changed while it was
  stopped doesn't set one off when it starts again.
- A polled path (a trigger with `poll:`, or any file trigger in the container) that is deleted
  and comes back sets the trigger off within one poll interval (2 s by default), but the wake
  names only that path, not the files already in it.
- On Linux, file watching has limits of its own:
  - The system caps how many folders can be watched (`fs.inotify.max_user_watches`); a watched
    folder counts once for itself and once for every folder below it. Past the cap, firewhen
    polls that path instead (every 2 s by default) until the trigger restarts, and the trigger's
    status says so. Raise the cap with `sysctl`, then save the trigger's file again.
  - Network folders (NFS, SMB) and Windows drives under WSL (`/mnt/c`) usually give no file
    events: give those triggers `poll: 2s`.
  - If a folder above a watched folder is renamed, firewhen doesn't notice: it keeps watching
    the moved folder, but reports its files under the old path, until the trigger restarts.
  - A file in a folder you can enter but not list (such as `/etc/ssl/private`) is watched by
    itself: replacing or deleting it stops the watch until the next minute check, so changes in
    that minute are missed. The trigger's status says so.
- Rules can call MCP servers that accept a fixed header (such as a token); servers that need a
  browser sign-in don't work.
- History is capped (5 GB by default); the oldest history goes first.
- Rules that fire each other (`emit:`, or failed runs through `failures`) stop after 8 in a row,
  so a loop ends with a failed run instead of running forever.

## License

MIT: see [LICENSE](LICENSE).
