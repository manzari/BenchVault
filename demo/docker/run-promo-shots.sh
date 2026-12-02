#!/bin/bash
# Seeds a demo library inside the container, then drives the real binary to
# capture the landing page screenshots as WebP. The container's app-data dir is
# throwaway, so the host's real library is never in reach.
set -eu
export DISPLAY=:99

Xvfb :99 -screen 0 1400x875x24 -nolisten tcp &
sleep 1

test -x /usr/bin/benchvault || { echo "FAIL: /usr/bin/benchvault missing"; exit 2; }
test -x /app/seed_demo  || { echo "FAIL: /app/seed_demo missing"; exit 2; }

/app/seed_demo /root/.local/share/dev.manzari.benchvault --force

tauri-driver --port 4444 &
sleep 2

mkdir -p /out /tmp/shots
status=0
python3 /spike/promo_shots.py /tmp/shots || status=$?

for png in /tmp/shots/*.png; do
  case "$png" in
    */99-failure-*) cp "$png" /out/ ;;
    *) cwebp -quiet -q 80 "$png" -o "/out/$(basename "${png%.png}").webp" ;;
  esac
done
exit "$status"
