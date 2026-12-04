# pgm — local Postgres database manager

A small Rust CLI for local Postgres databases in Docker. You give it SQL seed files, and it
builds a **template database** from them. New databases are cloned from that template
instantly. You can keep **N databases pre-created on standby**, so `pgm create` is just a rename.

## Install

```sh
cargo install --path .   # or: mise run install
```

Or download a binary for Linux (x86_64, aarch64; glibc 2.35+) or macOS (Apple silicon) from the
GitHub releases.

Requires Docker. `pgm` runs `psql` inside the container, so you don't need Postgres installed on the host.

## Quick start

```sh
pgm init                                             # writes pgm.toml
pgm template add app db/schema.sql db/seed.sql -n 3  # seeds applied in order, keep 3 on standby
pgm up                                               # start container, build templates, fill pools

export DATABASE_URL=$(pgm create app)                # postgres://postgres:postgres@localhost:54329/app_x1y2z3ab
pgm create app my_feature -o name                    # pick the name, print just the name
pgm status
pgm drop my_feature                                  # or: pgm drop --all [--template app]
```

## Commands

| Command | |
|---|---|
| `pgm init` | Write a default `pgm.toml` |
| `pgm up [--no-daemon]` | Pull or build the image, start the container (recreating it if the image changed), `sync`, then start the daemon |
| `pgm down [--purge]` | Stop the daemon and the container. `--purge` also removes the container and its data volume |
| `pgm daemon start\|stop\|status\|run` | Manage the background daemon (`run` = foreground) |
| `pgm sync` | Build the template versions for the current seed files, top up standby pools, then `gc` |
| `pgm status [-A]` | Show the container, templates, standby counts and this worktree's databases (`-A`: every worktree's) |
| `pgm create <template> [name] [-o url\|name] [--no-refill] [--replace]` | Create a database and print its URL. `--replace` first drops an existing pgm-created database of that name |
| `pgm drop <name>... \| --all [--template t] [-A]` | Drop databases created by `pgm create`. `--all` only covers this worktree unless you pass `-A` |
| `pgm gc [--orphans]` | Drop template versions and standbys no worktree uses. `--orphans` also drops databases of deleted worktrees |
| `pgm url <name>` / `pgm psql [name]` | Print the connection URL / open psql in the container |
| `pgm fill [template]` | Top up standby pools |
| `pgm template add <name> <seed.sql>... [-n N]` | Add a template and build it |
| `pgm template standby <name> <N>` | Change the standby pool size (grows or shrinks immediately) |
| `pgm template rebuild [name...]` | Rebuild the current version from the seed files (replaces its standbys) |
| `pgm template rm <name>` | Remove it from `pgm.toml` and gc versions no other worktree uses. Databases made from it are kept |
| `pgm template list` | List the configured templates |

## Config (`pgm.toml`)

`pgm` looks for `pgm.toml` in the current directory and its parents. Seed paths are relative to that file.

```toml
container = "pgm-postgres"
image = "postgres:17"   # or: dockerfile = "docker/Dockerfile"
port = 54329
user = "postgres"
password = "postgres"
volume = "pgm-data"     # named volume; "" for none
command = ["postgres", "-c", "fsync=off"]   # optional; replaces the image's command

[env]                   # optional; extra container environment
POSTGRES_HOST_AUTH_METHOD = "trust"

[templates.app]
seeds = ["db/schema.sql", "db/seed.sql"]
standby = 3
```

Changing `command`, `env`, `port`, `user`, `password` or `volume` recreates the container on the
next `pgm up`. The data volume is kept, unless you changed `volume`, which switches to the new one.

### Building templates with a command

Instead of, or after, `seeds`, a template can run a shell command to build its database, for
example to apply migrations with your own tooling:

```toml
[templates.app]
build = "dbmate --no-dump-schema up"
inputs = ["db/migrations/*.sql"]
standby = 10
```

- `build` runs with `sh -c` from the directory holding `pgm.toml`, after the seeds. `DATABASE_URL`
  points at the database being built, and `PGM_DATABASE` holds its name. If it fails, the last
  40 lines of its output are shown.
- `inputs` are globs, relative to `pgm.toml`, for the files the build reads. pgm can't see inside
  the command, so list everything that should trigger a rebuild. Each pattern must match at least
  one file.
- The template version hash covers the seeds, the `inputs` files and the `build` string.

### Custom image from a Dockerfile

Use `dockerfile` instead of `image` to build your own image, for example to add extensions:

