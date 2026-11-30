//! Template / standby / database operations.
//!
//! All state lives in Postgres itself. Every database pgm manages carries a
//! `COMMENT ON DATABASE` tag:
//!
//! | kind     | name                       | comment                        |
//! |----------|----------------------------|--------------------------------|
//! | template | `pgm_tpl_<tpl>`            | `pgm:template:<tpl>:<hash>`    |
//! | standby  | `pgm_sb_<tpl>_<rand>`      | `pgm:standby:<tpl>`            |
//! | building | `pgm_build_<tpl>_<rand>`   | `pgm:building:<tpl>`           |
//! | database | anything                   | `pgm:db:<tpl>`                 |
//!
//! Claiming a standby is a single atomic `ALTER DATABASE .. RENAME`, so concurrent
//! `pgm create` calls never hand out the same database.

use crate::config::{Project, validate_name};
use crate::docker::Pg;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Template { hash: String },
    Standby,
    Building,
    Database,
}

#[derive(Debug, Clone)]
pub struct Db {
    pub name: String,
    pub template: String,
    pub kind: Kind,
}

pub fn template_db(t: &str) -> String {
    format!("pgm_tpl_{t}")
}

fn rand_suffix() -> String {
    let mut n = std::collections::hash_map::RandomState::new().build_hasher().finish();
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    (0..8)
        .map(|_| {
            let c = alphabet[(n % 36) as usize] as char;
            n /= 36;
            c
        })
        .collect()
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub fn validate_db_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        bail!("invalid database name `{name}`: use 1-63 chars of [a-z0-9_]");
    }
    if name.starts_with("pgm_") {
        bail!("database names starting with `pgm_` are reserved");
    }
    Ok(())
}

pub struct Ops<'a> {
    pub project: &'a Project,
    pub pg: Pg<'a>,
}

