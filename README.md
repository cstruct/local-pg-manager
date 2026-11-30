# pgm — local Postgres database manager

A small Rust CLI for local Postgres databases in Docker. You give it SQL seed files, and it
builds a **template database** from them. New databases are cloned from that template
instantly. You can keep **N databases pre-created on standby**, so `pgm create` is just a rename.

## Install

```sh
cargo install --path .
```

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
| `pgm up` | Start the container (creating it if needed), then `sync` |
| `pgm down [--purge]` | Stop the container. `--purge` also removes the container and its data volume |
| `pgm sync` | Build missing templates, rebuild templates whose seed files changed, top up standby pools |
| `pgm status` | Show the container, templates (ready/stale/not built), standby counts and databases |
| `pgm create <template> [name] [-o url\|name] [--no-refill]` | Create a database and print its URL |
| `pgm drop <name>... \| --all [--template t]` | Drop databases created by `pgm create` |
| `pgm url <name>` / `pgm psql [name]` | Print the connection URL / open psql in the container |
| `pgm fill [template]` | Top up standby pools |
| `pgm template add <name> <seed.sql>... [-n N]` | Add a template and build it |
| `pgm template standby <name> <N>` | Change the standby pool size (grows or shrinks immediately) |
| `pgm template rebuild [name...]` | Rebuild from the seed files (replaces standbys) |
| `pgm template rm <name>` | Remove the template and its standbys. Databases made from it are kept |
| `pgm template list` | List the configured templates |

## Config (`pgm.toml`)

`pgm` looks for `pgm.toml` in the current directory and its parents. Seed paths are relative to that file.

```toml
container = "pgm-postgres"
image = "postgres:17"
port = 54329
user = "postgres"
password = "postgres"
volume = "pgm-data"     # named volume; "" for none

[templates.app]
seeds = ["db/schema.sql", "db/seed.sql"]
standby = 3
```

## How it works

- **Templates.** Each seed set is applied to a scratch database (`pgm_build_*`). Only after every
  file succeeds is the old template swapped out for the new one. The new template is renamed to
  `pgm_tpl_<name>` and marked `IS_TEMPLATE true, ALLOW_CONNECTIONS false`, so it can't be modified.
  A failed seed leaves the previous template untouched.
- **Stale detection.** A hash of the seed files is stored with the template. `pgm status` shows
  `stale` when a seed file changes, and `pgm sync` / `pgm up` rebuild it.
- **Standby pool.** Standbys are `CREATE DATABASE pgm_sb_<tpl>_<rand> TEMPLATE pgm_tpl_<tpl>`.
  `pgm create` claims one with an atomic `ALTER DATABASE … RENAME`, so concurrent creates never get
  the same database. It then starts a detached `pgm fill` to replace the one it took (log:
  `$TMPDIR/pgm-<container>.log`). If the pool is empty, `create` clones the template directly.
- **No state file.** Each database's kind and template are stored in its `COMMENT ON DATABASE`
  (`pgm:template:…`, `pgm:standby:…`, `pgm:db:…`), so Postgres itself is the source of truth.
- Pool refills and template swaps are serialized with a lock file (`$TMPDIR/pgm-<container>.lock`).

There is no daemon. Pools are kept topped up by `up`, `sync`, `fill`, and after every `create`.
