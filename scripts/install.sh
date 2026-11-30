#!/usr/bin/env bash
# Install firewhen and run it as your own service, started at login and restarted if it exits: a
# launchd agent on macOS (~/Library/LaunchAgents/local.firewhen.plist), a systemd user unit on
# Linux (~/.config/systemd/user/firewhen.service). Installs ~/.local/bin/firewhen and the agent
# skill at ~/.agents/skills/firewhen, then (re)starts the service. Re-run to upgrade; environment
# variables you added to the plist or the unit are kept. Data (~/.local/share/firewhen by
# default) is left alone. Undo with uninstall.sh.
#
# Where the program comes from:
# - From a release (macOS or Linux, x86_64 or arm64), when the script isn't run from a checkout:
#     curl -fsSL https://github.com/weishiuchang/firewhen/releases/latest/download/install.sh | bash
#   FIREWHEN_VERSION=<version> picks a release instead of the latest (also from a checkout):
#     curl -fsSL …/install.sh | FIREWHEN_VERSION=0.2.0 bash
# - Built from source, when run as scripts/install.sh in a checkout.
set -euo pipefail

repo=weishiuchang/firewhen
bin="$HOME/.local/bin/firewhen"
skill_dir="$HOME/.agents/skills/firewhen"

# Sets src_dir to the checkout this script is in, or leaves it empty to download a release.
# Piped into bash, the script has no file (BASH_SOURCE is empty).
src_dir=""
if [ -z "${FIREWHEN_VERSION:-}" ] && [ -n "${BASH_SOURCE[0]:-}" ]; then
  here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
  if [ -f "$here/crates/firewhen/Cargo.toml" ]; then src_dir=$here; fi
fi

# Builds the checkout's release binary; sets new_bin to it and new_skill to the checkout's skill.
build_binary() {
  new_skill="$src_dir/skill"
  cd "$src_dir"
  command -v cargo >/dev/null 2>&1 || PATH="$HOME/.cargo/bin:$PATH"
  cargo build --release --locked -p firewhen
  # The build is in cargo's target folder, which CARGO_TARGET_DIR or build.target-dir may move.
  local target
  target=$(cargo metadata --no-deps --format-version 1 |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
  new_bin="$target/release/firewhen"
  if [ ! -x "$new_bin" ]; then
    echo "No firewhen binary in cargo's target folder (${target:-not found}/release)." >&2
    exit 1
  fi
}

# Downloads this machine's release archive, checks it against the release's SHA256SUMS and
# unpacks it into a temporary folder (removed on exit); sets new_bin and new_skill to the binary
# and the skill in it.
download_binary() {
  local platform arch asset base
  case "$os" in
    Darwin) platform=macos ;;
    Linux) platform=linux ;;
  esac
  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    arm64 | aarch64) arch=aarch64 ;;
    *)
      echo "No firewhen release for $(uname -m); build it from source (README, Install)." >&2
      exit 1
      ;;
  esac
  asset="firewhen-$platform-$arch"
  case "${FIREWHEN_VERSION:-latest}" in
    latest) base="https://github.com/$repo/releases/latest/download" ;;
    *) base="https://github.com/$repo/releases/download/$FIREWHEN_VERSION" ;;
  esac

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  echo "Downloading $base/$asset.tar.gz" >&2
  if ! curl -fsSL --retry 3 -o "$tmp/$asset.tar.gz" "$base/$asset.tar.gz" ||
    ! curl -fsSL --retry 3 -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"; then
    echo "Could not download firewhen ${FIREWHEN_VERSION:-latest} for $platform $arch" \
      "(releases: https://github.com/$repo/releases)." >&2
    exit 1
  fi
  if ! grep " $asset.tar.gz\$" "$tmp/SHA256SUMS" >"$tmp/want" || ! (
    cd "$tmp"
    if command -v sha256sum >/dev/null 2>&1; then
      sha256sum -c want
    else
      shasum -a 256 -c want
    fi
  ) >/dev/null; then
    echo "$asset.tar.gz doesn't match the release's SHA256SUMS; nothing was installed." >&2
    exit 1
  fi
  tar -xzf "$tmp/$asset.tar.gz" -C "$tmp"
  new_bin="$tmp/$asset/firewhen"
  new_skill="$tmp/$asset/skill"
}

# Puts the agent skill at skill_dir, replacing the copy an earlier install put there, so it
# matches the installed version. A symlink there (to a checkout's skill/, say) is yours: it is
# left alone.
install_skill() {
  if [ -L "$skill_dir" ]; then
    echo "Left your link $skill_dir -> $(readlink "$skill_dir") in place." >&2
    return
  fi
  mkdir -p "$(dirname "$skill_dir")"
  rm -rf "$skill_dir.new"
  cp -R "$new_skill" "$skill_dir.new"
  rm -rf "$skill_dir"
  mv "$skill_dir.new" "$skill_dir"
  echo "Installed the agent skill at $skill_dir" >&2
}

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
    echo "# Written by firewhen's install.sh; re-running it rewrites this file. It keeps"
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
      echo "No systemd user manager (\`systemctl --user\` fails): run \`firewhen serve\`" \
        "yourself (from a release archive at https://github.com/$repo/releases), or use" \
        "the container image ghcr.io/$repo." >&2
      exit 1
    fi
    ;;
  *)
    echo "install.sh supports macOS (launchd) and Linux with systemd." >&2
    exit 1
    ;;
esac
if ! command -v curl >/dev/null 2>&1; then
  echo "install.sh needs curl, to download firewhen and check that the service answers." >&2
  exit 1
fi

new_bin=""
new_skill=""
tmp=""
if [ -n "$src_dir" ]; then build_binary; else download_binary; fi

# Replace the binary in one step: a running service keeps its open copy until it restarts.
mkdir -p "$(dirname "$bin")"
install -m 0755 "$new_bin" "$bin.new"
mv -f "$bin.new" "$bin"
echo "Installed $("$bin" --version) at $bin" >&2
install_skill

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
