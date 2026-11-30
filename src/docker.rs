//! Thin wrapper around the `docker` CLI and `psql` running inside the container.

use crate::config::Config;
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Pg<'a> {
    pub cfg: &'a Config,
}

#[derive(Debug, PartialEq)]
pub enum ContainerState {
    Missing,
    Stopped,
    Running,
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().with_context(|| format!("failed to run {cmd:?} (is docker installed?)"))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl<'a> Pg<'a> {
    pub fn new(cfg: &'a Config) -> Self {
        Pg { cfg }
    }

    pub fn state(&self) -> Result<ContainerState> {
        let out = Command::new("docker")
            .args(["inspect", "-f", "{{.State.Running}}", &self.cfg.container])
            .output()
            .context("failed to run docker (is it installed?)")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("No such object") || err.contains("no such object") {
                return Ok(ContainerState::Missing);
            }
            bail!("docker inspect failed: {}", err.trim());
        }
        Ok(match String::from_utf8_lossy(&out.stdout).trim() {
            "true" => ContainerState::Running,
            _ => ContainerState::Stopped,
        })
    }

    pub fn ensure_running(&self) -> Result<()> {
        let c = self.cfg;
        match self.state()? {
            ContainerState::Running => {}
            ContainerState::Stopped => {
                eprintln!("starting container {}", c.container);
                run(Command::new("docker").args(["start", &c.container]))?;
            }
            ContainerState::Missing => {
                eprintln!("creating container {} ({}) on port {}", c.container, c.image, c.port);
                let mut cmd = Command::new("docker");
                cmd.args(["run", "-d", "--name", &c.container])
                    .args(["-p", &format!("{}:5432", c.port)])
                    .args(["-e", &format!("POSTGRES_USER={}", c.user)])
                    .args(["-e", &format!("POSTGRES_PASSWORD={}", c.password)])
                    .args(["--label", "pgm=1"]);
                if !c.volume.is_empty() {
                    // postgres:18+ moved PGDATA under /var/lib/postgresql/<major>; mounting the
                    // parent works for both layouts.
                    cmd.args(["-v", &format!("{}:{}", c.volume, data_mount(&c.image))]);
                }
                cmd.arg(&c.image);
                run(&mut cmd)?;
            }
        }
        self.wait_ready()
    }

    /// Wait until Postgres accepts TCP connections. The image's init phase only listens on
    /// the unix socket, so a TCP check avoids racing the post-init restart.
    fn wait_ready(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let ok = Command::new("docker")
                .args(["exec", &self.cfg.container, "pg_isready", "-q", "-h", "127.0.0.1", "-U", &self.cfg.user])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!("postgres in container {} did not become ready within 60s", self.cfg.container);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn require_running(&self) -> Result<()> {
        if self.state()? != ContainerState::Running {
            bail!("container {} is not running (run `pgm up`)", self.cfg.container);
        }
        Ok(())
    }

    pub fn stop(&self) -> Result<()> {
        if self.state()? == ContainerState::Running {
            run(Command::new("docker").args(["stop", &self.cfg.container]))?;
        }
        Ok(())
    }

    pub fn remove(&self, volume: bool) -> Result<()> {
        if self.state()? != ContainerState::Missing {
            run(Command::new("docker").args(["rm", "-f", &self.cfg.container]))?;
        }
        if volume && !self.cfg.volume.is_empty() {
            let _ = run(Command::new("docker").args(["volume", "rm", &self.cfg.volume]));
        }
        Ok(())
    }

    fn psql_cmd(&self, db: &str) -> Command {
        let mut cmd = Command::new("docker");
        cmd.args(["exec", "-i", &self.cfg.container, "psql", "-X", "-q", "-v", "ON_ERROR_STOP=1"])
            .args(["-U", &self.cfg.user, "-d", db]);
        cmd
    }

    /// Run SQL (possibly several statements, each in its own implicit transaction) and return
    /// unaligned, tab-separated tuples.
    pub fn query(&self, db: &str, sql: &str) -> Result<Vec<Vec<String>>> {
        let mut child = self
            .psql_cmd(db)
            .args(["-A", "-t", "-F", "\t", "-f", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to run docker exec psql")?;
        child.stdin.take().unwrap().write_all(sql.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.split('\t').map(str::to_owned).collect())
            .collect())
    }

    pub fn exec(&self, db: &str, sql: &str) -> Result<()> {
        self.query(db, sql).map(|_| ())
    }

    /// Stream a SQL file into psql.
    pub fn run_file(&self, db: &str, path: &Path) -> Result<()> {
        let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let out = self
            .psql_cmd(db)
            .args(["-f", "-"])
            .stdin(file)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("failed to run docker exec psql")?;
        if !out.status.success() {
            bail!("{}: {}", path.display(), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    pub fn url(&self, db: &str) -> String {
        let c = self.cfg;
        format!("postgres://{}:{}@localhost:{}/{}", c.user, c.password, c.port, db)
    }
}

fn data_mount(image: &str) -> &'static str {
    let major = image
        .rsplit_once(':')
        .and_then(|(_, tag)| tag.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|m| m.parse::<u32>().ok());
    match major {
        Some(m) if m < 18 => "/var/lib/postgresql/data",
        _ => "/var/lib/postgresql",
    }
}
