# Changelog

What each pgm release added, changed, removed or fixed. Release archives are on GitHub releases.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.3.0] - 2026-12-04

### Added

- Clients in containers, such as CI jobs on a Forgejo or act runner, can create databases from a
  daemon on the host. `PGM_RUNTIME_DIR` moves the daemon socket, lock and log to a directory
  that job containers mount, and publishes the container's Postgres socket there, so URLs go
  through it. Such clients get databases from template versions built on the host, by seed hash.
  `status` and `drop` work through the daemon too, per job container, and the daemon drops
  databases jobs leave behind after `PGM_REMOTE_TTL` (default 12h).

## [0.2.0] - 2026-11-30

### Added

- Template databases built from SQL seed files and/or a `build` command, versioned by a hash of
  their seeds, `inputs` files and command, with a pool of pre-created standby databases per template.
- `pgm create` claims a standby with an atomic rename; `--replace` drops an existing database of the same name first.
- One container serves every git worktree of a repo; `gc` drops template versions no worktree needs.
- The Postgres image can be built from a Dockerfile, and the container's `command` and `env` set in `pgm.toml`.
- A background daemon that serves `create` in about 10ms, keeps pools full and builds new template versions ahead of time.
