#!/usr/bin/env bash
# End-to-end smoke test: drives the pgm binary against a real Postgres in Docker.
#
# Usage: tests/e2e.sh <path to pgm>
#
# Runs in a temporary project with its own container, port and volume, so it
# doesn't touch any other pgm container, and removes them when it exits.
set -euo pipefail

pgm=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
id=$$
container=pgm-e2e-$id
dir=$(mktemp -d)

cleanup() {
  (cd "$dir" && "$pgm" down --purge >/dev/null 2>&1) || true
  docker rm -f "$container" >/dev/null 2>&1 || true
  docker volume rm "$container-data" >/dev/null 2>&1 || true
  rm -rf "$dir"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  log="${TMPDIR:-/tmp}/pgm-$container.log"
  if [[ -f "$log" ]]; then
    echo "--- daemon log ---" >&2
    tail -50 "$log" >&2
  fi
  exit 1
}

# Counts the rows of `table` in database `db`, through psql in the container.
count() {
  docker exec "$container" psql -U postgres -d "$1" -tAc "select count(*) from $2"
}

cd "$dir"
mkdir db
cat >db/schema.sql <<'SQL'
create table item (id serial primary key, name text not null);
SQL
cat >db/seed.sql <<'SQL'
insert into item (name) values ('a'), ('b');
SQL
cat >pgm.toml <<TOML
container = "$container"
image = "postgres:17"
port = $((20000 + id % 10000))
user = "postgres"
password = "postgres"
volume = "$container-data"

[templates.app]
seeds = ["db/schema.sql", "db/seed.sql"]
standby = 2
TOML

echo "== up"
"$pgm" up

echo "== create from the template"
db=$("$pgm" create app -o name)
[[ $(count "$db" item) == 2 ]] || fail "$db doesn't have the seed rows"

echo "== databases are independent of each other and of the template"
docker exec "$container" psql -U postgres -d "$db" -qc "insert into item (name) values ('c')"
other=$("$pgm" create app e2e_named -o name)
[[ $other == e2e_named ]] || fail "create with a name returned $other"
[[ $(count "$other" item) == 2 ]] || fail "$other sees another database's rows"

echo "== create --replace starts over"
docker exec "$container" psql -U postgres -d e2e_named -qc "delete from item"
"$pgm" create app e2e_named --replace -o name >/dev/null
[[ $(count e2e_named item) == 2 ]] || fail "--replace didn't recreate e2e_named"

echo "== the daemon refills the standby pool"
for _ in $(seq 30); do
  "$pgm" status | grep -q "standby 2/2" && break
  sleep 1
done
"$pgm" status | grep -q "standby 2/2" || fail "the standby pool wasn't refilled: $("$pgm" status)"

echo "== editing a seed builds a new template version"
echo "insert into item (name) values ('new');" >>db/seed.sql
newer=$("$pgm" create app -o name)
[[ $(count "$newer" item) == 3 ]] || fail "$newer wasn't made from the edited seeds"

echo "== drop"
"$pgm" drop --all
"$pgm" status | grep -q "$db" && fail "drop --all left $db"

echo "== down"
"$pgm" down --purge

echo "e2e: all passed"
