use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const CONFIG_FILE: &str = "pgm.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Name of the Docker container running Postgres.
    #[serde(default = "default_container")]
    pub container: String,
    /// Docker image to run (default: postgres:17). Mutually exclusive with `dockerfile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Dockerfile to build the image from, relative to pgm.toml. Mutually exclusive with `image`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<PathBuf>,
    /// Build context for `dockerfile`, relative to pgm.toml (default: the Dockerfile's directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<PathBuf>,
    /// Host port that Postgres is published on.
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_user")]
    pub user: String,
    #[serde(default = "default_password")]
    pub password: String,
    /// Named Docker volume for the data directory. Empty = no volume (data lost on `down --purge`).
    #[serde(default = "default_volume")]
    pub volume: String,
    /// Command (and arguments) to run in the container instead of the image's default,
    /// e.g. `["postgres", "-c", "fsync=off"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Extra environment variables for the container.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub templates: BTreeMap<String, TemplateConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateConfig {
    /// SQL files applied in order, relative to the directory holding pgm.toml.
    #[serde(default)]
    pub seeds: Vec<PathBuf>,
    /// Shell command run after the seeds, from the directory holding pgm.toml, with
    /// DATABASE_URL pointing at the database being built (e.g. to run migrations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// Extra files the template depends on (globs, relative to pgm.toml), such as the
    /// migrations `build` applies. Seeds, these files and `build` make up the version hash.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    /// Number of databases to keep pre-created on standby.
    #[serde(default)]
    pub standby: u32,
}

fn default_container() -> String {
    "pgm-postgres".into()
}
pub const DEFAULT_IMAGE: &str = "postgres:17";
fn default_port() -> u16 {
    54329
}
fn default_user() -> String {
    "postgres".into()
}
fn default_password() -> String {
    "postgres".into()
}
fn default_volume() -> String {
    "pgm-data".into()
}

impl Default for Config {
    fn default() -> Self {
        toml::from_str("").expect("empty config is valid")
    }
}

/// Where the container's image comes from.
pub enum ImageSource {
    Image(String),
    Dockerfile {
        dockerfile: PathBuf,
        context: PathBuf,
    },
}

impl std::fmt::Display for ImageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            ImageSource::Image(i) => f.write_str(i),
            ImageSource::Dockerfile { dockerfile, .. } => write!(f, "{}", dockerfile.display()),
        }
    }
}

/// A loaded config together with the directory it lives in.
#[derive(Clone)]
pub struct Project {
    pub dir: PathBuf,
    pub config: Config,
}

impl Project {
    /// Find pgm.toml in the current directory or any ancestor.
    pub fn discover() -> Result<Project> {
        let cwd = std::env::current_dir()?;
        for dir in cwd.ancestors() {
            let path = dir.join(CONFIG_FILE);
            if path.is_file() {
                return Project::load(dir);
            }
        }
        bail!(
            "no {CONFIG_FILE} found in {} or any parent directory (run `pgm init`)",
            cwd.display()
        )
    }

    pub fn load(dir: &Path) -> Result<Project> {
        let path = dir.join(CONFIG_FILE);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        for name in config.templates.keys() {
            validate_name(name)?;
        }
        if config.image.is_some() && config.dockerfile.is_some() {
            bail!(
                "{}: set either `image` or `dockerfile`, not both",
                path.display()
            );
        }
        if config.context.is_some() && config.dockerfile.is_none() {
            bail!("{}: `context` requires `dockerfile`", path.display());
        }
        Ok(Project {
            dir: dir.to_path_buf(),
            config,
        })
    }

