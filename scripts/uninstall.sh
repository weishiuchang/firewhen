#!/usr/bin/env bash
# Stop firewhen and remove what scripts/install.sh added: the service (the launchd agent on
# macOS, the systemd user unit on Linux) and ~/.local/bin/firewhen. Triggers, rules and history
# in the data folder (~/.local/share/firewhen by default) are kept.
set -euo pipefail

case "$(uname -s)" in
  Darwin)
    label=local.firewhen
    launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
    rm -f "$HOME/Library/LaunchAgents/$label.plist"
    ;;
  Linux)
    unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/firewhen.service"
    systemctl --user disable --now firewhen.service 2>/dev/null || true
    rm -f "$unit"
    systemctl --user daemon-reload 2>/dev/null || true
    systemctl --user reset-failed firewhen.service 2>/dev/null || true
    if [ -d "$unit.d" ]; then
      echo "Your drop-ins in $unit.d were kept; remove them with: rm -r '$unit.d'" >&2
    fi
    ;;
  *)
    echo "scripts/uninstall.sh supports macOS (launchd) and Linux with systemd." >&2
    exit 1
    ;;
esac
rm -f "$HOME/.local/bin/firewhen"
echo "firewhen is stopped and removed. Your data is still in its folder" \
  "(~/.local/share/firewhen by default)."
