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
    for _ in {1..50}; do [[ -d /proc/$pid ]] || break; sleep 0.1; done
  fi
fi
mkdir -p "$root/tmp"
# Reader scratch left by processes that have exited; it holds no data.
rm -rf "$root"/tmp/cta-source-reader-*
TMPDIR=$root/tmp setsid nohup "$root/bin/offline_nav" serve \
  --data "$root/data" --web "$root/web" --bind 0.0.0.0:18301 \
  >>"$root/logs/serve.log" 2>&1 </dev/null &
echo $! >"$pid_file"
