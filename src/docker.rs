//! Thin wrapper around the `docker` CLI and Postgres.
//!
//! Statements against the `postgres` database go over a native connection to the published
//! port (about a millisecond each). If that can't be established, and for other databases and
//! seed files, `psql` runs inside the container via `docker exec`.

use crate::config::{Config, ImageSource, Project};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub enum Native {
    Untried,
    Connected(Box<postgres::Client>),
    Failed(Instant),
}

/// A lazily opened native connection, shareable between `Pg` instances of the same container.
pub type Conn = Arc<Mutex<Native>>;

pub fn new_conn() -> Conn {
    Arc::new(Mutex::new(Native::Untried))
}

pub struct Pg<'a> {
    pub cfg: &'a Config,
    project: &'a Project,
    conn: Conn,
}

#[derive(Debug, PartialEq)]
pub enum ContainerState {
    Missing,
    Stopped,
    Running,
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to run {cmd:?} (is docker installed?)"))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl<'a> Pg<'a> {
    pub fn new(project: &'a Project) -> Self {
        Self::with_conn(project, new_conn())
    }

    pub fn with_conn(project: &'a Project, conn: Conn) -> Self {
        Pg {
            cfg: &project.config,
            project,
            conn,
        }
    }

    /// Run `sql` natively if possible. Statements are separated by `;\n` and run one at a
    /// time, since e.g. CREATE DATABASE can't share a simple-query string with others.
    /// Returns None when no native connection is available.
    fn native_query(&self, sql: &str) -> Option<Result<Vec<Vec<String>>>> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let retry = match &*guard {
            Native::Untried => true,
            Native::Connected(c) => c.is_closed(),
            Native::Failed(at) => at.elapsed() > Duration::from_secs(30),
        };
        if retry {
            let c = self.cfg;
            let quote = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
            let params = format!(
                "host=127.0.0.1 port={} user={} password={} dbname=postgres connect_timeout=2 application_name=pgm",
                c.port,
                quote(&c.user),
                quote(&c.password)
            );
            *guard = match postgres::Client::connect(&params, postgres::NoTls) {
                Ok(client) => Native::Connected(Box::new(client)),
                Err(_) => Native::Failed(Instant::now()),
            };
        }
        let Native::Connected(client) = &mut *guard else {
            return None;
        };
        let mut rows = vec![];
        for stmt in sql.split(";\n").map(str::trim).filter(|s| !s.is_empty()) {
            match client.simple_query(stmt) {
                Ok(msgs) => rows.extend(msgs.into_iter().filter_map(|m| {
                    match m {
                        postgres::SimpleQueryMessage::Row(r) => Some(
                            (0..r.len())
                                .map(|i| r.get(i).unwrap_or("").to_owned())
                                .collect(),
                        ),
                        _ => None,
                    }
                })),
                Err(e) => {
                    let msg = match e.as_db_error() {
                        Some(db) => format!("ERROR:  {}", db.message()),
                        None => e.to_string(),
                    };
                    return Some(Err(anyhow::anyhow!(msg)));
                }
            }
        }
        Some(Ok(rows))
    }

    pub fn state(&self) -> Result<ContainerState> {
        let out = Command::new("docker")
            .args([
                "container",
                "inspect",
                "-f",
                "{{.State.Running}}",
                &self.cfg.container,
            ])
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
                let inspect = || {
                    run(Command::new("docker").args(["image", "inspect", "-f", "{{.Id}}", &image]))
                };
                if let Ok(id) = inspect() {
                    return Ok(id.trim().to_owned());
                }
                eprintln!("pulling {image}");
                run(Command::new("docker").args(["pull", "-q", &image]))?;
                Ok(inspect()?.trim().to_owned())
            }
            ImageSource::Dockerfile {
                dockerfile,
                context,
            } => {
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
                Ok(
                    run(Command::new("docker").args(["image", "inspect", "-f", "{{.Id}}", &tag]))?
                        .trim()
                        .to_owned(),
                )
            }
        }
    }

    /// Where the image keeps its data: its declared postgres VOLUME. postgres:18+ declares
    /// /var/lib/postgresql, older versions /var/lib/postgresql/data.
    /// Images without a matching VOLUME (e.g. timescaledb-ha) get PGDATA's parent mounted,
    /// which exists in the image with the right owner, unlike a not-yet-created PGDATA.
    fn data_mount(&self, image_id: &str) -> Result<String> {
        let out = run(Command::new("docker").args([
            "image",
            "inspect",
            "-f",
            "{{range $k, $v := .Config.Volumes}}VOLUME {{$k}}\n{{end}}{{range .Config.Env}}{{.}}\n{{end}}",
            image_id,
        ]))?;
        let pgdata = out
            .lines()
            .find_map(|l| l.strip_prefix("PGDATA="))
            .unwrap_or("/var/lib/postgresql/data");
        let volume = out
            .lines()
            .filter_map(|l| l.strip_prefix("VOLUME "))
            .find(|v| pgdata == *v || pgdata.starts_with(&format!("{}/", v.trim_end_matches('/'))));
        Ok(match volume {
            Some(v) => v.to_owned(),
            None => Path::new(pgdata)
                .parent()
                .unwrap_or(Path::new(pgdata))
                .to_string_lossy()
                .into_owned(),
        })
    }

    /// Fingerprint of everything `docker run` is given besides the image; a change means the
    /// container has to be recreated.
    fn run_config_label(&self) -> String {
        let c = self.cfg;
        let mut h = Sha256::new();
        for part in [
            c.port.to_string(),
            c.user.clone(),
            c.password.clone(),
            c.volume.clone(),
        ]
        .into_iter()
        .chain(c.command.iter().cloned())
        .chain(c.env.iter().map(|(k, v)| format!("{k}={v}")))
        // Only when set, so containers created without it keep their fingerprint.
        .chain(
            self.project
                .pg_socket_dir()
                .map(|d| format!("socket={}", d.display())),
        ) {
            h.update(part.as_bytes());
            h.update([0]);
        }
        h.finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn create_container(&self, image_id: &str) -> Result<()> {
        let c = self.cfg;
        eprintln!(
            "creating container {} ({}) on port {}",
            c.container,
            self.project.image_source(),
            c.port
        );
        let mut cmd = Command::new("docker");
        cmd.args(["run", "-d", "--name", &c.container])
            .args(["-p", &format!("{}:5432", c.port)])
            .args(["-e", &format!("POSTGRES_USER={}", c.user)])
            .args(["-e", &format!("POSTGRES_PASSWORD={}", c.password)])
            .args(["--label", "pgm=1"])
            .args([
                "--label",
                &format!("pgm.config={}", self.run_config_label()),
            ]);
        for (k, v) in &c.env {
            cmd.args(["-e", &format!("{k}={v}")]);
        }
        if let Some(dir) = self.project.pg_socket_dir() {
            // Create it as the invoking user rather than letting docker create it as root;
            // the image's entrypoint makes it world-writable for postgres.
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            cmd.args(["-v", &format!("{}:/var/run/postgresql", dir.display())]);
        }
        if !c.volume.is_empty() {
            cmd.args([
                "-v",
                &format!("{}:{}", c.volume, self.data_mount(image_id)?),
            ]);
        }
        cmd.arg(image_id).args(&c.command);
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
            let current = run(Command::new("docker").args([
                "container",
                "inspect",
                "-f",
                "{{.Image}} {{index .Config.Labels \"pgm.config\"}}",
                &c.container,
            ]))?;
            let (image, label) = current
                .trim()
                .split_once(' ')
                .unwrap_or((current.trim(), ""));
            let reason = if image != image_id {
                Some("image changed")
            } else if label != self.run_config_label() {
                Some("container settings changed")
            } else {
                None
            };
            if let Some(reason) = reason {
                eprintln!(
                    "{reason}; recreating container {} (data volume is kept)",
                    c.container
                );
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
                .args([
                    "exec",
                    &self.cfg.container,
                    "pg_isready",
                    "-q",
                    "-h",
                    "127.0.0.1",
                    "-U",
                    &self.cfg.user,
                ])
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
                    .map(|o| {
                        format!(
                            "{}{}",
                            String::from_utf8_lossy(&o.stdout),
                            String::from_utf8_lossy(&o.stderr)
                        )
                    })
                    .unwrap_or_default();
                bail!(
                    "postgres in container {} did not become ready:\n{}",
                    self.cfg.container,
                    logs.trim()
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn require_running(&self) -> Result<()> {
        if self.state()? != ContainerState::Running {
            bail!(
                "container {} is not running (run `pgm up`)",
                self.cfg.container
            );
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
        cmd.args([
            "exec",
            "-i",
            &self.cfg.container,
            "psql",
            "-X",
            "-q",
            "-v",
            "ON_ERROR_STOP=1",
        ])
        .args(["-U", &self.cfg.user, "-d", db]);
        cmd
    }

    /// Run SQL (possibly several statements, each in its own implicit transaction) and return
    /// unaligned, tab-separated tuples.
    pub fn query(&self, db: &str, sql: &str) -> Result<Vec<Vec<String>>> {
        if db == "postgres"
            && let Some(res) = self.native_query(sql)
        {
            return res;
        }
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
        let file =
            std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let out = self
            .psql_cmd(db)
            .args(["-f", "-"])
            .stdin(file)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("failed to run docker exec psql")?;
        if !out.status.success() {
            bail!(
                "{}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Connection URL for `db`. When the container's unix socket is published under
    /// `PGM_RUNTIME_DIR` and reachable here, the URL goes through it, so it also works inside
    /// containers that mount that directory at the same path.
    pub fn url(&self, db: &str) -> String {
        let c = self.cfg;
        if let Some(dir) = self.project.pg_socket_dir()
            && dir.join(".s.PGSQL.5432").exists()
        {
            return format!(
                "postgres://{}:{}@/{}?host={}&port=5432",
                c.user,
                c.password,
                db,
                url_escape(&dir.to_string_lossy())
            );
        }
        format!(
            "postgres://{}:{}@localhost:{}/{}?sslmode=disable",
            c.user, c.password, c.port, db
        )
    }
}

/// Percent-encode everything but unreserved characters and `/`.
fn url_escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
