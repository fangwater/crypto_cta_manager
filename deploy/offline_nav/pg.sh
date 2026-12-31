#!/usr/bin/env bash
# The offline system's own PostgreSQL, which keeps only the page's labels.
#   pg.sh init BUNDLE.tar.gz   install scripts/build_postgresql_user_bundle.sh's
#                              output and create the empty database, once
#   pg.sh start | stop | backup FILE
# It has no TCP listener. Only this Unix user can reach the socket directory, so
# there is no password to keep.
set -euo pipefail
umask 077
root=$(cd "$(dirname "$0")/.." && pwd)
pg=$root/pg
bin=$pg/16/bin
socket=$pg/run
# The bundle was linked for another directory.
export LD_LIBRARY_PATH=$pg/16/lib

start() {
  "$bin/pg_ctl" -D "$pg/data" status >/dev/null && return
  setsid "$bin/pg_ctl" -D "$pg/data" -l "$root/logs/postgres.log" -w -t 60 start >/dev/null </dev/null
}

case ${1:-} in
init)
  bundle=$(realpath "$2")
  [[ -e $pg ]] && { echo "$pg already exists; nothing was changed" >&2; exit 1; }
  (cd "$(dirname "$bundle")" && sha256sum --check --quiet "$(basename "$bundle").sha256")
  mkdir -p "$socket" "$root/logs"
  tar -xzf "$bundle" -C "$pg"
  "$bin/initdb" -D "$pg/data" -U offline_nav --auth=trust --encoding=UTF8 --locale=C --data-checksums >/dev/null
  cat >>"$pg/data/postgresql.conf" <<CONF
listen_addresses = ''
unix_socket_directories = '$socket'
unix_socket_permissions = 0700
max_connections = 20
CONF
  start
  "$bin/createdb" -h "$socket" -U offline_nav offline_nav
  "$bin/psql" -h "$socket" -U offline_nav -d offline_nav -v ON_ERROR_STOP=1 -1 -q -f "$root/bin/schema.sql"
  ;;
start) start ;;
stop) "$bin/pg_ctl" -D "$pg/data" -m fast -w stop ;;
backup) "$bin/pg_dump" -h "$socket" -U offline_nav -d offline_nav -f "$2" ;;
*) echo "usage: $0 init BUNDLE | start | stop | backup FILE" >&2; exit 2 ;;
esac
