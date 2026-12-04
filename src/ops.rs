//! Template / standby / database operations.
//!
//! One container can serve many projects (typically git worktrees of the same repo, each with
//! its own pgm.toml pointing at the same container). Templates are therefore versioned by the
//! hash of their seed files: each worktree uses the version matching its own seeds, and
//! worktrees with identical seeds share a template and standby pool.
//!
//! All state lives in Postgres. Every database pgm manages carries a `COMMENT ON DATABASE` tag:
//!
//! | kind     | name                       | comment                                  |
//! |----------|----------------------------|------------------------------------------|
//! | template | `pgm_tpl_<tpl>_<hash>`     | `pgm:template:<tpl>:<hash>`              |
//! | standby  | `pgm_sb_<tpl>_<rand>`      | `pgm:standby:<tpl>:<hash>`               |
//! | building | `pgm_build_<tpl>_<rand>`   | `pgm:building:<tpl>:<hash>:<pid>`        |
//! | database | anything                   | `pgm:db:<tpl>:<hash>:<project dir>`      |
//! | remote   | anything                   | `pgm:db:<tpl>:<hash>:remote:<time>:<dir>` |
//!
//! Projects that use the container are recorded in the `pgm_projects` table (in the `postgres`
//! database) so `gc` can tell which template versions are still needed.
//!
//! Claiming a standby is a single atomic `ALTER DATABASE .. RENAME`, so concurrent
//! `pgm create` calls never hand out the same database.

use crate::config::{Project, validate_name};
use crate::docker::{Conn, Pg};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Template,
    Standby,
    Building { pid: Option<u32> },
    Database { owner: Option<String> },
}

#[derive(Debug, Clone)]
pub struct Db {
    pub name: String,
    pub template: String,
    pub hash: String,
    pub kind: Kind,
}

impl Db {
    fn is(&self, tpl: &str, hash: &str) -> bool {
        self.template == tpl && self.hash == hash
    }
}

pub fn template_db(tpl: &str, hash: &str) -> String {
    format!("pgm_tpl_{tpl}_{hash}")
}

fn rand_suffix() -> String {
    let mut n = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    (0..8)
        .map(|_| {
            let c = alphabet[(n % 36) as usize] as char;
            n /= 36;
            c
        })
        .collect()
}

/// Owner prefix of databases created for clients on other machines:
/// `remote:<unix time>:<client id>:<client project dir>`.
pub const REMOTE_OWNER: &str = "remote:";

/// Creation time of a database created by `create_remote`, from its owner.
fn remote_created(owner: &str) -> Option<u64> {
    owner
        .strip_prefix(REMOTE_OWNER)?
        .split(':')
        .next()?
        .parse()
        .ok()
}

/// The `<client id>:<client project dir>` part of a remote database's owner.
pub fn remote_client(owner: &str) -> Option<&str> {
    owner
        .strip_prefix(REMOTE_OWNER)?
        .split_once(':')
        .map(|(_, c)| c)
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true)
}

pub fn validate_db_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        bail!("invalid database name `{name}`: use 1-63 chars of [a-z0-9_]");
    }
    if name.starts_with("pgm_") {
        bail!("database names starting with `pgm_` are reserved");
    }
    Ok(())
}

/// Template versions still needed by some registered project.
struct Live {
    versions: BTreeSet<(String, String)>,
    /// Templates whose current hash couldn't be computed (missing seed file); keep all versions.
    keep_all: BTreeSet<String>,
    projects: BTreeSet<String>,
}

pub struct Ops<'a> {
    pub project: &'a Project,
    pub pg: Pg<'a>,
}

impl<'a> Ops<'a> {
    pub fn new(project: &'a Project) -> Self {
        Ops {
            project,
            pg: Pg::new(project),
        }
    }

    pub fn with_conn(project: &'a Project, conn: Conn) -> Self {
        Ops {
            project,
            pg: Pg::with_conn(project, conn),
        }
    }

    pub fn owner(&self) -> String {
        self.project.dir.to_string_lossy().into_owned()
    }