```toml
dockerfile = "docker/postgres.Dockerfile"
context = "docker"        # optional; defaults to the Dockerfile's directory
```

```dockerfile
FROM postgres:17
RUN apt-get update && apt-get install -y postgresql-17-pgvector && rm -rf /var/lib/apt/lists/*
```

- The image must be based on the official `postgres` image. `pgm` relies on its `POSTGRES_USER` and
  `POSTGRES_PASSWORD` environment variables and its data `VOLUME`.
- `pgm up` builds it as `<container>:latest`. Docker's layer cache makes this fast when nothing changed.
- If the resulting image differs from the one the container runs, `pgm up` recreates the container.
  The data volume, and with it every template and database, is kept. This also applies when you
  change `image`.
- Changing the Postgres **major** version needs a fresh data directory (`pgm down --purge`), because
  Postgres can't start on another major's data. `pgm up` prints the container log if startup fails.
- If worktrees configure different images for the same container, each `pgm up` switches the
  container to its own image.

## Worktrees

One container serves every git worktree of a repo, or any set of directories whose `pgm.toml`
names the same `container`. Since `pgm.toml` is usually checked in, this happens automatically.

- **Templates are versioned by seed hash** (`pgm_tpl_<name>_<hash>`). A worktree whose branch
  changes the schema gets its own template and standby pool, so it never disturbs the others.
  Worktrees with identical seeds share one template and pool.
- **Databases belong to the worktree that created them.** `status` and `drop --all` only cover the
  current worktree by default. Pass `-A` to include every worktree.
- **Cleanup.** Each worktree that runs `pgm` is recorded in the container (`pgm_projects` table in
  the `postgres` database). `pgm gc`, which `sync` and `up` also run, reads every recorded
  worktree's `pgm.toml` and drops template versions and standbys none of them need. It forgets
  worktrees whose directory is gone. Their databases are kept until you run `pgm gc --orphans`.
- Database names are global to the container, so an explicit `pgm create app mydb` in two worktrees
  will collide. Auto-generated names won't.

## Daemon

`pgm up` starts one background daemon per container, shared by every worktree, and `pgm down`
stops it. While it runs:

- **`pgm create` is served by the daemon in about 10ms.** It claims a standby over a persistent
  native Postgres connection. Without a daemon, `create` does the work itself, which takes about
  0.3s with a standby available.
- **Pools stay full on their own.** The daemon refills immediately after each claim, and checks
  every 2 seconds anyway.
- **Seed edits are picked up in the background.** Every 2 seconds it re-checks each registered
  worktree's seed files (cached by modification time and size, so large dumps aren't re-read)
  and builds new template versions before you ask for them. A build that fails isn't retried
  until the seed files change again. The error is in the log.
- If worktrees share a template version but set different `standby` counts, the largest wins.
- `gc` runs every minute.

Socket and log: `$TMPDIR/pgm-<container>.sock` and `$TMPDIR/pgm-<container>.log` (or under
`PGM_RUNTIME_DIR`, see below). After
rebuilding `pgm`, restart the daemon with `pgm daemon stop && pgm daemon start`.

## CI runners: tests in containers

On a CI machine that runs jobs in containers (a Forgejo runner, act, and so on), `pgm` can run
on the host and hand databases to the job containers. This needs a Linux host: unix sockets
don't work across Docker Desktop's bind mounts.

**On the host**

1. Set `PGM_RUNTIME_DIR` to an absolute path, such as `/run/pgm`, for every `pgm` invocation on
   the host (in the runner's service environment or `/etc/environment`). The daemon socket, lock
   and log go there, and the container's Postgres socket directory is published at
   `$PGM_RUNTIME_DIR/pg-<container>`. Setting or changing it recreates the container on the
   next `pgm up`; the data volume is kept.
2. Keep a checkout of the repository on the host and run `pgm up` in it. Templates are built
   from the seed files on the host only, so jobs get databases for the template versions that
   this checkout (or any other registered checkout on the host) uses. Keep it current, for
   example with a `git pull` from cron; the daemon picks up seed changes within seconds.
3. Mount the directory into job containers **at the same path**. For a Forgejo runner, in its
   `config.yml`:

   ```yaml
   container:
     valid_volumes: ["/run/pgm"]
     options: -v /run/pgm:/run/pgm
   ```

   The directory's permissions decide who can use the daemon, which serves anyone who can reach
   its socket.

**In the job**

Put the `pgm` binary in the job image (or download a release in a step), set
`PGM_RUNTIME_DIR=/run/pgm` and run `pgm create` in the checkout, as usual:

```sh
export DATABASE_URL=$(pgm create app)
# postgres://postgres:postgres@/app_x1y2z3ab?host=/run/pgm/pg-pgm-postgres&port=5432
```

- The job's `pgm.toml` must name the same container, user and password as the host's, which it
  does when it's the same repository.
- The daemon can't read the job's files, so `create` identifies the template version by the
  hash of the job's seed files. If no checkout on the host has built that version (the branch
  changes the schema, say), `create` fails rather than building it.
