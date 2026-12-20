#!/usr/bin/env bash
set -euo pipefail
[[ $(cat /run/refact-cua-fixture) == private-xvfb && $DISPLAY == :97 && ! -e /dev/uinput ]]
export AT_SPI_BUS_ADDRESS=unix:path=/run/test/at-spi
dbus-daemon --config-file=/usr/share/defaults/at-spi2/accessibility.conf \
    --address="$AT_SPI_BUS_ADDRESS" --fork --print-pid=1 > /run/test/bus.pid
/usr/libexec/at-spi2-registryd &
registry=$!
trap 'kill "$registry" "$(cat /run/test/bus.pid)" 2>/dev/null || true' EXIT
dbus-send --bus="$AT_SPI_BUS_ADDRESS" --print-reply --type=method_call \
    --dest=org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.ListNames >/dev/null
/usr/bin/python3.10 -I -S /suite/case.py x11
