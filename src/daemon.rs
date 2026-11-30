//! Background daemon: one per container, shared by every worktree using it.
//!
//! - Serves `create` over a unix socket. Claiming a standby takes a few milliseconds because
//!   the daemon talks to Postgres over a native connection.
//! - Reconciles continuously, about every 2 seconds and right after each claim. It builds template
//!   versions for every registered worktree's current seed files, so a seed edit is picked up
//!   before you call `create`. It keeps each version's standby pool at the largest `standby`
//!   any worktree asks for, and runs `gc` every minute.

use crate::config::Project;
use crate::docker::{Conn, ContainerState, new_conn};
use crate::ops::Ops;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const RECONCILE_EVERY: Duration = Duration::from_secs(2);
const GC_EVERY: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Create {
        dir: PathBuf,
        template: String,
        name: Option<String>,
        #[serde(default)]
        replace: bool,
    },
    Ping,
    Stop,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

pub fn socket_path(project: &Project) -> PathBuf {
    std::env::temp_dir().join(format!("pgm-{}.sock", project.config.container))
}

pub fn log_path(project: &Project) -> PathBuf {
    std::env::temp_dir().join(format!("pgm-{}.log", project.config.container))
}

/// Send a request to the daemon. Returns None if no daemon is listening.
pub fn request(project: &Project, req: &Request) -> Result<Option<Response>> {
    let Ok(mut stream) = UnixStream::connect(socket_path(project)) else {
        return Ok(None);
    };
    serde_json::to_writer(&mut stream, req)?;
    stream.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .context("reading daemon response")?;
    if line.is_empty() {
        bail!("daemon closed the connection without answering");
    }
    Ok(Some(
        serde_json::from_str(&line).context("parsing daemon response")?,
    ))
}

pub fn running_pid(project: &Project) -> Option<u32> {
    request(project, &Request::Ping)
        .ok()
        .flatten()
        .and_then(|r| r.pid)
}

