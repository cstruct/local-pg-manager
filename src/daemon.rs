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
use crate::ops::{Kind, Ops, remote_client};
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
        /// `config::config_id` of the client's pgm.toml. If the daemon doesn't see the same
        /// file at `dir` (the client runs in a container, say), it answers `remote`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config_id: Option<String>,
        /// The client's version of the template, sent after `remote`. The database is
        /// then created from the already built template version with this hash.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
        /// `config::client_id`, which tells remote clients with the same `dir` apart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<String>,
    },
    /// Is `dir` the client's project on this machine? Answers `remote` if not.
    Probe {
        dir: PathBuf,
        config_id: String,
    },
    /// Drop databases for a remote client: `names`, or with `all` those it created
    /// (`all_worktrees`: every pgm-created database), optionally only from `template`.
    Drop {
        dir: PathBuf,
        client: String,
        #[serde(default)]
        names: Vec<String>,
        #[serde(default)]
        all: bool,
        #[serde(default)]
        template: Option<String>,
        #[serde(default)]
        all_worktrees: bool,
    },
    /// List every pgm-managed database, for `status` in a remote client.
    Inventory,
    Ping,
    Stop,
}

/// A pgm-managed database, as `Inventory` reports it.
#[derive(Serialize, Deserialize, Debug)]
pub struct DbInfo {
    pub name: String,
    pub template: String,
    pub hash: String,
    /// template, standby, building or database.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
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
    /// `dir` isn't the client's project on this machine; for `Create`, send the template's
    /// hash.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remote: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<Vec<DbInfo>>,
}

/// Whether a daemon is running whose machine doesn't see this project's directory, so
/// commands have to go through it rather than to Docker.
pub fn is_remote(project: &Project) -> bool {
    let Some(config_id) = crate::config::config_id(&project.dir) else {
        return false;
    };
    let req = Request::Probe {
        dir: project.dir.clone(),
        config_id,
    };
    matches!(
        request(project, &req),
        Ok(Some(Response { remote: true, .. }))
    )
}

/// Send a request and turn an error answer (or no daemon) into an error.
pub fn call(project: &Project, req: &Request) -> Result<Response> {
    match request(project, req)? {
        Some(r) if r.ok => Ok(r),
        Some(r) => bail!(
            "{}",
            r.error
                .unwrap_or_else(|| "the daemon refused the request".into())
        ),
        None => bail!("the daemon stopped"),
    }
}

pub fn socket_path(project: &Project) -> PathBuf {
    crate::config::runtime_dir().join(format!("pgm-{}.sock", project.config.container))
}

