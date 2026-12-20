#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
mode=${1:?specify base, headless or x11}
case $mode in
    base) bin=target/cua-spike/base ;;
    headless|x11) bin=target/release ;;
    *) exit 2 ;;
esac
bind=(--unshare-all --die-with-parent --new-session --clearenv --setenv PATH /usr/bin:/bin
      --setenv LANG C.UTF-8 --setenv HOME /tmp/home --setenv XDG_RUNTIME_DIR /run/test
      --tmpfs /tmp --dir /tmp/home --dir /run --perms 0700 --dir /run/test
      --ro-bind /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
      --setenv SSL_CERT_FILE /etc/ssl/certs/ca-certificates.crt
      --dev /dev --proc /proc --chdir /tmp --ro-bind tools/cua-spike /suite)
for program in refact refact-lsp; do
    bind+=(--ro-bind "$bin/$program" "/app/$program")
done
if [[ $mode == x11 ]]; then
    bind+=(--ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib
           --symlink /usr/bin/mawk /etc/alternatives/awk
           --symlink usr/lib64 /lib64 --ro-bind /etc/fonts /etc/fonts
           --ro-bind /etc/X11 /etc/X11 --ro-bind /etc/ld.so.cache /etc/ld.so.cache
           --dir /var/cache/fontconfig --dir /var/lib/dbus --dir /var/lib/xkb
           --setenv GSETTINGS_BACKEND memory --setenv NO_AT_BRIDGE 0)
    exec bwrap "${bind[@]}" -- /bin/bash -euc '
        printf "private-xvfb\n" > /run/refact-cua-fixture
        printf "root:x:0:0:root:/root:/bin/sh\nfixture:x:%s:%s:fixture:/tmp/home:/bin/sh\n" "$(id -u)" "$(id -g)" >/etc/passwd
        printf "fixture:x:%s:\n" "$(id -g)" >/etc/group
        dbus-uuidgen --ensure=/etc/machine-id
        exec dbus-run-session -- xvfb-run -n 97 -s "-screen 0 1280x800x24 -nolisten tcp" /bin/bash /suite/a11y.sh'
fi
bind+=(--ro-bind /usr/bin/python3.10 /usr/bin/python3.10
       --ro-bind /usr/lib/python3.10 /usr/lib/python3.10
       --ro-bind /lib64/ld-linux-x86-64.so.2 /lib64/ld-linux-x86-64.so.2)
for lib in libstdc++.so.6 libssl.so.3 libcrypto.so.3 libz.so.1 libgcc_s.so.1 libm.so.6 libc.so.6 libexpat.so.1 libffi.so.8 libbz2.so.1.0 liblzma.so.5; do
    path=/lib/x86_64-linux-gnu/$lib
    bind+=(--ro-bind "$path" "$path")
done
exec bwrap "${bind[@]}" -- /usr/bin/python3.10 -I -S -c '
from pathlib import Path
import runpy, sys
Path("/run/refact-cua-fixture").write_text("private-xvfb\n")
runpy.run_path("/suite/case.py",run_name="__main__")' "$mode"