/// Start the daemon as a detached process and wait until it answers.
pub fn start_detached(project: &Project) -> Result<u32> {
    if let Some(pid) = running_pid(project) {
        return Ok(pid);
    }
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(log_path(project))?;
    use std::os::unix::process::CommandExt;
    Command::new(std::env::current_exe()?)
        .args(["daemon", "run"])
        .current_dir(&project.dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Own process group, so closing the terminal doesn't take the daemon down.
        .process_group(0)
        .spawn()
        .context("starting daemon")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(pid) = running_pid(project) {
            return Ok(pid);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("daemon did not start; see {}", log_path(project).display())
}

pub fn stop(project: &Project) -> Result<bool> {
    let Some(pid) = running_pid(project) else {
        return Ok(false);
    };
    request(project, &Request::Stop)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && running_pid(project) == Some(pid) {
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(true)
}

fn log(msg: impl std::fmt::Display) {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    eprintln!("[{t}] {msg}");
}

/// Run the daemon in the foreground.
pub fn run(project: Project) -> Result<()> {
    let path = socket_path(&project);
    if running_pid(&project).is_some() {
        bail!(
            "a daemon is already running for container {}",
            project.config.container
        );
    }
    let _ = std::fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    log(format!(
        "pgm daemon {} listening on {}",
        std::process::id(),
        path.display()
    ));

    // One native connection shared by all request threads; each statement takes ~1ms, so
    // serializing on it is cheaper than authenticating a new connection per request.
    let conn = new_conn();
    let (wake, wakeups) = channel();
    {
        let project = project.clone();
        std::thread::spawn(move || reconcile_loop(project, wakeups));
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let (project, wake, path, conn) =
            (project.clone(), wake.clone(), path.clone(), conn.clone());
        std::thread::spawn(move || {
            if let Err(e) = handle(stream, &project, &wake, &path, &conn) {
                log(format!("request failed: {e:#}"));
            }
        });
    }
    Ok(())
}

fn handle(
    stream: UnixStream,
    project: &Project,
    wake: &Sender<()>,
    path: &Path,
    conn: &Conn,
) -> Result<()> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let req: Request = serde_json::from_str(&line)?;
    let mut stop = false;
    let resp = match req {
        Request::Ping => Response {
            ok: true,
            pid: Some(std::process::id()),
            ..Default::default()
        },
        Request::Stop => {
            stop = true;
            Response {
                ok: true,
                ..Default::default()
            }
        }
        Request::Create {
            dir,
            template,
            name,
            replace,
        } => match create(project, conn, &dir, &template, name, replace) {
            Ok(name) => {
                let _ = wake.send(());
                Response {
                    ok: true,
                    name: Some(name),
                    ..Default::default()
                }
            }
            Err(e) => Response {
                ok: false,
                error: Some(format!("{e:#}")),
                ..Default::default()
            },
        },
    };
    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    (&stream).write_all(&out)?;
    if stop {
        log("stopping");
        let _ = std::fs::remove_file(path);
        std::process::exit(0);
    }
    Ok(())
}

fn create(
    daemon: &Project,
    conn: &Conn,
    dir: &Path,
    template: &str,
    name: Option<String>,
    replace: bool,
) -> Result<String> {
    let project = Project::load(dir)?;
    if project.config.container != daemon.config.container {
        bail!(
            "{} uses container {}, not {}",
            dir.display(),
            project.config.container,
            daemon.config.container
        );
    }
    let started = Instant::now();
    let name = Ops::with_conn(&project, conn.clone()).create(template, name, replace, false)?;
    log(format!(
        "created {name} for {} in {:?}",
        dir.display(),
        started.elapsed()
    ));
    Ok(name)
}

fn reconcile_loop(project: Project, wakeups: Receiver<()>) {
    let conn = new_conn();
    // Template versions whose build failed; not retried until the seed files change.
    let mut failed: BTreeSet<(PathBuf, String, String)> = BTreeSet::new();
    let mut last_gc: Option<Instant> = None;
    loop {
        let ops = Ops::with_conn(&project, conn.clone());
        if matches!(ops.pg.state(), Ok(ContainerState::Running)) {
            if let Err(e) = reconcile(&project, &conn, &mut failed) {
                log(format!("reconcile: {e:#}"));
            }
            if last_gc.is_none_or(|t| t.elapsed() > GC_EVERY) {
                last_gc = Some(Instant::now());
                if let Err(e) = ops.gc(false) {
                    log(format!("gc: {e:#}"));
                }
            }
        }
        // Sleep until woken by a claim, then drain any queued wakeups.
        let _ = wakeups.recv_timeout(RECONCILE_EVERY);
        while wakeups.try_recv().is_ok() {}
    }
}

fn reconcile(
    daemon: &Project,
    conn: &Conn,
    failed: &mut BTreeSet<(PathBuf, String, String)>,
) -> Result<()> {
    let ops = Ops::with_conn(daemon, conn.clone());
    ops.register()?;
    let mut want: BTreeMap<(String, String), u32> = BTreeMap::new();
    for dir in ops.projects()? {
        let Ok(project) = Project::load(Path::new(&dir)) else {
            continue;
        };
        if project.config.container != daemon.config.container {
            continue;
        }
        let pops = Ops::with_conn(&project, conn.clone());
        for (tpl, tcfg) in &project.config.templates {
            let Ok(hash) = project.seed_hash(tcfg) else {
                continue;
            };
            let key = (project.dir.clone(), tpl.clone(), hash.clone());
            if failed.contains(&key) {
                continue;
            }
            match pops.ensure_template(tpl) {
                Ok(_) => {
                    let w = want.entry((tpl.clone(), hash)).or_default();
                    *w = (*w).max(tcfg.standby);
                }
                Err(e) => {
                    log(format!("{dir}: template {tpl}: {e:#}"));
                    failed.insert(key);
                }
            }
        }
    }
    for ((tpl, hash), n) in want {
        ops.fill_version(&tpl, &hash, n)?;
    }
    Ok(())
}
