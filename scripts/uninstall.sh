#!/usr/bin/env bash
# Remove what scripts/install.sh installed.
#
#   scripts/uninstall.sh                  # from ~/.local
#   sudo scripts/uninstall.sh --prefix /usr/local
#   scripts/uninstall.sh --purge          # also config and backgrounds
#
# It also deletes your downloaded models and the NPU compile cache (under sudo,
# the sudo user's); --purge is only for the settings and backgrounds you made.
# A release install runs this with `open-webcam-studio-upgrade --uninstall`.
set -euo pipefail

prefix="$HOME/.local"
purge=0
while [ $# -gt 0 ]; do
    case "$1" in
        --prefix) prefix="${2:?--prefix needs a directory}"; shift 2 ;;
        --purge) purge=1; shift ;;
        -h | --help) sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1 (try --help)" >&2; exit 2 ;;
    esac
done

bindir="$prefix/bin"
datadir="$prefix/share"
app_id=io.github.dgarfias.openwebcamstudio

as_root=0
[ "$(id -u)" = 0 ] && as_root=1

# Whose models, config and backgrounds: under sudo, the user who ran it.
user_data="${XDG_DATA_HOME:-$HOME/.local/share}"
user_config="${XDG_CONFIG_HOME:-$HOME/.config}"
user_cache="${XDG_CACHE_HOME:-$HOME/.cache}"
if [ "$as_root" = 1 ] && [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
    user_home="$(getent passwd "$SUDO_USER" | cut -d: -f6)"
    if [ -n "$user_home" ]; then
        user_data="$user_home/.local/share"
        user_config="$user_home/.config"
        user_cache="$user_home/.cache"
    fi
fi

# As root, --user would reach root's session, not the one running the daemon.
user_session() {
    if [ "$as_root" = 0 ]; then
        "$@"
    elif [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
        uid="$(id -u "$SUDO_USER")"
        sudo -u "$SUDO_USER" XDG_RUNTIME_DIR="/run/user/$uid" \
            DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" "$@"
    else
        return 1
    fi
}

if command -v systemctl >/dev/null 2>&1; then
    user_session systemctl --user disable --now open-webcam-studio-daemon.service >/dev/null 2>&1 || true
fi

rm -f "$bindir/open-webcam-studio-daemon" "$bindir/open-webcam-studio-ctl" "$bindir/open-webcam-studio" "$bindir/open-webcam-studio-upgrade"
rm -f "$datadir"/dbus-1/interfaces/"$app_id".*.xml
rm -f "$datadir/dbus-1/services/$app_id.Daemon.service"
rm -f "$datadir/systemd/user/open-webcam-studio-daemon.service"
rm -f "$datadir/applications/$app_id.desktop"
rm -f "$datadir/icons/hicolor/scalable/apps/$app_id.svg"
rm -f "$datadir/icons/hicolor/symbolic/apps/$app_id-symbolic.svg"
rm -rf "$prefix/lib/open-webcam-studio"
rmdir "$prefix/lib" 2>/dev/null || true
# A system-wide install put the models under the prefix.
if [ "$as_root" = 1 ]; then
    rm -rf "$datadir/open-webcam-studio/models"
    rmdir "$datadir/open-webcam-studio" 2>/dev/null || true
fi

# The models and what's compiled from them; the backgrounds beside them stay.
rm -rf "$user_data/open-webcam-studio/models" "$user_cache/open-webcam-studio"
rmdir "$user_data/open-webcam-studio" 2>/dev/null || true

if [ "$purge" = 1 ]; then
    rm -rf "$user_data/open-webcam-studio" "$user_config/open-webcam-studio"
fi

if command -v busctl >/dev/null 2>&1; then
    user_session busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus ReloadConfig >/dev/null 2>&1 || true
fi
if command -v systemctl >/dev/null 2>&1; then
    user_session systemctl --user daemon-reload >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f "$datadir/icons/hicolor" 2>/dev/null || true
fi

echo "Removed Open Webcam Studio from $prefix, and the models in $user_data/open-webcam-studio/models."
if [ "$purge" = 0 ] && { [ -e "$user_config/open-webcam-studio" ] || [ -e "$user_data/open-webcam-studio" ]; }; then
    echo "Kept your settings and backgrounds; --purge deletes those too."
fi