    pub fn hash(&self, tpl: &str) -> Result<String> {
        self.project.seed_hash(self.project.template(tpl)?)
    }

    /// All pgm-managed databases.
    pub fn inventory(&self) -> Result<Vec<Db>> {
        let rows = self.pg.query(
            "postgres",
            "SELECT d.datname, shobj_description(d.oid, 'pg_database') AS c \
             FROM pg_database d \
             WHERE shobj_description(d.oid, 'pg_database') LIKE 'pgm:%' \
             ORDER BY d.datname;",
        )?;
        let mut out = vec![];
        for row in rows {
            let [name, comment] =
                <[String; 2]>::try_from(row).map_err(|r| anyhow::anyhow!("bad row {r:?}"))?;
            let parts: Vec<&str> = comment.splitn(5, ':').collect();
            let (kind, template, hash) = match parts.as_slice() {
                ["pgm", "template", t, h] => (Kind::Template, t, *h),
                ["pgm", "standby", t, h] if name.starts_with("pgm_sb_") => (Kind::Standby, t, *h),
                // Mid-claim: renamed but comment not yet updated.
                ["pgm", "standby", t, h] => (Kind::Database { owner: None }, t, *h),
                ["pgm", "building", t, h, pid] => (
                    Kind::Building {
                        pid: pid.parse().ok(),
                    },
                    t,
                    *h,
                ),
                ["pgm", "db", t, h, owner] => (
                    Kind::Database {
                        owner: Some(owner.to_string()),
                    },
                    t,
                    *h,
                ),
                // Pre-versioning tags: unusable as templates/standbys, so gc will drop them.
                ["pgm", "db", t, ..] => (Kind::Database { owner: None }, t, ""),
                ["pgm", "template" | "standby", t, ..] => (Kind::Standby, t, ""),
                _ => continue,
            };
            out.push(Db {
                template: template.to_string(),
                hash: hash.to_string(),
                name,
                kind,
            });
        }
        Ok(out)
    }

    fn lock(&self) -> Result<File> {
        let path = self.project.lock_path();
        let f = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening lock file {}", path.display()))?;
        f.lock()?;
        Ok(f)
    }

    fn drop_db(&self, name: &str) -> Result<()> {
        self.pg.exec(
            "postgres",
            &format!(
                "ALTER DATABASE {0} IS_TEMPLATE false;\nDROP DATABASE IF EXISTS {0} WITH (FORCE);",
                ident(name)
            ),
        )
    }

    /// Record this project as a user of the container (for `gc`).
    pub fn register(&self) -> Result<()> {
        self.pg.exec(
            "postgres",
            &format!(
                "CREATE TABLE IF NOT EXISTS pgm_projects (dir text PRIMARY KEY, last_used timestamptz NOT NULL);\n\
                 INSERT INTO pgm_projects VALUES ({0}, now()) ON CONFLICT (dir) DO UPDATE SET last_used = now();",
                literal(&self.owner())
            ),
        )
    }

    pub fn projects(&self) -> Result<Vec<String>> {
        Ok(self
            .pg
            .query("postgres", "SELECT dir FROM pgm_projects ORDER BY dir;")?
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect())
    }

