//! Thin wrapper around the `docker` CLI and `psql` running inside the container.

use crate::config::{Config, ImageSource, Project};
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Pg<'a> {
    pub cfg: &'a Config,
    project: &'a Project,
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
    pub fn new(project: &'a Project) -> Self {
        Pg { cfg: &project.config, project }
    }

    pub fn state(&self) -> Result<ContainerState> {
        let out = Command::new("docker")
            .args(["container", "inspect", "-f", "{{.State.Running}}", &self.cfg.container])
            .output()
            .context("failed to run docker (is it installed?)")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.to_lowercase().contains("no such") {
                return Ok(ContainerState::Missing);
            }
            bail!("docker inspect failed: {}", err.trim());
        }
        Ok(match String::from_utf8_lossy(&out.stdout).trim() {
            "true" => ContainerState::Running,
            _ => ContainerState::Stopped,
        })
    }

    /// Resolve the configured image to a local image ID, pulling or building it as needed.
    fn resolve_image(&self) -> Result<String> {
        match self.project.image_source() {
            ImageSource::Image(image) => {
                let inspect = || run(Command::new("docker").args(["image", "inspect", "-f", "{{.Id}}", &image]));
                if let Ok(id) = inspect() {
                    return Ok(id.trim().to_owned());
                }
                eprintln!("pulling {image}");
                run(Command::new("docker").args(["pull", "-q", &image]))?;
                Ok(inspect()?.trim().to_owned())
            }
            ImageSource::Dockerfile { dockerfile, context } => {
                let tag = format!("{}:latest", self.cfg.container.to_lowercase());
                eprintln!("building image {tag} from {}", dockerfile.display());
                let mut cmd = Command::new("docker");
                cmd.args(["build", "-t", &tag]);
                // BuildKit attestations embed a timestamp, giving every build a new image ID
                // even when fully cached, which would recreate the container on every `up`.
                let buildx = Command::new("docker")
                    .args(["buildx", "version"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if buildx {
                    cmd.args(["--provenance=false", "--sbom=false"]);
                }
                // Progress goes to our stderr; stdout stays clean for scripting.
                let status = cmd
                    .arg("-f")
                    .arg(&dockerfile)
                    .arg(&context)
                    .stdout(std::io::stderr())
                    .status()
                    .context("failed to run docker build")?;
                if !status.success() {
                    bail!("docker build failed for {}", dockerfile.display());
                }
                Ok(run(Command::new("docker").args(["image", "inspect", "-f", "{{.Id}}", &tag]))?.trim().to_owned())
            }
        }
    }

    /// Where the image keeps its data: its declared postgres VOLUME. postgres:18+ declares
    /// /var/lib/postgresql, older versions /var/lib/postgresql/data.
    fn data_mount(&self, image_id: &str) -> Result<String> {
        let vols = run(Command::new("docker").args([
            "image",
            "inspect",
            "-f",
            "{{range $k, $v := .Config.Volumes}}{{$k}}\n{{end}}",
            image_id,
        ]))?;
        Ok(vols
            .lines()
            .find(|v| v.starts_with("/var/lib/postgresql"))
            .unwrap_or("/var/lib/postgresql/data")
            .to_owned())
    }

    fn create_container(&self, image_id: &str) -> Result<()> {
        let c = self.cfg;
        eprintln!("creating container {} ({}) on port {}", c.container, self.project.image_source(), c.port);
        let mut cmd = Command::new("docker");
        cmd.args(["run", "-d", "--name", &c.container])
            .args(["-p", &format!("{}:5432", c.port)])
            .args(["-e", &format!("POSTGRES_USER={}", c.user)])
            .args(["-e", &format!("POSTGRES_PASSWORD={}", c.password)])
            .args(["--label", "pgm=1"]);
        if !c.volume.is_empty() {
            cmd.args(["-v", &format!("{}:{}", c.volume, self.data_mount(image_id)?)]);
        }
        cmd.arg(image_id);
        run(&mut cmd)?;
        Ok(())
    }

    /// Start the container, (re)creating it if it's missing or runs a different image than
    /// configured. The data volume survives recreation.
    pub fn ensure_running(&self) -> Result<()> {
        let c = self.cfg;
        let image_id = self.resolve_image()?;
        let state = self.state()?;
        if state != ContainerState::Missing {
            let current = run(Command::new("docker").args(["container", "inspect", "-f", "{{.Image}}", &c.container]))?;
            if current.trim() != image_id {
                eprintln!("image changed; recreating container {} (data volume is kept)", c.container);
                run(Command::new("docker").args(["rm", "-f", &c.container]))?;
                self.create_container(&image_id)?;
                return self.wait_ready();
            }
        }
        match state {
            ContainerState::Running => {}
            ContainerState::Stopped => {
                eprintln!("starting container {}", c.container);
                run(Command::new("docker").args(["start", &c.container]))?;
            }
            ContainerState::Missing => self.create_container(&image_id)?,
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
            if Instant::now() > deadline || self.state()? != ContainerState::Running {
                let logs = Command::new("docker")
                    .args(["logs", "--tail", "20", &self.cfg.container])
                    .output()
                    .map(|o| format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
                    .unwrap_or_default();
                bail!("postgres in container {} did not become ready:\n{}", self.cfg.container, logs.trim());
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
