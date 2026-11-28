#!/usr/bin/env bash
# Build firewhen and run it as your own service, started at login and restarted if it exits: a
# launchd agent on macOS (~/Library/LaunchAgents/local.firewhen.plist), a systemd user unit on
# Linux (~/.config/systemd/user/firewhen.service). Installs ~/.local/bin/firewhen, then
# (re)starts the service. Re-run to upgrade; environment variables you added to the plist or the
# unit are kept. Data (~/.local/share/firewhen by default) is left alone. Undo with
# scripts/uninstall.sh.
set -euo pipefail

bin="$HOME/.local/bin/firewhen"

install_launchd() {
  local label=local.firewhen domain plist
  domain="gui/$(id -u)"
  plist="$HOME/Library/LaunchAgents/$label.plist"
  if [ -f "$plist" ]; then
    # Update only the values this script owns, in place: the variables you added (tokens, keys)
    # never pass through plutil's arguments, which any account can see with `ps`.
    plutil -replace ProgramArguments -json "[\"$bin\", \"serve\"]" "$plist"
    plutil -extract EnvironmentVariables raw -o - "$plist" >/dev/null 2>&1 ||
      plutil -insert EnvironmentVariables -dictionary "$plist"
    plutil -replace EnvironmentVariables.PATH -string "$path" "$plist"
    plutil -extract EnvironmentVariables.LANG raw -o - "$plist" >/dev/null 2>&1 ||
      plutil -insert EnvironmentVariables.LANG -string "$lang" "$plist"
  else
    mkdir -p "$(dirname "$plist")"
    # RunAtLoad: start at login. KeepAlive: restart if it exits (launchd waits 10 s between
    # starts). No log files: runs and their output are in firewhen.db.
    cat >"$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>$label</string>
  <key>ProgramArguments</key>
  <array>
    <string>$bin</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>$path</string>
    <key>LANG</key>
    <string>$lang</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
</dict>
</plist>
EOF
  fi
  listen=$(plutil -extract EnvironmentVariables.FIREWHEN_LISTEN raw -o - "$plist" 2>/dev/null ||
    true)

  # Stop the running copy (it finishes or soft-stops its runs), wait for it to go, start the
  # new one.
  if launchctl print "$domain/$label" >/dev/null 2>&1; then
    launchctl bootout "$domain/$label"
    for _ in $(seq 50); do
      launchctl print "$domain/$label" >/dev/null 2>&1 || break
      sleep 0.2
    done
  fi
  launchctl bootstrap "$domain" "$plist"
}

install_systemd() {
  local dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user" unit keep="" linger
  unit="$dir/firewhen.service"
  mkdir -p "$dir"
  # Environment= and EnvironmentFile= lines in an existing unit (all but PATH) are kept, including
  # the LANG line, which is added only when none is there.
  if [ -f "$unit" ]; then
    keep=$(grep -E '^[[:space:]]*Environment(File)?=' "$unit" |
      grep -vE '^[[:space:]]*Environment="?PATH=' || true)
  fi
  # Restart=always with RestartSec=10 is launchd's KeepAlive. KillMode=mixed: stopping signals
  # only firewhen, which soft-stops its runs (as under launchd); processes left after it exits
  # are killed. Its messages go to the journal (journalctl --user -u firewhen); no log files.
  {
    echo "# Written by firewhen's scripts/install.sh; re-running it rewrites this file. It keeps"
    echo "# the Environment= and EnvironmentFile= lines you add; for other settings, use"
    echo "# \`systemctl --user edit firewhen\`."
    echo "[Unit]"
    echo "Description=firewhen: when something happens, do something"
    echo
    echo "[Service]"
    echo "ExecStart=\"${bin//%/%%}\" serve"
    echo "Environment=\"PATH=${path//%/%%}\""
    if ! printf '%s\n' "$keep" | grep -qE '^[[:space:]]*Environment=(.*[[:space:]])?"?LANG='; then
      echo "Environment=\"LANG=$lang\""
    fi
    if [ -n "$keep" ]; then printf '%s\n' "$keep"; fi
    echo "Restart=always"
    echo "RestartSec=10"
    echo "KillMode=mixed"
    echo
    echo "[Install]"
    echo "WantedBy=default.target"
  } >"$unit.new"
  mv -f "$unit.new" "$unit"

  systemctl --user daemon-reload
  systemctl --user enable firewhen.service
  # Starts it, or restarts a running copy onto the new binary and unit.
  systemctl --user restart firewhen.service
  listen=$(systemctl --user show firewhen.service --property=Environment --value |
    tr ' ' '\n' | sed -n 's/^FIREWHEN_LISTEN=//p')

  linger=$(loginctl show-user "$(id -un)" --property=Linger --value 2>/dev/null || true)
  if [ "$linger" != yes ]; then
    echo "firewhen runs while you are logged in. To start it at boot and keep it running after" \
      "you log out (a server): loginctl enable-linger $(id -un)" >&2
  fi
}