impl<'a> Ops<'a> {
    pub fn new(project: &'a Project) -> Self {
        Ops { project, pg: Pg::new(&project.config) }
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
            let [name, comment] = <[String; 2]>::try_from(row).map_err(|r| anyhow::anyhow!("bad row {r:?}"))?;
            let parts: Vec<&str> = comment.splitn(4, ':').collect();
            let (kind, template) = match parts.as_slice() {
                ["pgm", "template", t, h] => (Kind::Template { hash: h.to_string() }, t),
                ["pgm", "standby", t] if name.starts_with("pgm_sb_") => (Kind::Standby, t),
                // Mid-claim: renamed but comment not yet updated.
                ["pgm", "standby", t] => (Kind::Database, t),
                ["pgm", "building", t] => (Kind::Building, t),
                ["pgm", "db", t] => (Kind::Database, t),
                _ => continue,
            };
            out.push(Db { template: template.to_string(), name, kind });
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

    /// Build (or rebuild) a template from its seed files, then replace the old template and
    /// its standbys. The old template stays usable until the new one is fully seeded.
    pub fn build_template(&self, tpl: &str) -> Result<()> {
        let tcfg = self.project.template(tpl)?;
        let hash = self.project.seed_hash(tcfg)?;
        let build = format!("pgm_build_{tpl}_{}", rand_suffix());
        eprintln!("building template {tpl}");
        self.pg.exec(
            "postgres",
            &format!(
                "CREATE DATABASE {0};\nCOMMENT ON DATABASE {0} IS {1};",
                ident(&build),
                literal(&format!("pgm:building:{tpl}"))
            ),
        )?;
        let seeded = (|| -> Result<()> {
            for path in self.project.seed_paths(tcfg) {
                eprintln!("  applying {}", path.display());
                self.pg.run_file(&build, &path)?;
            }
            self.pg.exec(&build, "ANALYZE;")
        })();
        if let Err(e) = seeded {
            let _ = self.drop_db(&build);
            return Err(e.context(format!("seeding template {tpl} failed")));
        }

        let _lock = self.lock()?;
        let tdb = template_db(tpl);
        for db in self.inventory()? {
            if db.template == tpl && matches!(db.kind, Kind::Standby | Kind::Template { .. }) {
                self.drop_db(&db.name)?;
            }
        }
        self.pg.exec(
            "postgres",
            &format!(
                "ALTER DATABASE {b} RENAME TO {t};\n\
                 ALTER DATABASE {t} WITH IS_TEMPLATE true ALLOW_CONNECTIONS false;\n\
                 COMMENT ON DATABASE {t} IS {c};",
                b = ident(&build),
                t = ident(&tdb),
                c = literal(&format!("pgm:template:{tpl}:{hash}")),
            ),
        )?;
        eprintln!("template {tpl} ready ({tdb})");
        Ok(())
    }

    /// Bring the standby pool of `tpl` to exactly its configured size.
    pub fn fill(&self, tpl: &str) -> Result<()> {
        let want = self.project.template(tpl)?.standby as usize;
        let _lock = self.lock()?;
        let inv = self.inventory()?;
        if !inv.iter().any(|d| d.template == tpl && matches!(d.kind, Kind::Template { .. })) {
            bail!("template {tpl} is not built (run `pgm sync`)");
        }
        let have: Vec<&Db> = inv.iter().filter(|d| d.template == tpl && d.kind == Kind::Standby).collect();
        for db in have.iter().skip(want) {
            self.drop_db(&db.name)?;
        }
        let tdb = template_db(tpl);
        for _ in have.len()..want {
            let name = format!("pgm_sb_{tpl}_{}", rand_suffix());
            self.pg.exec(
                "postgres",
                &format!(
                    "CREATE DATABASE {n} TEMPLATE {t};\nCOMMENT ON DATABASE {n} IS {c};",
                    n = ident(&name),
                    t = ident(&tdb),
                    c = literal(&format!("pgm:standby:{tpl}"))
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
        let log = std::env::temp_dir().join(format!("pgm-{}.log", self.project.config.container));
        let stderr = File::options().create(true).append(true).open(&log).map(Stdio::from);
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

    /// Make Postgres match the config: build missing/stale templates, clean up
    /// interrupted builds, and fill every standby pool.
    pub fn sync(&self) -> Result<()> {
        let inv = self.inventory()?;
        for db in inv.iter().filter(|d| d.kind == Kind::Building) {
            eprintln!("removing leftover build {}", db.name);
            self.drop_db(&db.name)?;
        }
        for (tpl, tcfg) in &self.project.config.templates {
            let hash = self.project.seed_hash(tcfg)?;
            let current = inv.iter().find_map(|d| match &d.kind {
                Kind::Template { hash } if d.template == *tpl => Some(hash.clone()),
                _ => None,
            });
            match current {
                Some(h) if h == hash => {}
                Some(_) => {
                    eprintln!("seed files for {tpl} changed");
                    self.build_template(tpl)?;
                }
                None => self.build_template(tpl)?,
            }
            self.fill(tpl)?;
        }
        for db in &inv {
            if matches!(db.kind, Kind::Template { .. }) && !self.project.config.templates.contains_key(&db.template) {
                eprintln!("note: template {} is not in pgm.toml (remove with `pgm template rm {}`)", db.template, db.template);
            }
        }
        Ok(())
    }

    /// Hand out a database for `tpl`, preferring a pre-created standby.
    pub fn create(&self, tpl: &str, name: Option<String>, refill: bool) -> Result<String> {
        validate_name(tpl)?;
        let tcfg = self.project.template(tpl)?;
        let name = match name {
            Some(n) => n,
            None => format!("{tpl}_{}", rand_suffix()),
        };
        validate_db_name(&name)?;
        let exists = self.pg.query(
            "postgres",
            &format!("SELECT 1 FROM pg_database WHERE datname = {};", literal(&name)),
        )?;
        if !exists.is_empty() {
            bail!("database {name} already exists");
        }

        let inv = self.inventory()?;
        let tpl_db = inv.iter().find_map(|d| match &d.kind {
            Kind::Template { hash } if d.template == tpl => Some(hash.clone()),
            _ => None,
        });
        match tpl_db {
            None => self.build_template(tpl)?,
            Some(h) if h != self.project.seed_hash(tcfg)? => {
                eprintln!("warning: seed files for {tpl} changed since the template was built (run `pgm sync`)");
            }
            _ => {}
        }

        let comment = literal(&format!("pgm:db:{tpl}"));
        let mut claimed = false;
        for sb in inv.iter().filter(|d| d.template == tpl && d.kind == Kind::Standby) {
            // Rename is atomic: if another process claimed this one first, it no longer exists.
            if self
                .pg
                .exec("postgres", &format!("ALTER DATABASE {} RENAME TO {};", ident(&sb.name), ident(&name)))
                .is_ok()
            {
                claimed = true;
                break;
            }
        }
        if !claimed {
            self.pg.exec(
                "postgres",
                &format!("CREATE DATABASE {} TEMPLATE {};", ident(&name), ident(&template_db(tpl))),
            )?;
        }
        self.pg.exec("postgres", &format!("COMMENT ON DATABASE {} IS {comment};", ident(&name)))?;

        if refill && tcfg.standby > 0 {
            self.fill_in_background(tpl);
        }
        Ok(name)
    }

    pub fn drop(&self, names: &[String]) -> Result<()> {
        let inv = self.inventory()?;
        for name in names {
            match inv.iter().find(|d| &d.name == name) {
                Some(d) if d.kind == Kind::Database => {
                    self.drop_db(name)?;
                    eprintln!("dropped {name}");
                }
                Some(_) => bail!("{name} is a template/standby database; use `pgm template` commands"),
                None => bail!("{name} is not a pgm-managed database"),
            }
        }
        Ok(())
    }

    pub fn remove_template(&self, tpl: &str) -> Result<()> {
        let _lock = self.lock()?;
        for db in self.inventory()? {
            if db.template == tpl && db.kind != Kind::Database {
                self.drop_db(&db.name)?;
            }
        }
        Ok(())
    }

    pub fn summary(&self) -> Result<BTreeMap<String, Summary>> {
        let mut out: BTreeMap<String, Summary> = BTreeMap::new();
        for (tpl, tcfg) in &self.project.config.templates {
            let e = out.entry(tpl.clone()).or_default();
            e.want = Some(tcfg.standby);
            e.config_hash = self.project.seed_hash(tcfg).ok();
        }
        for db in self.inventory()? {
            let e = out.entry(db.template.clone()).or_default();
            match db.kind {
                Kind::Template { hash } => e.built_hash = Some(hash),
                Kind::Standby => e.standby += 1,
                Kind::Database => e.databases.push(db.name),
                Kind::Building => {}
            }
        }
        Ok(out)
    }
}

#[derive(Default, Debug)]
pub struct Summary {
    pub want: Option<u32>,
    pub config_hash: Option<String>,
    pub built_hash: Option<String>,
    pub standby: u32,
    pub databases: Vec<String>,
}

impl Summary {
    pub fn status(&self) -> &'static str {
        match (&self.want, &self.built_hash, &self.config_hash) {
            (None, _, _) => "not in config",
            (Some(_), None, _) => "not built",
            (Some(_), Some(_), None) => "seed files missing",
            (Some(_), Some(b), Some(c)) if b != c => "stale",
            _ => "ready",
        }
    }
}