pub fn log_path(project: &Project) -> PathBuf {
    project.log_path()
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
    if crate::config::runtime_dir_env().is_some() {
        // Let job containers that run as another user connect; the runtime directory's own
        // permissions decide who can reach the socket.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))
            .with_context(|| format!("setting permissions on {}", path.display()))?;
    }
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
            config_id,
            hash,
            client,
        } => match create(
            project, conn, &dir, &template, name, replace, config_id, hash, client,
        ) {
            Ok(None) => Response {
                remote: true,
                ..Default::default()
            },
            Ok(Some(name)) => {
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
        Request::Probe { dir, config_id } => Response {
            ok: true,
            remote: crate::config::config_id(&dir).as_ref() != Some(&config_id),
            ..Default::default()
        },
        Request::Drop {
            dir,
            client,
            names,
            all,
            template,
            all_worktrees,
        } => {
            let me = format!("{client}:{}", dir.display());
            let ops = Ops::with_conn(project, conn.clone());
            let names = if all {
                ops.inventory().map(|inv| {
                    inv.into_iter()
                        .filter(|d| match &d.kind {
                            Kind::Database { owner } => {
                                all_worktrees
                                    || owner.as_deref().and_then(remote_client) == Some(&me)
                            }
                            _ => false,
                        })
                        .filter(|d| template.as_ref().is_none_or(|t| &d.template == t))
                        .map(|d| d.name)
                        .collect()
                })
            } else {
                Ok(names)
            };
            match names.and_then(|names| ops.drop(&names).map(|_| names)) {
                Ok(dropped) => {
                    let _ = wake.send(());
                    log(format!("dropped {dropped:?} for {me}"));
                    Response {
                        ok: true,
                        dropped,
                        ..Default::default()
                    }
                }
                Err(e) => Response {
                    error: Some(format!("{e:#}")),
                    ..Default::default()
                },
            }
        }
        Request::Inventory => match Ops::with_conn(project, conn.clone()).inventory() {
            Ok(inv) => Response {
                ok: true,
                inventory: Some(
                    inv.into_iter()
                        .map(|d| {
                            let (kind, owner) = match d.kind {
                                Kind::Template => ("template", None),
                                Kind::Standby => ("standby", None),
                                Kind::Building { .. } => ("building", None),
                                Kind::Database { owner } => ("database", owner),
                            };
                            DbInfo {
                                name: d.name,
                                template: d.template,
                                hash: d.hash,
                                kind: kind.into(),
                                owner,
                            }
                        })
                        .collect(),
                ),
                ..Default::default()
            },
            Err(e) => Response {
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

/// Returns None when the client has to send its template hash first.
#[allow(clippy::too_many_arguments)]
fn create(
    daemon: &Project,
    conn: &Conn,
    dir: &Path,
    template: &str,
    name: Option<String>,
    replace: bool,
    config_id: Option<String>,
    hash: Option<String>,
    client: Option<String>,
) -> Result<Option<String>> {
    let started = Instant::now();
    let local = Project::load(dir);
    // Serve from the client's directory when it is the one here, or holds the version the
    // client asked for.
    let use_local = match (&hash, &config_id) {
        (Some(h), _) => local.as_ref().is_ok_and(|p| {
            p.config.container == daemon.config.container
                && p.template(template)
                    .and_then(|t| p.seed_hash(t))
                    .is_ok_and(|mine| &mine == h)
        }),
        (None, Some(id)) => {
            if crate::config::config_id(dir).as_ref() != Some(id) {
                return Ok(None);
            }
            true
        }
        // Clients from before config_id.
        (None, None) => true,
    };
    let name = if use_local {
        let project = local?;
        if project.config.container != daemon.config.container {
            bail!(
                "{} uses container {}, not {}",
                dir.display(),
                project.config.container,
                daemon.config.container
            );
        }
        Ops::with_conn(&project, conn.clone()).create(template, name, replace, false)?
    } else {
        let hash = hash.unwrap_or_default();
        Ops::with_conn(daemon, conn.clone()).create_remote(
            template,
            &hash,
            name,
            replace,
            &format!(
                "{}:{}",
                client.as_deref().unwrap_or("unknown"),
                dir.display()
            ),
        )?
    };
    log(format!(
        "created {name} for {}{} in {:?}",
        dir.display(),
        if use_local { "" } else { " (remote)" },
        started.elapsed()
    ));
    Ok(Some(name))
}

/// How long databases created for remote clients live: `PGM_REMOTE_TTL`, a number with an
/// optional s/m/h/d unit (default: 12h).
fn remote_ttl() -> Duration {
    const DEFAULT: Duration = Duration::from_secs(12 * 3600);
    let Ok(v) = std::env::var("PGM_REMOTE_TTL") else {
        return DEFAULT;
    };
    match parse_duration(&v) {
        Some(d) => d,
        None => {
            log(format!(
                "ignoring PGM_REMOTE_TTL={v}: use e.g. 90m, 12h or 2d"
            ));
            DEFAULT
        }
    }
}

fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().ok()?;
    let secs = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    Some(Duration::from_secs(n * secs))
}

fn reconcile_loop(project: Project, wakeups: Receiver<()>) {
    let conn = new_conn();
    // Template versions whose build failed; not retried until the seed files change.
    let mut failed: BTreeSet<(PathBuf, String, String)> = BTreeSet::new();
    let mut last_gc: Option<Instant> = None;
    let ttl = remote_ttl();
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
                if let Err(e) = ops.expire_remote(ttl) {
                    log(format!("expire: {e:#}"));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("90m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("12h"), Some(Duration::from_secs(43200)));
        assert_eq!(parse_duration("2d"), Some(Duration::from_secs(172800)));
        assert_eq!(parse_duration("h"), None);
        assert_eq!(parse_duration("1w"), None);
    }
}
