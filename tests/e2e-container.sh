#!/usr/bin/env bash
# End-to-end test of clients in containers: the daemon runs on the host with
# PGM_RUNTIME_DIR set, and `pgm create` runs in a container that mounts that
# directory and its own copy of the project at another path, the way a CI job
# container on a forgejo/act runner would.
#
# Usage: tests/e2e-container.sh <path to a Linux pgm>
#
# Linux only: the pgm binary has to run inside the job container, and unix
# sockets don't cross Docker Desktop's bind mounts.
set -euo pipefail

if [[ $(uname -s) != Linux ]]; then
  echo "e2e-container: skipped (needs a Linux Docker host)"
  exit 0
fi

pgm=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
id=$$
container=pgm-e2e-ct-$id
dir=$(mktemp -d)
export PGM_RUNTIME_DIR=$dir/run
# Has psql, and a glibc new enough for a binary built on a current distribution.
job_image=postgres:17-trixie

cleanup() {
  (cd "$dir/host" && "$pgm" down --purge >/dev/null 2>&1) || true
  docker rm -f "$container" >/dev/null 2>&1 || true
  docker volume rm "$container-data" >/dev/null 2>&1 || true
  # Postgres created its socket files as another user.
  docker run --rm -v "$dir:/d" "$job_image" rm -rf /d/run >/dev/null 2>&1 || true
  rm -rf "$dir"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  log=$PGM_RUNTIME_DIR/pgm-$container.log
  if [[ -f "$log" ]]; then
    echo "--- daemon log ---" >&2
    tail -50 "$log" >&2
  fi
  exit 1
}

# Runs a shell command in a job container with the project copy in /workspace/job.
job() {
  docker run --rm \
    -v "$PGM_RUNTIME_DIR:$PGM_RUNTIME_DIR" -e PGM_RUNTIME_DIR \
    -v "$pgm:/usr/local/bin/pgm:ro" \
    -v "$dir/job:/workspace/job" -w /workspace/job \
    "$job_image" sh -c "$1"
}

mkdir -p "$dir/host/db"
cd "$dir/host"
cat >db/schema.sql <<'SQL'
create table item (id serial primary key, name text not null);
insert into item (name) values ('a'), ('b');
SQL
cat >pgm.toml <<TOML
container = "$container"
image = "postgres:17"
port = $((20000 + id % 10000))
volume = "$container-data"

[templates.app]
seeds = ["db/schema.sql"]
standby = 2
TOML
cp -R "$dir/host" "$dir/job"
docker pull -q "$job_image" >/dev/null

echo "== up, with the daemon and Postgres sockets under PGM_RUNTIME_DIR"
"$pgm" up
[[ -S $PGM_RUNTIME_DIR/pgm-$container.sock ]] || fail "no daemon socket in $PGM_RUNTIME_DIR"
[[ -S $PGM_RUNTIME_DIR/pg-$container/.s.PGSQL.5432 ]] || fail "no Postgres socket in $PGM_RUNTIME_DIR"
[[ $("$pgm" create app) == *"host=$PGM_RUNTIME_DIR/pg-$container"* ]] || fail "create didn't return a socket URL"

echo "== a job container creates a database through the daemon and reaches it over the socket"
rows=$(job 'psql "$(pgm create app)" -tAc "select count(*) from item"') || fail "job failed"
[[ $rows == 2 ]] || fail "job saw $rows rows"
grep -q "(remote)" "$PGM_RUNTIME_DIR/pgm-$container.log" || fail "the create wasn't served as remote"

echo "== status and drop work through the daemon, per job container"
other=$(cd "$dir/host" && "$pgm" status -A | grep -c 'app_' || true)
job '
  set -e
  a=$(pgm create app -o name)
  b=$(pgm create app -o name)
  pgm status | grep -q "^  $a\$"
  pgm status | grep -q "^  $b\$"
  pgm status | grep -q "\[ready\]"
  pgm drop "$a"
  if pgm status | grep -q "^  $a\$"; then echo "$a is still listed"; exit 1; fi
  pgm drop --all
  pgm status
  if pgm status | grep -q "^  $b\$"; then echo "$b is still listed"; exit 1; fi
' || fail "status/drop in a job container"
# The first job's database, at the same path but from another container, is still there.
[[ $(cd "$dir/host" && "$pgm" status -A | grep -c 'app_' || true) == "$other" ]] ||
  fail "drop --all in one job dropped another job's databases"

echo "== seeds the host has no checkout of are refused"
echo "insert into item (name) values ('c');" >>"$dir/job/db/schema.sql"
if out=$(job 'pgm create app' 2>&1); then
  fail "create with unknown seeds succeeded: $out"
fi
[[ $out == *"isn't built on the daemon's host"* ]] || fail "unexpected error: $out"

echo "== remote databases expire"
"$pgm" daemon stop
sleep 2
PGM_REMOTE_TTL=1s "$pgm" daemon start
remote_dbs() {
  docker exec "$container" psql -U postgres -tAc \
    "select count(*) from pg_database where shobj_description(oid, 'pg_database') like 'pgm:db:%:remote:%'"
}
for _ in $(seq 20); do
  [[ $(remote_dbs) == 0 ]] && break
  sleep 0.5
done
[[ $(remote_dbs) == 0 ]] || fail "remote databases weren't expired"

echo "== down"
"$pgm" down --purge

echo "e2e-container: all passed"
