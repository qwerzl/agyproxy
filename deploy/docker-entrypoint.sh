#!/usr/bin/env bash
set -euo pipefail

export HOME="${HOME:-/data}"
export XDG_DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
export XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
mkdir -p "$XDG_DATA_HOME/keyrings" "$XDG_CONFIG_HOME" "$HOME/.gemini"

# Start a headless D-Bus session and unlock gnome-keyring with an empty password
# so `agy acp --login` credentials persist inside the `/data` volume on headless servers.
if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
    eval "$(dbus-launch --sh-syntax)"
    export DBUS_SESSION_BUS_ADDRESS
fi

eval "$(printf '' | gnome-keyring-daemon --unlock --components=secrets 2>/dev/null || true)"
export GNOME_KEYRING_CONTROL="${GNOME_KEYRING_CONTROL:-}"

exec "$@"
