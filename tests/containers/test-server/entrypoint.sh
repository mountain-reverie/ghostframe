#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

until curl -fsS http://headscale:8080/health >/dev/null 2>&1; do
    echo "waiting for headscale..."
    sleep 1
done

export TS_HOSTNAME=${TS_HOSTNAME:-ghostframe-server}
export TS_STATE_DIR=${TS_STATE_DIR:-/tmp/ghostframe-ts}
export TS_CONTROL_URL=${TS_CONTROL_URL:-http://headscale:8080}
export DISPLAY=:99

# Join the tailnet the way a person does: `ghostframe-server login` prints a
# sign-in URL and waits; the test harness (ghostframe-e2e,
# `register_server_node`) reads it from this container's log and approves the
# registration on headscale. There is no auth key: the server refuses
# TS_AUTHKEY. `login` refuses root, so it runs as `nobody` on a state
# directory only that user can write. `capture` below runs as root and refuses
# a state directory another uid owns, so the directory is handed back to root
# once `login` has returned.
mkdir -p "$TS_STATE_DIR"
chown nobody:nogroup "$TS_STATE_DIR"
chmod 700 "$TS_STATE_DIR"
HOME=/tmp setpriv --reuid=nobody --regid=nogroup --clear-groups \
    /usr/local/bin/ghostframe-server login
chown -R root:root "$TS_STATE_DIR"

# --x11-sink patterns repaint at up to 60 Hz, and the tests built on them were
# tuned at 30 fps capture (the old DRM-direct default). Everything else keeps
# 2 fps. A CAPTURE_FPS set by the test wins either way.
if [[ "${TEST_PATTERN:-}" == *--x11-sink* ]]; then
    export CAPTURE_FPS=${CAPTURE_FPS:-30}
else
    export CAPTURE_FPS=${CAPTURE_FPS:-2}
fi

# Apply tc qdisc shaping if SHAPE_* env vars set.
# netem provides delay + loss; tbf provides bandwidth rate-limit.
# Failures log warnings and continue without shaping (better than
# crashing the bench; downstream detects via the resulting data shape).
if [[ -n "${SHAPE_BANDWIDTH_KBPS:-}" ]]; then
    DELAY_MS="${SHAPE_DELAY_MS:-0}"
    LOSS_PCT="${SHAPE_LOSS_PCT:-0}"
    echo "entrypoint: applying tc shaping — ${SHAPE_BANDWIDTH_KBPS}kbit, ${DELAY_MS}ms delay, ${LOSS_PCT}% loss"
    if tc qdisc add dev eth0 root handle 1: netem delay "${DELAY_MS}ms" loss "${LOSS_PCT}%" 2>&1; then
        if tc qdisc add dev eth0 parent 1:1 handle 10: tbf rate "${SHAPE_BANDWIDTH_KBPS}kbit" burst 32kbit latency 400ms 2>&1; then
            echo "entrypoint: tc shaping applied successfully"
        else
            echo "entrypoint: WARNING — tbf qdisc add failed; rolling back netem to run unshaped"
            tc qdisc del dev eth0 root 2>&1 || true
        fi
    else
        echo "entrypoint: WARNING — tc shaping unavailable (netem add failed; container needs --privileged or NET_ADMIN cap)"
    fi
fi

# The dummy driver unless the harness names a config: its GPU setups pass
# XORG_CONF=/etc/X11/xorg-vkms.conf explicitly.
XORG_CONF=${XORG_CONF:-/etc/X11/xorg.conf}
echo "entrypoint: Xorg config $XORG_CONF"

# -noreset: without it the server regenerates when a short-lived client (every
# xrandr call) disconnects, and a mode created by --newmode is gone before the
# following --addmode.
Xorg :99 -noreset -config "$XORG_CONF" &
up=0
for _ in $(seq 1 50); do
    if xrandr --query >/dev/null 2>&1; then up=1; break; fi
    sleep 0.2
done
if [[ $up != 1 ]]; then
    echo "entrypoint: Xorg :99 did not come up" >&2
    exit 1
fi

# A blank root cursor. The X11 capture blends the pointer into every frame, as
# a user must see it, and the tests compare exact pixels: the pointer rests at
# the centre of the screen, where several of them sample. Xorg's -nocursor does
# not help, since it hides the sprite on the display only and XFixes still
# hands the capture the real cursor image. An empty bitmap and mask make that
# image fully transparent. The blend itself is unit-tested.
# xsetroot needs the hotspot defines, and the bits on a line of their own.
cat > /tmp/blank.xbm <<'XBM'
#define b_width 1
#define b_height 1
#define b_x_hot 0
#define b_y_hot 0
static unsigned char b_bits[] = {
   0x00};
XBM
xsetroot -cursor /tmp/blank.xbm /tmp/blank.xbm

# Switch the first connected output to WxH: one of its own modes when it has
# one (VKMS lists 1024x768, 1920x1080 and 4096x2160), else a new mode (the
# dummy driver accepts any timings).
set_screen_mode() {
    local mode=$1 w=${1%x*} h=${1#*x} out clock
    out=$(xrandr --query | awk '/ connected/ && !f {print $1; f=1}')
    if [[ -z "$out" ]]; then
        echo "entrypoint: no connected output on $DISPLAY" >&2
        return 1
    fi
    if ! xrandr --output "$out" --mode "$mode" 2>/dev/null; then
        clock=$(( (w + 160) * (h + 30) * 60 / 1000000 + 1 ))
        xrandr --newmode "gf_$mode" "$clock" \
            "$w" $((w + 48)) $((w + 80)) $((w + 160)) \
            "$h" $((h + 3)) $((h + 8)) $((h + 30))
        xrandr --addmode "$out" "gf_$mode"
        xrandr --output "$out" --mode "gf_$mode"
    fi
    local got
    got=$(xrandr --query | sed -n '/^Screen 0/{s/.*current \([0-9]*\) x \([0-9]*\),.*/\1x\2/p;q}')
    if [[ "$got" != "$mode" ]]; then
        echo "entrypoint: screen is ${got:-unknown}, wanted $mode for --x11-sink" >&2
        exit 1
    fi
    echo "entrypoint: $out set to $mode for --x11-sink"
}

# --x11-sink draws a buffer the size of the root window, so the screen must
# have the size the test expects before the pattern starts. The variable keeps
# its DRM-direct name because tests and scenes set it; unset means 1024x768,
# the VKMS preferred mode the DRM-direct patterns painted at.
if [[ "${TEST_PATTERN:-}" == *--x11-sink* ]]; then
    set_screen_mode "${GHOSTFRAME_DRM_MODE:-1024x768}"
fi

# Paint root window — default is --solid-red, override with TEST_PATTERN env var
ghostframe-test-pattern ${TEST_PATTERN:---solid-red} &
sleep 1

# Start the server (captures X11 root, serves via WebTransport)
exec /usr/local/bin/ghostframe-server capture