    pub fn save(&self) -> Result<()> {
        let path = self.dir.join(CONFIG_FILE);
        std::fs::write(&path, toml::to_string_pretty(&self.config)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn image_source(&self) -> ImageSource {
        let c = &self.config;
        match &c.dockerfile {
            Some(df) => {
                let dockerfile = self.dir.join(df);
                let context = match &c.context {
                    Some(ctx) => self.dir.join(ctx),
                    None => dockerfile
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| self.dir.clone()),
                };
                ImageSource::Dockerfile {
                    dockerfile,
                    context,
                }
            }
            None => ImageSource::Image(c.image.clone().unwrap_or_else(|| DEFAULT_IMAGE.into())),
        }
    }

    pub fn template(&self, name: &str) -> Result<&TemplateConfig> {
        self.config
            .templates
            .get(name)
            .with_context(|| format!("unknown template `{name}` (see `pgm template list`)"))
    }

    pub fn seed_paths(&self, t: &TemplateConfig) -> Vec<PathBuf> {
        t.seeds.iter().map(|p| self.dir.join(p)).collect()
    }

    /// Files matched by a template's `inputs` globs, sorted.
    pub fn input_paths(&self, t: &TemplateConfig) -> Result<Vec<PathBuf>> {
        let mut out = vec![];
        for pattern in &t.inputs {
            let full = self.dir.join(pattern);
            let matches: Vec<PathBuf> = glob::glob(&full.to_string_lossy())
                .with_context(|| format!("bad input pattern {pattern}"))?
                .filter_map(Result::ok)
                .filter(|p| p.is_file())
                .collect();
            if matches.is_empty() {
                bail!("input pattern {pattern} matches no files");
            }
            out.extend(matches);
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Hash of everything a template is built from: seed files, `inputs` files and the
    /// `build` command. Identifies a template version.
    pub fn seed_hash(&self, t: &TemplateConfig) -> Result<String> {
        let mut h = Sha256::new();
        for (rel, abs) in t.seeds.iter().zip(self.seed_paths(t)) {
            h.update(rel.to_string_lossy().as_bytes());
            h.update([0]);
            h.update(file_digest(&abs)?);
        }
        for abs in self.input_paths(t)? {
            h.update(b"input\0");
            h.update(
                abs.strip_prefix(&self.dir)
                    .unwrap_or(&abs)
                    .to_string_lossy()
                    .as_bytes(),
            );
            h.update([0]);
            h.update(file_digest(&abs)?);
        }
        if let Some(build) = &t.build {
            h.update(b"build\0");
            h.update(build.as_bytes());
        }
        Ok(h.finalize()
            .iter()
            .take(6)
            .map(|b| format!("{b:02x}"))
            .collect())
    }

    /// Lock file used to serialize pool refills for this container.
    pub fn lock_path(&self) -> PathBuf {
        runtime_dir().join(format!("pgm-{}.lock", self.config.container))
    }

    /// Daemon log, shared by every worktree using the container.
    pub fn log_path(&self) -> PathBuf {
        runtime_dir().join(format!("pgm-{}.log", self.config.container))
    }

    /// Host directory the container's Postgres unix socket is published in. Only set when
    /// `PGM_RUNTIME_DIR` is, so containers on another machine can mount it.
    pub fn pg_socket_dir(&self) -> Option<PathBuf> {
        runtime_dir_env().map(|d| d.join(format!("pg-{}", self.config.container)))
    }
}

pub const RUNTIME_DIR_ENV: &str = "PGM_RUNTIME_DIR";

/// `PGM_RUNTIME_DIR`, if set (`check_env` makes sure it's absolute).
pub fn runtime_dir_env() -> Option<PathBuf> {
    std::env::var_os(RUNTIME_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Where the daemon socket, lock and log live: `PGM_RUNTIME_DIR`, or the temp directory.
pub fn runtime_dir() -> PathBuf {
    match runtime_dir_env() {
        Some(dir) => {
            let _ = std::fs::create_dir_all(&dir);
            dir
        }
        None => std::env::temp_dir(),
    }
}

/// Identifies the file `dir/pgm.toml` (device and inode), so the daemon can tell whether a
/// client's project directory is the same one it sees, rather than just the same path.
pub fn config_id(dir: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(dir.join(CONFIG_FILE)).ok()?;
    Some(format!("{}:{}", meta.dev(), meta.ino()))
}

/// Identifies this client among others that share a project path, such as CI job containers
/// that all check out to the same directory: the host name, which Docker sets to the
/// container's ID.
pub fn client_id() -> String {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        })
        .unwrap_or_default();
    let name: String = name
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if name.is_empty() {
        "unknown".into()
    } else {
        name
    }
}

/// Validate environment settings once, up front.
pub fn check_env() -> Result<()> {
    if let Some(dir) = runtime_dir_env()
        && !dir.is_absolute()
    {
        bail!(
            "{RUNTIME_DIR_ENV} must be an absolute path, not {}",
            dir.display()
        );
    }
    Ok(())
}

/// SHA-256 of a file, cached by (path, mtime, size) so the daemon can re-check seed files
/// every few seconds without re-reading large dumps.
fn file_digest(path: &Path) -> Result<[u8; 32]> {
    type Key = (PathBuf, std::time::SystemTime, u64);
    type Cache = HashMap<PathBuf, (Key, [u8; 32])>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    let meta =
        std::fs::metadata(path).with_context(|| format!("reading seed file {}", path.display()))?;
    let key: Key = (path.to_path_buf(), meta.modified()?, meta.len());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some((k, d)) = cache.get(path)
        && *k == key
    {
        return Ok(*d);
    }
    let mut h = Sha256::new();
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("reading seed file {}", path.display()))?;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let d: [u8; 32] = h.finalize().into();
    cache.insert(path.to_path_buf(), (key, d));
    Ok(d)
}

/// Names end up inside Postgres identifiers, so keep them simple and short.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 40
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        bail!("invalid name `{name}`: use 1-40 chars of [a-z0-9_], starting with a letter");
    }
    Ok(())
}