    /// Make sure the template version matching the current seed files exists.
    pub fn ensure_template(&self, tpl: &str) -> Result<String> {
        let hash = self.hash(tpl)?;
        let built = |ops: &Self| -> Result<bool> {
            Ok(ops
                .inventory()?
                .iter()
                .any(|d| d.kind == Kind::Template && d.is(tpl, &hash)))
        };
        if built(self)? {
            return Ok(hash);
        }
        // Within one process (the daemon), concurrent requests for an unbuilt version wait
        // for a single build instead of each running the seeds and build command.
        let version_lock = {
            static BUILDS: Mutex<BTreeMap<String, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());
            let mut builds = BUILDS.lock().unwrap_or_else(|e| e.into_inner());
            builds
                .entry(format!("{}/{tpl}/{hash}", self.project.config.container))
                .or_default()
                .clone()
        };
        let _building = version_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !built(self)? {
            self.build_template(tpl, false)?;
        }
        Ok(hash)
    }

    /// Build the template version for the current seed files. With `force`, an existing
    /// version with the same hash (and its standbys) is replaced; otherwise it is kept.
    pub fn build_template(&self, tpl: &str, force: bool) -> Result<()> {
        let tcfg = self.project.template(tpl)?;
        let hash = self.project.seed_hash(tcfg)?;
        let build = format!("pgm_build_{tpl}_{}", rand_suffix());
        eprintln!("building template {tpl} ({hash})");
        self.pg.exec(
            "postgres",
            &format!(
                "CREATE DATABASE {0};\nCOMMENT ON DATABASE {0} IS {1};",
                ident(&build),
                literal(&format!("pgm:building:{tpl}:{hash}:{}", std::process::id()))
            ),
        )?;
        let seeded = (|| -> Result<()> {
            for path in self.project.seed_paths(tcfg) {
                eprintln!("  applying {}", path.display());
                self.pg.run_file(&build, &path)?;
            }
            if let Some(cmd) = &tcfg.build {
                eprintln!("  running {cmd}");
                let out = Command::new("sh")
                    .args(["-c", cmd])
                    .current_dir(&self.project.dir)
                    .env("DATABASE_URL", self.pg.url(&build))
                    .env("PGM_DATABASE", &build)
                    .stdin(Stdio::null())
                    .output()
                    .with_context(|| format!("running {cmd}"))?;
                if !out.status.success() {
                    let text = format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    let tail: Vec<&str> = text.lines().rev().take(40).collect();
                    let tail: Vec<&str> = tail.into_iter().rev().collect();
                    bail!(
                        "build command failed ({}):\n{}",
                        out.status,
                        tail.join("\n")
                    );
                }
            }
            self.pg.exec(&build, "ANALYZE;")
        })();
        if let Err(e) = seeded {
            let _ = self.drop_db(&build);
            return Err(e.context(format!("seeding template {tpl} failed")));
        }

        let _lock = self.lock()?;
        let existing: Vec<Db> = self
            .inventory()?
            .into_iter()
            .filter(|d| d.is(tpl, &hash))
            .collect();
        if existing.iter().any(|d| d.kind == Kind::Template) {
            if !force {
                // Another worktree built the same version while we were seeding.
                self.drop_db(&build)?;
                return Ok(());
            }
            for db in existing
                .iter()
                .filter(|d| matches!(d.kind, Kind::Template | Kind::Standby))
            {
                self.drop_db(&db.name)?;
            }
        }
        let tdb = template_db(tpl, &hash);
        self.pg.exec(
            "postgres",
            &format!(
                // Anything the build left connected would block the rename and every clone.
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = {bl};\n\
                 ALTER DATABASE {b} RENAME TO {t};\n\
                 ALTER DATABASE {t} WITH IS_TEMPLATE true ALLOW_CONNECTIONS false;\n\
                 COMMENT ON DATABASE {t} IS {c};",
                b = ident(&build),
                bl = literal(&build),
                t = ident(&tdb),
                c = literal(&format!("pgm:template:{tpl}:{hash}")),
            ),
        )?;
        eprintln!("template {tpl} ready ({tdb})");
        Ok(())
    }

    /// Bring the standby pool of the current version of `tpl` to its configured size.
    pub fn fill(&self, tpl: &str) -> Result<()> {
        let want = self.project.template(tpl)?.standby;
        self.fill_version(tpl, &self.hash(tpl)?, want)
    }

    /// Bring the standby pool of one template version to `want` databases.
    pub fn fill_version(&self, tpl: &str, hash: &str, want: u32) -> Result<()> {
        let (hash, want) = (hash.to_owned(), want as usize);
        let _lock = self.lock()?;
        let inv = self.inventory()?;
        if !inv
            .iter()
            .any(|d| d.kind == Kind::Template && d.is(tpl, &hash))
        {
            bail!("template {tpl} ({hash}) is not built (run `pgm sync`)");
        }
        let have: Vec<&Db> = inv
            .iter()
            .filter(|d| d.kind == Kind::Standby && d.is(tpl, &hash))
            .collect();
        for db in have.iter().skip(want) {
            self.drop_db(&db.name)?;
        }
        let tdb = template_db(tpl, &hash);
        for _ in have.len()..want {
            let name = format!("pgm_sb_{tpl}_{}", rand_suffix());
            self.pg.exec(
                "postgres",
                &format!(
                    "CREATE DATABASE {n} TEMPLATE {t};\nCOMMENT ON DATABASE {n} IS {c};",
                    n = ident(&name),
                    t = ident(&tdb),
                    c = literal(&format!("pgm:standby:{tpl}:{hash}"))
                ),
            )?;
        }
        if have.len() != want {
            eprintln!("standby pool {tpl}: {} -> {want}", have.len());
        }
        Ok(())
    }

    /// Refill pools in a detached child process so `create` returns immediately.
    pub fn fill_in_background(&self, tpl: &str) {
        let log = self.project.log_path();
        let stderr = File::options()
            .create(true)
            .append(true)
            .open(&log)
            .map(Stdio::from);
        let spawned = std::env::current_exe().and_then(|exe| {
            Command::new(exe)
                .args(["fill", tpl])
                .current_dir(&self.project.dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(stderr.unwrap_or_else(|_| Stdio::null()))
                .spawn()
        });
        if let Err(e) = spawned {
            eprintln!("warning: could not start background refill: {e}");
        }
    }

    /// Make Postgres match this project's config: build missing template versions, fill every
    /// standby pool, then garbage-collect versions no project uses any more.
    pub fn sync(&self) -> Result<()> {
        self.register()?;
        for tpl in self.project.config.templates.keys() {
            self.ensure_template(tpl)?;
            self.fill(tpl)?;
        }
        if let Err(e) = self.gc(false) {
            eprintln!("warning: gc skipped: {e:#}");
        }
        Ok(())
    }

    fn live(&self) -> Result<Live> {
        let mut live = Live {
            versions: BTreeSet::new(),
            keep_all: BTreeSet::new(),
            projects: BTreeSet::new(),
        };
        for dir in self.projects()? {
            let path = Path::new(&dir);
            let project = if path == self.project.dir {
                None
            } else if !path.join(crate::config::CONFIG_FILE).is_file() {
                eprintln!(
                    "forgetting {dir} (no {} there any more)",
                    crate::config::CONFIG_FILE
                );
                self.pg.exec(
                    "postgres",
                    &format!("DELETE FROM pgm_projects WHERE dir = {};", literal(&dir)),
                )?;
                continue;
            } else {
                let p = Project::load(path).with_context(|| format!("loading project {dir}"))?;
                if p.config.container != self.project.config.container {
                    self.pg.exec(
                        "postgres",
                        &format!("DELETE FROM pgm_projects WHERE dir = {};", literal(&dir)),
                    )?;
                    continue;
                }
                Some(p)
            };
            let p = project.as_ref().unwrap_or(self.project);
            for (tpl, tcfg) in &p.config.templates {
                match p.seed_hash(tcfg) {
                    Ok(h) => live.versions.insert((tpl.clone(), h)),
                    Err(_) => live.keep_all.insert(tpl.clone()),
                };
            }
            live.projects.insert(dir);
        }
        Ok(live)
    }

    /// Drop template versions and standbys no registered project needs, and builds whose
    /// process died. With `orphans`, also drop databases owned by projects that are gone.
    /// Returns the orphaned databases (dropped or not).
    pub fn gc(&self, orphans: bool) -> Result<Vec<String>> {
        let live = self.live()?;
        let _lock = self.lock()?;
        let mut orphaned = vec![];
        for db in self.inventory()? {
            let needed = live.keep_all.contains(&db.template)
                || live
                    .versions
                    .contains(&(db.template.clone(), db.hash.clone()));
            match &db.kind {
                Kind::Template | Kind::Standby if !needed => {
                    eprintln!("gc: dropping unused {}", db.name);
                    self.drop_db(&db.name)?;
                }
                Kind::Building { pid: Some(pid) } if !process_alive(*pid) => {
                    eprintln!("gc: dropping interrupted build {}", db.name);
                    self.drop_db(&db.name)?;
                }
                Kind::Database { owner: Some(o) } if !live.projects.contains(o) => {
                    if orphans {
                        eprintln!("gc: dropping {} (project {o} is gone)", db.name);
                        self.drop_db(&db.name)?;
                    }
                    orphaned.push(db.name);
                }
                _ => {}
            }
        }
        Ok(orphaned)
    }

    /// Hand out a database for `tpl`, preferring a pre-created standby.
    /// With `replace`, an existing pgm-created database of the same name is dropped first.
    pub fn create(
        &self,
        tpl: &str,
        name: Option<String>,
        replace: bool,
        refill: bool,
    ) -> Result<String> {
        validate_name(tpl)?;
        let tcfg = self.project.template(tpl)?;
        let name = self.reserve_name(tpl, name, replace)?;
        self.register()?;
        let hash = self.ensure_template(tpl)?;
        self.claim(tpl, &hash, &name, &self.owner())?;
        if refill && tcfg.standby > 0 {
            self.fill_in_background(tpl);
        }
        Ok(name)
    }

    /// Hand out a database from an already built template version, for a client whose
    /// project directory isn't on this machine (e.g. a CI job in a container). Its seed
    /// files can't be read here, so the version must have been built from a local checkout.
    /// The database's owner records `client` (`<client id>:<project dir>`) and the creation
    /// time, so `expire_remote` can drop it later.
    pub fn create_remote(
        &self,
        tpl: &str,
        hash: &str,
        name: Option<String>,
        replace: bool,
        client: &str,
    ) -> Result<String> {
        validate_name(tpl)?;
        if hash.is_empty() || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("invalid template version `{hash}`");
        }
        let built = self
            .inventory()?
            .iter()
            .any(|d| d.kind == Kind::Template && d.is(tpl, hash));
        if !built {
            bail!(
                "template {tpl} version {hash} isn't built on the daemon's host; it is only built \
                 for seed files a checkout there uses (run `pgm sync` in a checkout of this commit)"
            );
        }
        let name = self.reserve_name(tpl, name, replace)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.claim(tpl, hash, &name, &format!("{REMOTE_OWNER}{now}:{client}"))?;
        Ok(name)
    }

    /// Pick the new database's name, dropping an existing one with `replace`.
    fn reserve_name(&self, tpl: &str, name: Option<String>, replace: bool) -> Result<String> {
        let name = match name {
            Some(n) => n,
            None => format!("{tpl}_{}", rand_suffix()),
        };
        validate_db_name(&name)?;
        let exists = self.pg.query(
            "postgres",
            &format!(
                "SELECT 1 FROM pg_database WHERE datname = {};",
                literal(&name)
            ),
        )?;
        if !exists.is_empty() {
            let ours = self
                .inventory()?
                .into_iter()
                .any(|d| d.name == name && matches!(d.kind, Kind::Database { .. }));
            if !(replace && ours) {
                bail!("database {name} already exists");
            }
            self.drop_db(&name)?;
        }
        Ok(name)
    }

    /// Turn a standby of `tpl`/`hash` into `name`, or clone the template if none is left.
    fn claim(&self, tpl: &str, hash: &str, name: &str, owner: &str) -> Result<()> {
        let mut claimed = false;
        for sb in self
            .inventory()?
            .iter()
            .filter(|d| d.kind == Kind::Standby && d.is(tpl, hash))
        {
            // Rename is atomic: if another process claimed this one first, it no longer exists.
            if self
                .pg
                .exec(
                    "postgres",
                    &format!(
                        "ALTER DATABASE {} RENAME TO {};",
                        ident(&sb.name),
                        ident(name)
                    ),
                )
                .is_ok()
            {
                claimed = true;
                break;
            }
        }
        if !claimed {
            self.pg.exec(
                "postgres",
                &format!(
                    "CREATE DATABASE {} TEMPLATE {};",
                    ident(name),
                    ident(&template_db(tpl, hash))
                ),
            )?;
        }
        let comment = literal(&format!("pgm:db:{tpl}:{hash}:{owner}"));
        self.pg.exec(
            "postgres",
            &format!("COMMENT ON DATABASE {} IS {comment};", ident(name)),
        )
    }

    /// Drop databases handed out by `create_remote` more than `ttl` ago.
    pub fn expire_remote(&self, ttl: std::time::Duration) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        for db in self.inventory()? {
            let Kind::Database { owner: Some(owner) } = &db.kind else {
                continue;
            };
            let Some(created) = remote_created(owner) else {
                continue;
            };
            if now.saturating_sub(created) > ttl.as_secs() {
                eprintln!("expiring {} (created by {owner})", db.name);
                self.drop_db(&db.name)?;
            }
        }
        Ok(())
    }

    pub fn drop(&self, names: &[String]) -> Result<()> {
        let inv = self.inventory()?;
        for name in names {
            match inv.iter().find(|d| &d.name == name) {
                Some(Db {
                    kind: Kind::Database { .. },
                    ..
                }) => {
                    self.drop_db(name)?;
                    eprintln!("dropped {name}");
                }
                Some(_) => {
                    bail!("{name} is a template/standby database; use `pgm template` commands")
                }
                None => bail!("{name} is not a pgm-managed database"),
            }
        }
        Ok(())
    }

    /// Databases created by pgm, optionally limited to this project.
    pub fn databases(&self, all_projects: bool) -> Result<Vec<Db>> {
        let me = self.owner();
        Ok(self
            .inventory()?
            .into_iter()
            .filter(|d| match &d.kind {
                Kind::Database { owner } => all_projects || owner.as_deref() == Some(me.as_str()),
                _ => false,
            })
            .collect())
    }

    pub fn summary(&self) -> Result<BTreeMap<String, Summary>> {
        let inv = self.inventory()?;
        let me = self.owner();
        let mut out = BTreeMap::new();
        for (tpl, tcfg) in &self.project.config.templates {
            let hash = self.project.seed_hash(tcfg).ok();
            let cur = |d: &&Db| hash.as_deref().is_some_and(|h| d.is(tpl, h));
            out.insert(
                tpl.clone(),
                Summary {
                    hash: hash.clone(),
                    want: tcfg.standby,
                    built: inv.iter().filter(cur).any(|d| d.kind == Kind::Template),
                    standby: inv
                        .iter()
                        .filter(cur)
                        .filter(|d| d.kind == Kind::Standby)
                        .count(),
                    other_versions: inv
                        .iter()
                        .filter(|d| d.template == *tpl && d.kind == Kind::Template && !cur(d))
                        .count(),
                    databases: inv
                        .iter()
                        .filter(|d| {
                            d.template == *tpl
                                && d.kind
                                    == (Kind::Database {
                                        owner: Some(me.clone()),
                                    })
                        })
                        .map(|d| d.name.clone())
                        .collect(),
                },
            );
        }
        Ok(out)
    }
}

#[derive(Debug)]
pub struct Summary {
    pub hash: Option<String>,
    pub want: u32,
    pub built: bool,
    pub standby: usize,
    pub other_versions: usize,
    pub databases: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_owner_time() {
        assert_eq!(
            remote_created("remote:1700000000:/workspace/a:b"),
            Some(1700000000)
        );
        assert_eq!(remote_created("/home/me/project"), None);
        assert_eq!(remote_created("remote:x:/w"), None);
        assert_eq!(
            remote_client("remote:1700000000:abc123:/workspace/a:b"),
            Some("abc123:/workspace/a:b")
        );
        assert_eq!(remote_client("/home/me/project"), None);
    }
}
