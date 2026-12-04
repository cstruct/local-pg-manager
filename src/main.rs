mod config;
mod daemon;
mod docker;
mod ops;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use config::{CONFIG_FILE, Config, Project, TemplateConfig, validate_name};
use docker::ContainerState;
use ops::Ops;
use std::path::PathBuf;

/// Manage local Postgres databases in Docker, created instantly from seeded templates.
#[derive(Parser)]
#[command(name = "pgm", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a default pgm.toml in the current directory.
    Init,
    /// Start the container, build missing/stale templates and fill standby pools.
    Up {
        /// Don't start the background daemon.
        #[arg(long)]
        no_daemon: bool,
    },
    /// Stop the daemon and the container.
    Down {
        /// Also remove the container and its data volume.
        #[arg(long)]
        purge: bool,
    },
    /// Build missing or stale templates and top up all standby pools.
    Sync,
    /// Show container, templates, standby pools and this worktree's databases.
    #[command(alias = "ls")]
    Status {
        /// List databases of every worktree using the container.
        #[arg(long, short = 'A')]
        all_worktrees: bool,
    },
    /// Create a database from a template (uses a standby if available) and print its URL.
    Create {
        template: String,
        /// Database name (default: <template>_<random>).
        name: Option<String>,
        /// What to print on stdout.
        #[arg(long, short, value_enum, default_value_t = Output::Url)]
        output: Output,
        /// Don't refill the standby pool in the background afterwards.
        #[arg(long)]
        no_refill: bool,
        /// Drop an existing pgm-created database of the same name first.
        #[arg(long)]
        replace: bool,
    },
    /// Drop databases created with `pgm create`.
    Drop {
        names: Vec<String>,
        /// Drop every database this worktree created (optionally only those from --template).
        #[arg(long, conflicts_with = "names")]
        all: bool,
        #[arg(long, requires = "all")]
        template: Option<String>,
        /// With --all: include databases created by other worktrees.
        #[arg(long, short = 'A', requires = "all")]
        all_worktrees: bool,
    },
    /// Drop template versions and standbys that no worktree uses any more.
    Gc {
        /// Also drop databases created by worktrees that no longer exist.
        #[arg(long)]
        orphans: bool,
    },
    /// Print the connection URL of a database.
    Url { name: String },
    /// Open psql against a database inside the container.
    Psql { name: Option<String> },
    /// Top up standby pools (all templates, or the one given).
    Fill { template: Option<String> },
    /// Manage the background daemon that keeps pools filled and serves `create` instantly.
    #[command(subcommand)]
    Daemon(DaemonCmd),
    /// Manage templates.
    #[command(subcommand, alias = "t")]
    Template(TemplateCmd),
}

#[derive(Subcommand)]
enum TemplateCmd {
    /// Add a template built from one or more SQL seed files (applied in order).
    Add {
        name: String,
        #[arg(required = true)]
        seeds: Vec<PathBuf>,
        /// Number of databases to keep pre-created on standby.
        #[arg(long, short = 'n', default_value_t = 0)]
        standby: u32,
    },
    /// Set how many databases to keep on standby for a template.
    Standby { name: String, count: u32 },
    /// Rebuild templates from their seed files (all, or those given). Replaces standbys.
    Rebuild { names: Vec<String> },
    /// Remove a template from pgm.toml and drop its versions that no other worktree uses.
    /// Databases created from it are kept.
    Rm { name: String },
    /// List templates.
    #[command(alias = "ls")]
    List,
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// Start the daemon in the background (`pgm up` does this for you).
    Start,
    /// Stop the daemon.
    Stop,
    /// Show whether the daemon is running.
    Status,
    /// Run the daemon in the foreground.
    Run,
}

#[derive(Clone, Copy, ValueEnum)]
enum Output {
    Url,
    Name,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    config::check_env()?;
    if let Cmd::Init = cli.cmd {
        let path = std::env::current_dir()?.join(CONFIG_FILE);
        if path.exists() {
            bail!("{} already exists", path.display());
        }
        let mut config = Config::default();
        config.image = Some(config::DEFAULT_IMAGE.into());
        let p = Project {
            dir: std::env::current_dir()?,
            config,
        };
        p.save()?;
        eprintln!("wrote {}", path.display());
        return Ok(());
    }

    let mut project = Project::discover()?;