- With `PGM_RUNTIME_DIR` set, `create` and `url` return a URL that goes through the Postgres
  unix socket (`?host=<dir>`), on the host too. libpq-based clients, psycopg, node-postgres and
  sqlx accept that; JDBC doesn't.
- `status` and `drop` also go through the daemon. A job's databases are told apart from other
  jobs' by the container's host name (its container ID), since every job checks out to the same
  path: `drop --all` only drops this container's databases, and `status -A` shows everyone's.
  The other commands need Docker and don't work in the job.
- Databases a job doesn't drop are dropped by the daemon once they're older than
  `PGM_REMOTE_TTL` (default `12h`; also `90m`, `2d`, ...; set it where the daemon starts), so
  cancelled jobs don't leave them behind.

## How it works

- **Templates.** Each seed set (and `build` command) is applied to a scratch database (`pgm_build_*`). Only once every
  step succeeds is it renamed to `pgm_tpl_<name>_<hash>` and marked
  `IS_TEMPLATE true, ALLOW_CONNECTIONS false`, so it can't be modified. A failed seed leaves no
  partial database behind.
- **Seed changes.** The hash covers the seed files' paths and contents, the `inputs` files and
  the `build` command. When you edit any of them,
  the next `create` or `sync` builds the new version, and gc drops the old one once no worktree uses it.
- **Standby pool.** Standbys are `CREATE DATABASE pgm_sb_<tpl>_<rand> TEMPLATE pgm_tpl_<tpl>_<hash>`.
  `pgm create` claims one with an atomic `ALTER DATABASE … RENAME`, so concurrent creates never get
  the same database. It then starts a detached `pgm fill` to replace the one it took (log:
  `$TMPDIR/pgm-<container>.log`). If the pool is empty, `create` clones the template directly.
- **No state file.** Each database's kind and template are stored in its `COMMENT ON DATABASE`
  (`pgm:template:<tpl>:<hash>`, `pgm:standby:…`, `pgm:db:<tpl>:<hash>:<worktree>`), so Postgres
  itself is the source of truth.
- Statements on the `postgres` database use a native connection to the published port. Seed
  files and anything else go through `psql` inside the container (`docker exec`), so seeds can
  use psql meta-commands.
- Pool refills and template swaps are serialized with a lock file (`$TMPDIR/pgm-<container>.lock`).
- `create` sends the daemon its project directory and the device and inode of its `pgm.toml`.
  If the daemon sees a different file there, or none, the client is on another machine or in a
  container: it sends the template's hash instead, and the daemon only hands out an already
  built version. `status` and `drop` ask the same way, and then go through the daemon too.

Without the daemon, pools are topped up by `up`, `sync`, `fill`, and a background
`pgm fill` after every `create`.
The lock and log in `$TMPDIR` are per container, so every worktree shares them.

## Development

Tools are pinned in `mise.toml`; `mise install` sets them up.

```sh
mise run lint   # rustfmt, clippy, actionlint
mise run test   # unit tests
mise run e2e    # builds the release binary and drives it against a throwaway container in Docker
                # (on Linux, also tests clients in job containers: tests/e2e-container.sh)
```

CI (`.github/workflows/ci.yml`) runs all three on pull requests and pushes to `main`.

### Releasing

1. Add the release's notes under `## [Unreleased]` in `CHANGELOG.md`.
2. `mise run release:bump 0.2.0` sets the version in `Cargo.toml` and `Cargo.lock` and moves the
   notes under the new version. On `main` it commits on a `release/v0.2.0` branch and opens a pull
   request; on any other branch it commits there.
3. Once that is merged, `mise run release:tag` on `main` tags `v0.2.0` and pushes the tag.
4. The tag starts `.github/workflows/release.yml`. It checks that the tag matches `Cargo.toml`, runs
   CI, builds the binaries, and publishes a GitHub release with the archives, `SHA256SUMS` and the
   changelog section as notes. Versions with a suffix, such as `0.2.0-rc.1`, are marked as prereleases.

## License

MIT, see [LICENSE](LICENSE).
