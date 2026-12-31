#!/usr/bin/env bash
# Start (or restart) the offline NAV page on all interfaces (operator choice).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
pid_file=$root/run.pid
if [[ -f $pid_file ]]; then
  pid=$(<"$pid_file")
  # Only ever stop our own binary, never a reused PID.
  if [[ $(readlink "/proc/$pid/exe" 2>/dev/null) == "$root/bin/offline_nav"* ]]; then
    kill "$pid"
    # Freeing tens of gigabytes takes a while, and the port is held until then.
    for _ in {1..600}; do [[ -d /proc/$pid ]] || break; sleep 0.1; done
    [[ -d /proc/$pid ]] && { echo "the previous server has not exited" >&2; exit 1; }
  fi
fi
mkdir -p "$root/tmp" "$root/logs"
# Labels are optional: curves are served even if their database cannot start.
[[ ! -d $root/pg/data ]] || "$root/bin/pg.sh" start || echo "label database did not start" >&2
# Reader scratch left by processes that have exited; it holds no data.
rm -rf "$root"/tmp/cta-source-reader-*
TMPDIR=$root/tmp setsid nohup "$root/bin/offline_nav" serve \
  --data "$root/data" --web "$root/web" --bind 0.0.0.0:18301 --labels "$root/pg/run" \
  >>"$root/logs/serve.log" 2>&1 </dev/null &
echo $! >"$pid_file"
