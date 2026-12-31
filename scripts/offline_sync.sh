#!/usr/bin/env bash
# Bring new fills of the listed accounts from the trading host to the offline NAV
# host, then download newly published candles. Runs on the development host, which
# already reaches both; neither host gets credentials for the other.
#
#   offline_sync.sh              sync the accounts whose configured time has come
#   offline_sync.sh SOURCE_ID... sync these now
#   offline_sync.sh --fills-only SOURCE_ID...  without prices, for new accounts
#
# Cron runs the first form every five minutes; how often each account is really
# synced is set on the offline page and answered by `offline_nav due`.
set -uo pipefail
export PATH=/usr/bin:/bin
exec_host=${OFFLINE_EXEC_HOST:-cta_exec}
nav_host=${OFFLINE_NAV_HOST:-crypto_nav_dev}
funding_ip=${OFFLINE_FUNDING_IP:-154.197.32.10}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
state=${XDG_STATE_HOME:-$HOME/.local/state}/offline-nav-sync
umask 077
mkdir -p "$state"
exec 9>"$state/lock"
flock -n 9 || { (($#)) && echo "$(date '+%F %T') another sync is running"; exit 0; }
ssh=(ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=4)
file=$state/export.jsonl.gz
rates=$state/funding.json
trap 'rm -f "$file" "$rates"' EXIT

nav() { "${ssh[@]}" "$nav_host" "cd offline_nav_manager && bin/offline_nav $1 --data \$PWD/data ${*:2}"; }
fills_only=0
[[ ${1-} = --fills-only ]] && { fills_only=1; shift; }
sources=("$@")
if ((!$#)); then
  due=$(nav due) || { echo "$(date '+%F %T') cannot reach the offline host"; exit 1; }
  mapfile -t sources < <(printf '%s' "$due" | grep .)
fi
for source in "${sources[@]}"; do
  [[ $source =~ ^[A-Za-z0-9_-]+$ ]] || { echo "unsafe source id" >&2; exit 2; }
done

# Funding rates of the month that has no public file yet: once a day per symbol,
# unsigned, from the address the online Manager already uses for them.
recent_funding() {
  local pending
  pending=$("${ssh[@]}" "$nav_host" "cat offline_nav_manager/data/funding/$1.pending") || return
  [[ -n $pending ]] || return 0
  [[ $pending =~ ^[0-9A-Z%:\ ]+$ ]] || return
  "${ssh[@]}" "$exec_host" "timeout 1200 python3 -I - $funding_ip $pending" \
    <"$here/offline_recent_funding.py" >"$rates" || return
  "${ssh[@]}" "$nav_host" "cd offline_nav_manager &&
    python3 -I bin/offline_fetch_marks.py --data \$PWD/data --source $1 --recent-funding" <"$rates" || return
  echo "funding rates updated for $(wc -w <<<"$pending") symbols"
}

sync_one() {
  local source=$1 held
  nav record-sync --source "$source" started || return
  held=$(nav held --source "$source") || return
  [[ -z $held || $held =~ ^[0-9]+:[0-9a-f]{64}$ ]] || return
  # Read-only, lowest priority, and capped so it can never squeeze trading out of
  # memory. The link is shared, so at most 1 MB/s is taken. The remote time limit
  # also ends the export if this side dies.
  "${ssh[@]}" "$exec_host" "cd crypto_cta_manager && set -a && . ~/.config/crypto-cta-manager/database.env && set +a &&
    timeout 1800 systemd-run --user --scope -q -p MemoryMax=2G -p MemorySwapMax=0 nice -n 19 ionice -c 3 \
      run/offline-export/offline_nav export --config \$PWD/config/cta-manager.toml --source $source ${held:+--held $held}" \
    2>"$state/export.log" | python3 -I "$here/throttle.py" 1000000 >"$file" || { tail -3 "$state/export.log"; return 1; }
  # A file, not a pipe: import never starts on an unfinished transfer.
  scp -q -o BatchMode=yes "$file" "$nav_host:offline_nav_manager/inbox/sync-$source.jsonl.gz" || return
  "${ssh[@]}" "$nav_host" "cd offline_nav_manager && f=inbox/sync-$source.jsonl.gz &&
    bin/offline_nav import --data \$PWD/data \$f | cut -c1-160; r=\${PIPESTATUS[0]}; rm -f \$f; [ \$r = 0 ]" || return
  ((fills_only)) && return
  "${ssh[@]}" "$nav_host" "cd offline_nav_manager && timeout 1800 python3 -I bin/offline_fetch_marks.py --data \$PWD/data --source $source" || return
  recent_funding "$source" || return
  echo "sent $(stat -c %s "$file") bytes"
}

failed=0
for source in "${sources[@]}"; do
  echo "$(date '+%F %T') $source start"
  if sync_one "$source"; then
    nav record-sync --source "$source" ok
    echo "$(date '+%F %T') $source ok"
  else
    failed=1
    nav record-sync --source "$source" failed
    echo "$(date '+%F %T') $source FAILED; the offline host keeps its previous data"
  fi
done
exit $failed
