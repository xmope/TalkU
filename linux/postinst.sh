#!/bin/sh
# TalkU post-install: lock down daemon-owned state, fix up the installed binary,
# and (re)start the root daemon.
#
# Runs from dpkg's postinst / rpm's %post / pacman's post_install, so it must be
# non-interactive and must not fail the package transaction when systemd is
# unavailable (chroot, container image build, ...).

set -e

DAEMON_DIR=/opt/talku
STATE_DIR=/var/lib/talku
CONF_FILE="$STATE_DIR/talkuwg.conf"
UNIT=talku-cli.service

# 1. Daemon-owned state directory: only root (talku-cli) reads or writes the
#    cached WireGuard config. Unprivileged users never touch this directory.
install -d -m 0700 -o root -g root "$STATE_DIR"

# Migrate any legacy config left by older group-shared installs. Drop symlinks
# rather than chowning whatever they point to.
if [ -L "$CONF_FILE" ]; then
    rm -f -- "$CONF_FILE"
elif [ -f "$CONF_FILE" ]; then
    chown root:root "$CONF_FILE"
    chmod 0600 "$CONF_FILE"
fi

# 2. Keep the daemon root-owned and non-writable by unprivileged users.
if [ ! -x "$DAEMON_DIR/talku-cli" ]; then
    echo "TalkU: missing $DAEMON_DIR/talku-cli" >&2
    exit 1
fi
chown root:root "$DAEMON_DIR/talku-cli"
chmod 0755 "$DAEMON_DIR/talku-cli"

# 3. Start (or restart, on upgrade) the daemon under systemd.
if command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload || true
    if systemctl is-enabled --quiet "$UNIT" 2>/dev/null; then
        systemctl restart "$UNIT" || true
    else
        systemctl enable --now "$UNIT" || true
    fi

    # 4. NetworkManager must not assume wg0 (see 99-talku-unmanaged.conf);
    #    reload rather than restart so active connections are not interrupted.
    if [ -f /etc/NetworkManager/conf.d/99-talku-unmanaged.conf ] &&
        systemctl is-active --quiet NetworkManager 2>/dev/null; then
        systemctl reload NetworkManager || true
    fi
fi

exit 0
