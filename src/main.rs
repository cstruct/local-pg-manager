mod config;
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
    Up,
    /// Stop the container.
    Down {
        /// Also remove the container and its data volume.
        #[arg(long)]
        purge: bool,
    },
    /// Build missing or stale templates and top up all standby pools.
    Sync,
    /// Show container, templates, standby pools and databases.
    #[command(alias = "ls")]
    Status,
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
    },
    /// Drop databases created with `pgm create`.
    Drop {
        names: Vec<String>,
        /// Drop every pgm-created database (optionally only those from --template).
        #[arg(long, conflicts_with = "names")]
        all: bool,
        #[arg(long, requires = "all")]
        template: Option<String>,
    },
    /// Print the connection URL of a database.
    Url { name: String },
    /// Open psql against a database inside the container.
    Psql { name: Option<String> },
    /// Top up standby pools (all templates, or the one given).
    Fill { template: Option<String> },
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
    /// Remove a template and its standbys. Databases created from it are kept.
    Rm { name: String },
    /// List templates.
    #[command(alias = "ls")]
    List,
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
    if let Cmd::Init = cli.cmd {
        let path = std::env::current_dir()?.join(CONFIG_FILE);
        if path.exists() {
            bail!("{} already exists", path.display());
        }
        let p = Project { dir: std::env::current_dir()?, config: Config::default() };
        p.save()?;
        eprintln!("wrote {}", path.display());
        return Ok(());
    }

    let mut project = Project::discover()?;

    // Commands that edit the config first, then act on the (possibly running) container.
    if let Cmd::Template(TemplateCmd::Add { name, seeds, standby }) = &cli.cmd {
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
                Ok(abs.strip_prefix(&project.dir).map(PathBuf::from).unwrap_or(abs))
            })
            .collect::<Result<Vec<_>>>()?;
        project.config.templates.insert(name.clone(), TemplateConfig { seeds, standby: *standby });
        project.save()?;
        eprintln!("added template {name} to {CONFIG_FILE}");
        let ops = Ops::new(&project);
        if ops.pg.state()? == ContainerState::Running {
            if let Err(e) = ops.build_template(name) {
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
        let ops = Ops::new(&project);
        if ops.pg.state()? == ContainerState::Running {
            ops.remove_template(name)?;
        }
        if project.config.templates.remove(name).is_some() {
            project.save()?;
        }
        eprintln!("removed template {name}");
        return Ok(());
    }

    let ops = Ops::new(&project);
    match cli.cmd {
        Cmd::Init | Cmd::Template(TemplateCmd::Add { .. } | TemplateCmd::Standby { .. } | TemplateCmd::Rm { .. }) => {
            unreachable!()
        }
        Cmd::Up => {
            ops.pg.ensure_running()?;
            ops.sync()?;
            eprintln!("postgres ready at {}", ops.pg.url(""));
        }
        Cmd::Down { purge } => {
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
        Cmd::Status => status(&ops)?,
        Cmd::Create { template, name, output, no_refill } => {
            ops.pg.require_running()?;
            let name = ops.create(&template, name, !no_refill)?;
            match output {
                Output::Url => println!("{}", ops.pg.url(&name)),
                Output::Name => println!("{name}"),
            }
        }
        Cmd::Drop { names, all, template } => {
            ops.pg.require_running()?;
            let names = if all {
                ops.inventory()?
                    .into_iter()
                    .filter(|d| d.kind == ops::Kind::Database)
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
            let names = if names.is_empty() { project.config.templates.keys().cloned().collect() } else { names };
            for t in &names {
                ops.build_template(t)?;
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

fn status(ops: &Ops) -> Result<()> {
    use std::fmt::Write as _;
    let mut out = String::new();
    let c = &ops.project.config;
    let state = ops.pg.state()?;
    writeln!(out, "container  {} ({:?}, {}, port {})", c.container, state, c.image, c.port)?;
    if state == ContainerState::Running {
        let summary = ops.summary()?;
        if summary.is_empty() {
            writeln!(out, "\nno templates (add one with `pgm template add <name> <seed.sql>...`)")?;
        }
        for (tpl, s) in summary {
            let want = s.want.map(|w| w.to_string()).unwrap_or("-".into());
            writeln!(out, "\n{tpl}  [{}]  standby {}/{want}", s.status(), s.standby)?;
            for db in &s.databases {
                writeln!(out, "  {db}")?;
            }
        }
    }
    // Ignore write errors so `pgm status | head` doesn't panic on a closed pipe.
    let _ = std::io::Write::write_all(&mut std::io::stdout(), out.as_bytes());
    Ok(())
}