    // Commands that edit the config first, then act on the (possibly running) container.
    if let Cmd::Template(TemplateCmd::Add {
        name,
        seeds,
        standby,
    }) = &cli.cmd
    {
        validate_name(name)?;
        if project.config.templates.contains_key(name) {
            bail!("template {name} already exists");
        }
        let cwd = std::env::current_dir()?;
        let seeds = seeds
            .iter()
            .map(|s| {
                let abs = std::path::absolute(cwd.join(s))?;
                if !abs.is_file() {
                    bail!("seed file {} not found", abs.display());
                }
                Ok(abs
                    .strip_prefix(&project.dir)
                    .map(PathBuf::from)
                    .unwrap_or(abs))
            })
            .collect::<Result<Vec<_>>>()?;
        project.config.templates.insert(
            name.clone(),
            TemplateConfig {
                seeds,
                standby: *standby,
                build: None,
                inputs: vec![],
            },
        );
        project.save()?;
        eprintln!("added template {name} to {CONFIG_FILE}");
        let ops = Ops::new(&project);
        if ops.pg.state()? == ContainerState::Running {
            if let Err(e) = ops.register().and_then(|_| ops.ensure_template(name)) {
                let mut project = Project::load(&project.dir)?;
                project.config.templates.remove(name);
                project.save()?;
                return Err(e.context(format!("template {name} not added")));
            }
            ops.fill(name)?;
        } else {
            eprintln!("container not running; template will be built on `pgm up`");
        }
        return Ok(());
    }
    if let Cmd::Template(TemplateCmd::Standby { name, count }) = &cli.cmd {
        project
            .config
            .templates
            .get_mut(name)
            .ok_or_else(|| anyhow::anyhow!("unknown template {name}"))?
            .standby = *count;
        project.save()?;
        let ops = Ops::new(&project);
        if ops.pg.state()? == ContainerState::Running {
            ops.fill(name)?;
        }
        return Ok(());
    }
    if let Cmd::Template(TemplateCmd::Rm { name }) = &cli.cmd {
        if project.config.templates.remove(name).is_none() {
            bail!("unknown template {name}");
        }
        project.save()?;
        eprintln!("removed template {name} from {CONFIG_FILE}");
        let ops = Ops::new(&project);
        if ops.pg.state()? == ContainerState::Running {
            ops.gc(false)?;
        }
        return Ok(());
    }

