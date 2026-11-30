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
        std::env::temp_dir().join(format!("pgm-{}.lock", self.config.container))
    }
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