# Check for a supported service manager before changing anything.
os=$(uname -s)
case "$os" in
  Darwin) ;;
  Linux)
    if ! systemctl --user show-environment >/dev/null 2>&1; then
      echo "No systemd user manager (\`systemctl --user\` fails): build with" \
        "\`cargo build --release\` and run \`target/release/firewhen serve\` yourself," \
        "or use docker/Dockerfile." >&2
      exit 1
    fi
    ;;
  *)
    echo "scripts/install.sh supports macOS (launchd) and Linux with systemd." >&2
    exit 1
    ;;
esac
if ! command -v curl >/dev/null 2>&1; then
  echo "scripts/install.sh needs curl, to check that the service answers." >&2
  exit 1
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."
command -v cargo >/dev/null 2>&1 || PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --locked -p firewhen
# The build is in cargo's target folder, which CARGO_TARGET_DIR or build.target-dir may move.
target=$(cargo metadata --no-deps --format-version 1 |
  sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
if [ ! -x "$target/release/firewhen" ]; then
  echo "No firewhen binary in cargo's target folder (${target:-not found}/release)." >&2
  exit 1
fi

# Replace the binary in one step: a running service keeps its open copy until it restarts.
mkdir -p "$(dirname "$bin")"
install -m 0755 "$target/release/firewhen" "$bin.new"
mv -f "$bin.new" "$bin"

# The PATH that rules' commands see (config/bin/ goes first): the service manager's own lacks
# your and Homebrew's directories (launchd's is only /usr/bin:/bin:/usr/sbin:/sbin).
# Directories that don't exist are left out.
dirs=("$HOME/.local/bin" "$HOME/.pi/agent/bin" "$HOME/.cargo/bin")
case "$os" in
  Darwin) dirs+=(/opt/homebrew/bin /opt/homebrew/sbin) ;;
  Linux) dirs+=(/home/linuxbrew/.linuxbrew/bin /home/linuxbrew/.linuxbrew/sbin) ;;
esac
dirs+=(/usr/local/bin /usr/bin /bin /usr/sbin /sbin /snap/bin)
path=""
for dir in "${dirs[@]}"; do
  if [ -d "$dir" ]; then path="${path:+$path:}$dir"; fi
done

# The service's locale, unless the plist or unit already sets LANG: launchd sets none, and
# without one, programs that rules start can print non-ASCII text as '_'. This shell's LANG if
# it is a UTF-8 locale, else en_US.UTF-8 (macOS) or C.UTF-8 (Linux).
case "$os" in
  Darwin) lang=en_US.UTF-8 ;;
  Linux) lang=C.UTF-8 ;;
esac
utf8='\.utf-?8(@|$)'
shopt -s nocasematch
if [[ ${LANG:-} =~ $utf8 ]]; then lang=$LANG; fi
shopt -u nocasematch

listen=""
case "$os" in
  Darwin) install_launchd ;;
  Linux) install_systemd ;;
esac

# Wait for /healthz, which answers without the token, at the FIREWHEN_LISTEN set in the plist or
# in the unit's Environment= settings (drop-ins included), else 127.0.0.1:7790 (a `listen:` in
# firewhen.yaml isn't read).
listen=${listen:-127.0.0.1:7790}
host=${listen%:*}
case "$host" in
  0.0.0.0) host=127.0.0.1 ;;
  "[::]") host="[::1]" ;;
esac
url="http://$host:${listen##*:}"
for _ in $(seq 50); do
  if curl -fs --noproxy '*' --max-time 2 "$url/healthz" >/dev/null; then
    echo "firewhen is running: $url/"
    exit 0
  fi
  sleep 0.2
done
case "$os" in
  Darwin) why="run \`$bin serve\` in a terminal to see why" ;;
  Linux) why="see why with \`journalctl --user -u firewhen\`" ;;
esac
echo "firewhen did not answer at $url/healthz: $why, then re-run this script." >&2
exit 1