    let ops = Ops::new(&project);
    match cli.cmd {
        Cmd::Init
        | Cmd::Template(
            TemplateCmd::Add { .. } | TemplateCmd::Standby { .. } | TemplateCmd::Rm { .. },
        ) => {
            unreachable!()
        }
        Cmd::Up { no_daemon } => {
            ops.pg.ensure_running()?;
            ops.sync()?;
            if !no_daemon {
                let pid = daemon::start_detached(&project)?;
                eprintln!("daemon running (pid {pid})");
            }
            eprintln!("postgres ready at {}", ops.pg.url(""));
        }
        Cmd::Daemon(cmd) => match cmd {
            DaemonCmd::Start => {
                ops.pg.require_running()?;
                let pid = daemon::start_detached(&project)?;
                eprintln!(
                    "daemon running (pid {pid}), log: {}",
                    daemon::log_path(&project).display()
                );
            }
            DaemonCmd::Stop => {
                if daemon::stop(&project)? {
                    eprintln!("daemon stopped");
                } else {
                    eprintln!("daemon not running");
                }
            }
            DaemonCmd::Status => match daemon::running_pid(&project) {
                Some(pid) => println!(
                    "running (pid {pid}), log: {}",
                    daemon::log_path(&project).display()
                ),
                None => {
                    println!("not running");
                    std::process::exit(1);
                }
            },
            DaemonCmd::Run => daemon::run(project.clone())?,
        },
        Cmd::Down { purge } => {
            if daemon::stop(&project)? {
                eprintln!("daemon stopped");
            }
            if purge {
                ops.pg.remove(true)?;
                eprintln!("removed container and volume");
            } else {
                ops.pg.stop()?;
                eprintln!("stopped");
            }
        }
        Cmd::Sync => {
            ops.pg.require_running()?;
            ops.sync()?;
        }
        Cmd::Status { all_worktrees } if daemon::is_remote(&project) => {
            remote_status(&ops, all_worktrees)?
        }
        Cmd::Status { all_worktrees } => status(&ops, all_worktrees)?,
        Cmd::Create {
            template,
            name,
            output,
            no_refill,
            replace,
        } => {
            let mut req = daemon::Request::Create {
                dir: project.dir.clone(),
                template: template.clone(),
                name: name.clone(),
                replace,
                config_id: config::config_id(&project.dir),
                hash: None,
                client: None,
            };
            let mut resp = daemon::request(&project, &req)?;
            // The daemon can't see this project (we're in a container, say): identify the
            // template version by hash instead.
            if let Some(daemon::Response { remote: true, .. }) = resp {
                if let daemon::Request::Create { hash, client, .. } = &mut req {
                    *hash = Some(ops.hash(&template)?);
                    *client = Some(config::client_id());
                }
                resp = daemon::request(&project, &req)?;
            }
            let name = match resp {
                Some(daemon::Response {
                    ok: true,
                    name: Some(name),
                    ..
                }) => name,
                Some(resp) => bail!(
                    "{}",
                    resp.error
                        .unwrap_or_else(|| "daemon returned no database".into())
                ),
                None => {
                    ops.pg.require_running()?;
                    ops.create(&template, name, replace, !no_refill)?
                }
            };
            match output {
                Output::Url => println!("{}", ops.pg.url(&name)),
                Output::Name => println!("{name}"),
            }
        }
        Cmd::Drop {
            names,
            all,
            template,
            all_worktrees,
        } => {
            if !all && names.is_empty() {
                bail!("give database names or --all");
            }
            if daemon::is_remote(&project) {
                let resp = daemon::call(
                    &project,
                    &daemon::Request::Drop {
                        dir: project.dir.clone(),
                        client: config::client_id(),
                        names,
                        all,
                        template,
                        all_worktrees,
                    },
                )?;
                for name in resp.dropped {
                    eprintln!("dropped {name}");
                }
                return Ok(());
            }
            ops.pg.require_running()?;
            let names = if all {
                ops.databases(all_worktrees)?
                    .into_iter()
                    .filter(|d| template.as_ref().is_none_or(|t| &d.template == t))
                    .map(|d| d.name)
                    .collect()
            } else if names.is_empty() {
                bail!("give database names or --all");
            } else {
                names
            };
            ops.drop(&names)?;
        }
        Cmd::Gc { orphans } => {
            ops.pg.require_running()?;
            ops.register()?;
            let orphaned = ops.gc(orphans)?;
            if !orphans && !orphaned.is_empty() {
                eprintln!(
                    "{} database(s) belong to worktrees that no longer exist: {} (drop with `pgm gc --orphans`)",
                    orphaned.len(),
                    orphaned.join(", ")
                );
            }
        }
        Cmd::Url { name } => println!("{}", ops.pg.url(&name)),
        Cmd::Psql { name } => {
            ops.pg.require_running()?;
            let c = &project.config;
            let status = std::process::Command::new("docker")
                .args(["exec", "-it", &c.container, "psql", "-U", &c.user, "-d"])
                .arg(name.as_deref().unwrap_or("postgres"))
                .status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Cmd::Fill { template } => {
            ops.pg.require_running()?;
            match template {
                Some(t) => ops.fill(&t)?,
                None => {
                    for t in project.config.templates.keys() {
                        ops.fill(t)?;
                    }
                }
            }
        }
        Cmd::Template(TemplateCmd::Rebuild { names }) => {
            ops.pg.require_running()?;
            let names = if names.is_empty() {
                project.config.templates.keys().cloned().collect()
            } else {
                names
            };
            ops.register()?;
            for t in &names {
                ops.build_template(t, true)?;
                ops.fill(t)?;
            }
        }
        Cmd::Template(TemplateCmd::List) => {
            for (name, t) in &project.config.templates {
                let seeds: Vec<_> = t.seeds.iter().map(|s| s.display().to_string()).collect();
                println!("{name}\tstandby={}\t{}", t.standby, seeds.join(" "));
            }
        }
    }
    Ok(())
}

/// `status` for a client whose project the daemon's machine can't see (in a CI job
/// container, say): everything comes from the daemon.
fn remote_status(ops: &Ops, all_worktrees: bool) -> Result<()> {
    use std::fmt::Write as _;
    let project = ops.project;
    let c = &project.config;
    let client = config::client_id();
    let me = format!("{client}:{}", ops.owner());
    let inv = daemon::call(project, &daemon::Request::Inventory)?
        .inventory
        .unwrap_or_default();
    let pid = daemon::running_pid(project).map_or("?".into(), |p| p.to_string());
    let mut out = String::new();
    writeln!(
        out,
        "container  {} (through the daemon, pid {pid})",
        c.container
    )?;
    writeln!(out, "worktree   {} (remote client {client})", ops.owner())?;
    let mine = |d: &&daemon::DbInfo| d.owner.as_deref().and_then(ops::remote_client) == Some(&me);
    for (tpl, tcfg) in &c.templates {
        let hash = project.seed_hash(tcfg).ok();
        let cur = |d: &&daemon::DbInfo| d.template == *tpl && hash.as_deref() == Some(&d.hash);
        let built = inv.iter().filter(cur).any(|d| d.kind == "template");
        let state = match (&hash, built) {
            (None, _) => "seed files missing",
            (Some(_), false) => "not built on the host",
            (Some(_), true) => "ready",
        };
        let standby = inv
            .iter()
            .filter(cur)
            .filter(|d| d.kind == "standby")
            .count();
        writeln!(
            out,
            "\n{tpl}  [{state}]  version {}  standby {standby}",
            hash.as_deref().unwrap_or("-")
        )?;
        if !all_worktrees {
            for d in inv
                .iter()
                .filter(|d| d.template == *tpl && d.kind == "database")
                .filter(mine)
            {
                writeln!(out, "  {}", d.name)?;
            }
        }
    }
    if all_worktrees {
        let mut by_owner: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for d in inv.iter().filter(|d| d.kind == "database") {
            by_owner
                .entry(d.owner.clone().unwrap_or("(unknown)".into()))
                .or_default()
                .push(format!("{}  ({})", d.name, d.template));
        }
        for (owner, dbs) in by_owner {
            writeln!(out, "\n{owner}")?;
            for db in dbs {
                writeln!(out, "  {db}")?;
            }
        }
    }
    let _ = std::io::Write::write_all(&mut std::io::stdout(), out.as_bytes());
    Ok(())
}

fn status(ops: &Ops, all_worktrees: bool) -> Result<()> {
    use std::fmt::Write as _;
    let mut out = String::new();
    let c = &ops.project.config;
    let state = ops.pg.state()?;
    writeln!(
        out,
        "container  {} ({:?}, {}, port {})",
        c.container,
        state,
        ops.project.image_source(),
        c.port
    )?;
    writeln!(out, "worktree   {}", ops.owner())?;
    let daemon = match daemon::running_pid(ops.project) {
        Some(pid) => format!("running (pid {pid})"),
        None => "not running".into(),
    };
    writeln!(out, "daemon     {daemon}")?;
    if state == ContainerState::Running {
        let summary = ops.summary()?;
        if summary.is_empty() {
            writeln!(
                out,
                "\nno templates (add one with `pgm template add <name> <seed.sql>...`)"
            )?;
        }
        for (tpl, s) in &summary {
            let state = match (&s.hash, s.built) {
                (None, _) => "seed files missing",
                (Some(_), false) => "not built",
                (Some(_), true) => "ready",
            };
            let hash = s.hash.as_deref().unwrap_or("-");
            writeln!(
                out,
                "\n{tpl}  [{state}]  version {hash}  standby {}/{}",
                s.standby, s.want
            )?;
            if s.other_versions > 0 {
                writeln!(
                    out,
                    "  ({} other version(s) in use by other worktrees)",
                    s.other_versions
                )?;
            }
            if !all_worktrees {
                for db in &s.databases {
                    writeln!(out, "  {db}")?;
                }
            }
        }
        if all_worktrees {
            let mut by_owner: std::collections::BTreeMap<String, Vec<String>> = Default::default();
            for db in ops.databases(true)? {
                let owner = match db.kind {
                    ops::Kind::Database { owner } => owner.unwrap_or("(unknown)".into()),
                    _ => continue,
                };
                by_owner
                    .entry(owner)
                    .or_default()
                    .push(format!("{}  ({})", db.name, db.template));
            }
            for project in ops.projects()? {
                by_owner.entry(project).or_default();
            }
            for (owner, dbs) in by_owner {
                writeln!(out, "\n{owner}")?;
                for db in dbs {
                    writeln!(out, "  {db}")?;
                }
            }
        }
    }
    // Ignore write errors so `pgm status | head` doesn't panic on a closed pipe.
    let _ = std::io::Write::write_all(&mut std::io::stdout(), out.as_bytes());
    Ok(())
}
