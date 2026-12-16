//! User configuration (`~/.config/sendit/config.toml`) and resolution of the
//! effective VM settings for a project.
//!
//! Layers, lowest to highest precedence: built-in defaults, top-level keys of
//! the config file, the `[images.<name>]` table of the VM's image along with
//! the mounts its custom scripts ask for, the matching `[projects."<path>"]`
//! table (for a linked git worktree without one, its main worktree's), CLI
//! flags. Every layer of the config file takes the same settings, except that
//! `[images.<name>]` can't choose an `image`. Scalars are overridden by higher
//! layers; mounts and the destinations `network-allow` lets through accumulate
//! across layers.
//! Provisioning a base image takes its CPUs and memory from the top-level
//! keys, then the image's `[images.<name>]` table, then the flags of
//! `sendit provision`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::network::{Allow, Mode, Network};
use crate::paths::{ImageName, Paths, Project};
use crate::provision::ScriptMount;
use crate::{project_vm, provision, util, worktree};

const DEFAULT_CPUS: u32 = 2;
const DEFAULT_MEMORY: ByteSize = ByteSize::gib(4);
const DEFAULT_DISK_SIZE: ByteSize = ByteSize::gib(64);

const MIN_MEMORY: ByteSize = ByteSize::mib(512);
const MIN_DISK_SIZE: ByteSize = provision::BASE_DISK_SIZE;

/// The guest's login user, created by `assets/user-data.yaml`.
pub const GUEST_USER: &str = "dev";

/// The guest user's home directory. The project directory is mounted below
/// it under its own name, e.g. `~/Code/app` at `/home/dev/app`.
const GUEST_HOME: &str = "/home/dev";

/// A size in bytes, written with a binary unit: `512M`, `4G`, `64GiB`, `1T`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct ByteSize(pub u64);

/// Binary units; each is 1024 times the one before it.
const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];

impl ByteSize {
    pub const fn mib(n: u64) -> Self {
        Self(n << 20)
    }

    pub const fn gib(n: u64) -> Self {
        Self(n << 30)
    }

    /// Formats the size for humans, rounded to one decimal, e.g. `1.8 GiB`.
    pub fn approx(self) -> String {
        let mut size = self.0 as f64;
        let mut unit = 0;
        while size >= 1024.0 && unit < UNITS.len() - 1 {
            size /= 1024.0;
            unit += 1;
        }
        if unit == 0 {
            format!("{} B", self.0)
        } else {
            format!("{size:.1} {}", UNITS[unit])
        }
    }
}

impl FromStr for ByteSize {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let (num, unit) = s.split_at(split);
        let shift = match unit.trim().to_ascii_uppercase().as_str() {
            "K" | "KB" | "KIB" => 10,
            "M" | "MB" | "MIB" => 20,
            "G" | "GB" | "GIB" => 30,
            "T" | "TB" | "TIB" => 40,
            _ => bail!("invalid size {s:?}: expected a number with a unit, e.g. 512M or 4G"),
        };
        let num: u64 = num.parse().with_context(|| format!("invalid size {s:?}"))?;
        num.checked_mul(1 << shift)
            .map(ByteSize)
            .with_context(|| format!("size {s:?} is too large"))
    }
}

impl TryFrom<String> for ByteSize {
    type Error = anyhow::Error;

    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The largest unit the size is a whole number of.
        for (i, name) in UNITS.iter().enumerate().skip(1).rev() {
            let unit = 1u64 << (10 * i);
            if self.0 >= unit && self.0.is_multiple_of(unit) {
                return write!(f, "{} {name}", self.0 / unit);
            }
        }
        write!(f, "{} B", self.0)
    }
}

/// A mount as written by the user: `HOST[:GUEST][:ro|rw]`.
///
/// Without `GUEST`, the directory is mounted at `/mnt/<basename of HOST>`.
/// Read-only unless `rw` is given: a writable share lets the VM change
/// files the host runs later, e.g. a crate's `build.rs` in the cargo
/// registry.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct MountSpec {
    pub host: PathBuf,
    pub guest: Option<PathBuf>,
    pub read_only: bool,
}

impl FromStr for MountSpec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let mut parts: Vec<&str> = s.split(':').collect();
        let read_only = parts.pop_if(|last| *last == "ro" || *last == "rw") != Some("rw");
        let (host, guest) = match parts.as_slice() {
            [host] => (*host, None),
            [host, guest] => (*host, Some(PathBuf::from(guest))),
            _ => bail!("invalid mount {s:?}: expected HOST[:GUEST][:ro|rw]"),
        };
        ensure!(!host.is_empty(), "invalid mount {s:?}: host path is empty");
        Ok(Self {
            host: PathBuf::from(host),
            guest,
            read_only,
        })
    }
}

impl TryFrom<String> for MountSpec {
    type Error = anyhow::Error;

    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

/// As `Display` writes it, which `FromStr` reads back.
impl Serialize for MountSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// `HOST[:GUEST]:ro|rw`, with the mode always given.
impl fmt::Display for MountSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.host.display())?;
        if let Some(guest) = &self.guest {
            write!(f, ":{}", guest.display())?;
        }
        write!(f, ":{}", mode(self.read_only))
    }
}

/// `ro` or `rw`, as in mount options.
fn mode(read_only: bool) -> &'static str {
    if read_only { "ro" } else { "rw" }
}

/// One layer of optional settings (config file section or CLI flags).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Settings {
    pub cpus: Option<u32>,
    pub memory: Option<ByteSize>,
    pub disk_size: Option<ByteSize>,
    #[serde(default)]
    pub mounts: Vec<MountSpec>,
    /// Whether the project directory is shared read-only.
    pub read_only: Option<bool>,
    /// What the VM may do with the project's git repository: `false`,
    /// `"read-only"` or `true`.
    pub expose_git: Option<GitAccess>,
    /// Whether the login message starts with the "Send It" banner.
    pub banner: Option<bool>,
    /// The base image a new VM is created from, and the one an existing VM
    /// must have been created from.
    pub image: Option<ImageName>,
    /// What the VM may connect to.
    pub network: Option<Mode>,
    /// Destinations the VM may connect to whatever `network` says.
    #[serde(default)]
    pub network_allow: Vec<Allow>,
}

/// What a VM may do with its project's git repository: its `.git`, and for
/// a linked worktree, the main worktree's `.git`, which holds the history.
/// Written as `expose-git = false`, `"read-only"` or `true`, and on the
/// command line as `--expose-git[=false|read-only|true]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum GitAccess {
    /// `.git` is hidden.
    #[default]
    #[value(name = "false")]
    Hidden,
    /// git in the VM reads the history and status but changes nothing.
    #[value(name = "read-only")]
    ReadOnly,
    /// The VM may change anything, including the hooks and config that git
    /// on the Mac runs.
    #[value(name = "true")]
    ReadWrite,
}

impl GitAccess {
    /// In words, for `status`.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::ReadOnly => "read-only",
            Self::ReadWrite => "read-write",
        }
    }
}

impl<'de> Deserialize<'de> for GitAccess {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = GitAccess;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"false, "read-only" or true"#)
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<GitAccess, E> {
                Ok(if v {
                    GitAccess::ReadWrite
                } else {
                    GitAccess::Hidden
                })
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<GitAccess, E> {
                match v {
                    "read-only" => Ok(GitAccess::ReadOnly),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(v), &self)),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Optional CPUs and memory: the flags that `run` and `provision` share.
#[derive(Args, Clone, Debug, Default)]
pub struct Resources {
    /// Number of virtual CPUs
    #[arg(long)]
    pub cpus: Option<u32>,

    /// Memory size, e.g. 4G or 512M
    #[arg(long)]
    pub memory: Option<ByteSize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    #[serde(flatten)]
    pub defaults: Settings,
    /// Settings for the VMs made from single images, none of which choose an
    /// `image`. The CPUs and memory are also for building the image.
    #[serde(default, deserialize_with = "image_tables")]
    pub images: BTreeMap<ImageName, Settings>,
    #[serde(default)]
    pub projects: BTreeMap<PathBuf, Settings>,
}

/// Reads the `[images.<name>]` tables. They apply once the image is chosen,
/// so they can't choose one.
fn image_tables<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<ImageName, Settings>, D::Error> {
    let images = BTreeMap::<ImageName, Settings>::deserialize(deserializer)?;
    if let Some((name, _)) = images.iter().find(|(_, table)| table.image.is_some()) {
        return Err(serde::de::Error::custom(format!(
            "[images.{name}] can't set `image`: set it at the top level or in a \
             [projects.\"<path>\"] table"
        )));
    }
    Ok(images)
}

/// Fully resolved CPUs and memory for provisioning the base image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProvisionSettings {
    pub cpus: u32,
    pub memory: ByteSize,
}

/// A host directory shared into the guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub host: PathBuf,
    pub guest: PathBuf,
    pub read_only: bool,
}

impl Mount {
    /// `ro` or `rw`, as in mount options.
    pub fn mode(&self) -> &'static str {
        mode(self.read_only)
    }
}

/// Fully resolved settings for one VM run.
#[derive(Clone, Debug)]
pub struct VmSettings {
    pub cpus: u32,
    pub memory: ByteSize,
    pub disk_size: ByteSize,
    /// The project mount first, then extra mounts in precedence order.
    /// Guest paths are normalized absolute UTF-8 paths without control
    /// characters or surrounding spaces.
    pub mounts: Vec<Mount>,
    pub expose_git: GitAccess,
    pub banner: bool,
    /// `None` unless a layer chooses one: the VM keeps its image, and a new
    /// one is created from `default`.
    pub image: Option<ImageName>,
    pub network: Network,
}

impl Config {
    /// Loads the config file, or the empty config if it doesn't exist.
    pub fn load(paths: &Paths) -> Result<Self> {
        Ok(util::read_toml(&paths.config_file())?.unwrap_or_default())
    }

    /// Parses the text of a config file, e.g. to check an edit before
    /// writing it.
    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// The `[projects."<path>"]` table matching `project`, else, for a
    /// linked git worktree or a subdirectory of one, the one matching its
    /// counterpart in the main worktree, if any.
    fn project_settings(&self, paths: &Paths, project: &Project) -> Result<Option<&Settings>> {
        if let Some(settings) = self.table(paths, &project.root)? {
            return Ok(Some(settings));
        }
        match worktree::main_worktree(&project.root) {
            Some(main) => self.table(paths, &main),
            None => Ok(None),
        }
    }

    /// The `[projects."<path>"]` table for the directory `root`, if any. It
    /// is an error for several tables to match, e.g. `~/app` and
    /// `/Users/me/app`.
    fn table(&self, paths: &Paths, root: &Path) -> Result<Option<&Settings>> {
        let mut matches = self.projects.iter().filter(|(key, _)| {
            let key = paths.expand_tilde(key);
            let key = key.canonicalize().unwrap_or(key);
            key == root
        });
        let first = matches.next();
        if let (Some((a, _)), Some((b, _))) = (first, matches.next()) {
            bail!(
                "[projects.\"{}\"] and [projects.\"{}\"] both configure {}",
                a.display(),
                b.display(),
                root.display()
            );
        }
        Ok(first.map(|(_, settings)| settings))
    }

    /// Merges all layers for `project`. Relative mount paths given on the
    /// command line are resolved against `cwd`; in the config file they must
    /// be absolute or start with `~`. A VM that `run` is yet to create shares
    /// what the image build it will be made from asked for: with `fresh`,
    /// the image's latest build, not a copy of its parent VM.
    pub fn resolve(
        &self,
        paths: &Paths,
        project: &Project,
        cli: &Settings,
        cwd: &Path,
        fresh: bool,
    ) -> Result<VmSettings> {
        let project_settings = self.project_settings(paths, project)?;
        let chosen = cli
            .image
            .clone()
            .or_else(|| self.chosen_image(project_settings));
        // The chosen image, else the one the VM was made from. `run` refuses
        // to start a VM when the two differ.
        let image = project_vm::image(paths, project, chosen.as_ref());
        let mut image_settings = self.images.get(&image).cloned().unwrap_or_default();
        let script_mounts = script_mounts(paths, project, &image, fresh)?;
        image_settings.mounts.splice(0..0, script_mounts);
        let layers = [
            (Some(&self.defaults), None),
            (Some(&image_settings), None),
            (project_settings, None),
            (Some(cli), Some(cwd)),
        ];

        let mut cpus = DEFAULT_CPUS;
        let mut memory = DEFAULT_MEMORY;
        let mut disk_size = DEFAULT_DISK_SIZE;
        let mut read_only = false;
        let mut expose_git = GitAccess::Hidden;
        let mut banner = true;
        let mut network = Network::default();
        let mut mounts = vec![Mount {
            host: project.root.clone(),
            guest: project_guest_path(project),
            read_only: false,
        }];

        for (layer, base) in layers {
            let Some(layer) = layer else { continue };
            cpus = layer.cpus.unwrap_or(cpus);
            memory = layer.memory.unwrap_or(memory);
            disk_size = layer.disk_size.unwrap_or(disk_size);
            read_only = layer.read_only.unwrap_or(read_only);
            expose_git = layer.expose_git.unwrap_or(expose_git);
            banner = layer.banner.unwrap_or(banner);
            network.mode = layer.network.unwrap_or(network.mode);
            for allow in &layer.network_allow {
                if !network.allow.contains(allow) {
                    network.allow.push(*allow);
                }
            }
            for spec in &layer.mounts {
                mounts.push(resolve_mount(paths, spec, base)?);
            }
        }
        mounts[0].read_only = read_only;

        let settings = VmSettings {
            cpus,
            memory,
            disk_size,
            mounts,
            expose_git,
            banner,
            image: chosen,
            network,
        };
        settings.validate()?;
        Ok(settings)
    }

    /// The image the config file chooses for `project`, if any, without
    /// resolving (and validating) the other settings.
    pub fn resolve_image(&self, paths: &Paths, project: &Project) -> Result<Option<ImageName>> {
        Ok(self.chosen_image(self.project_settings(paths, project)?))
    }

    /// The image chosen by the project's table, else the top-level one.
    fn chosen_image(&self, project: Option<&Settings>) -> Option<ImageName> {
        [project, Some(&self.defaults)]
            .into_iter()
            .flatten()
            .find_map(|layer| layer.image.clone())
    }

    /// Every image the config file names.
    pub fn images(&self) -> impl Iterator<Item = &ImageName> {
        let chosen = [&self.defaults]
            .into_iter()
            .chain(self.projects.values())
            .filter_map(|settings| settings.image.as_ref());
        self.images.keys().chain(chosen)
    }

    /// Merges the layers that apply to provisioning `image` with the CLI flags.
    pub fn resolve_provision(
        &self,
        image: &ImageName,
        cli: &Resources,
    ) -> Result<ProvisionSettings> {
        let mut cpus = self.defaults.cpus.unwrap_or(DEFAULT_CPUS);
        let mut memory = self.defaults.memory.unwrap_or(DEFAULT_MEMORY);
        if let Some(table) = self.images.get(image) {
            cpus = table.cpus.unwrap_or(cpus);
            memory = table.memory.unwrap_or(memory);
        }
        cpus = cli.cpus.unwrap_or(cpus);
        memory = cli.memory.unwrap_or(memory);
        validate_resources(cpus, memory)?;
        Ok(ProvisionSettings { cpus, memory })
    }
}

/// The mounts that the custom scripts of `image` asked for when the build
/// of it that the project's VM is made from was provisioned, without those
/// whose host directory doesn't exist: a script may set up a tool that
/// hasn't been used on this Mac yet.
fn script_mounts(
    paths: &Paths,
    project: &Project,
    image: &ImageName,
    fresh: bool,
) -> Result<Vec<MountSpec>> {
    let mut mounts = Vec::new();
    let origin = project_vm::Origin::of(paths, project, image, fresh)?;
    for ScriptMount { script, mount } in origin.mounts().iter().cloned() {
        let host = paths.expand_tilde(&mount.host);
        if host.exists() {
            mounts.push(mount);
        } else {
            eprintln!(
                "Not sharing {}, which the custom script {script} asks for: it doesn't exist.",
                paths.display(&host)
            );
        }
    }
    Ok(mounts)
}

fn project_guest_path(project: &Project) -> PathBuf {
    let name = project.root.file_name().unwrap_or("project".as_ref());
    Path::new(GUEST_HOME).join(name)
}

fn resolve_mount(paths: &Paths, spec: &MountSpec, base: Option<&Path>) -> Result<Mount> {
    let host = paths.expand_tilde(&spec.host);
    let host = match base {
        _ if host.is_absolute() => host,
        Some(base) => base.join(host),
        None => bail!(
            "mount {}: host path in the config file must be absolute or start with ~",
            spec.host.display()
        ),
    };
    let host = host
        .canonicalize()
        .with_context(|| format!("mount {}", host.display()))?;
    ensure!(host.is_dir(), "mount {}: not a directory", host.display());

    let guest = match &spec.guest {
        // Normalized, e.g. without a trailing slash, which would hide a
        // symlink from the guest's check for them (`[ -L dir/ ]`).
        Some(guest) => guest.components().collect(),
        None => {
            let name = host.file_name().with_context(|| {
                format!("mount {}: give a guest path explicitly", host.display())
            })?;
            Path::new("/mnt").join(name)
        }
    };
    Ok(Mount {
        host,
        guest,
        read_only: spec.read_only,
    })
}

fn validate_resources(cpus: u32, memory: ByteSize) -> Result<()> {
    let host_cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    ensure!(
        (1..=host_cpus).contains(&cpus),
        "cpus must be between 1 and {host_cpus}, got {cpus}"
    );
    ensure!(
        memory >= MIN_MEMORY,
        "memory must be at least {MIN_MEMORY}, got {memory}"
    );
    ensure!(
        memory.0.is_multiple_of(ByteSize::mib(1).0),
        "memory must be a whole number of MiB, got {memory}"
    );
    Ok(())
}

impl VmSettings {
    /// The project directory's mount.
    pub fn project(&self) -> &Mount {
        &self.mounts[0]
    }

    fn validate(&self) -> Result<()> {
        validate_resources(self.cpus, self.memory)?;
        ensure!(
            self.disk_size >= MIN_DISK_SIZE,
            "disk-size must be at least {MIN_DISK_SIZE}, got {}",
            self.disk_size
        );

        for (i, mount) in self.mounts.iter().enumerate() {
            let guest = &mount.guest;
            ensure!(
                guest.is_absolute()
                    && guest.components().count() > 1
                    && guest
                        .components()
                        .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
                "mount {}: guest path {} must be an absolute path below /",
                mount.host.display(),
                guest.display()
            );
            // The guest reads guest paths from a line-based manifest.
            let text = guest.to_str().with_context(|| {
                format!(
                    "mount {}: guest path {} is not valid UTF-8",
                    mount.host.display(),
                    guest.display()
                )
            })?;
            ensure!(
                !text.contains(char::is_control) && text.trim() == text,
                "mount {}: guest path {text:?} may not contain control characters or surrounding spaces",
                mount.host.display()
            );
            if let Some(dup) = self.mounts[..i].iter().find(|m| m.guest == *guest) {
                bail!(
                    "mounts {} and {} both use guest path {}",
                    dup.host.display(),
                    mount.host.display(),
                    guest.display()
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;
    use std::fs;

    #[test]
    fn parses_sizes() {
        assert_eq!("4G".parse::<ByteSize>().unwrap(), ByteSize::gib(4));
        assert_eq!("64GiB".parse::<ByteSize>().unwrap(), ByteSize::gib(64));
        assert_eq!("512m".parse::<ByteSize>().unwrap(), ByteSize::mib(512));
        assert_eq!("1 TB".parse::<ByteSize>().unwrap(), ByteSize::gib(1024));
        assert!("4096".parse::<ByteSize>().is_err());
        assert!("G".parse::<ByteSize>().is_err());
        assert!("4X".parse::<ByteSize>().is_err());
        assert!("99999999999T".parse::<ByteSize>().is_err());
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(ByteSize::gib(64).to_string(), "64 GiB");
        assert_eq!(ByteSize::mib(1536).to_string(), "1536 MiB");
        assert_eq!(ByteSize(100).to_string(), "100 B");
    }

    #[test]
    fn formats_approximate_sizes() {
        assert_eq!(ByteSize(512).approx(), "512 B");
        assert_eq!(ByteSize(1536).approx(), "1.5 KiB");
        assert_eq!(ByteSize(1_932_735_283).approx(), "1.8 GiB");
    }

    #[test]
    fn guest_home_belongs_to_guest_user() {
        assert_eq!(GUEST_HOME, format!("/home/{GUEST_USER}"));
    }

    #[test]
    fn parses_mount_specs() {
        let spec: MountSpec = "~/data".parse().unwrap();
        assert_eq!(spec.host, PathBuf::from("~/data"));
        assert_eq!(spec.guest, None);
        assert!(spec.read_only);

        let spec: MountSpec = "/a:/b".parse().unwrap();
        assert_eq!(spec.guest, Some(PathBuf::from("/b")));
        assert!(spec.read_only);

        let spec: MountSpec = "/a:/b:rw".parse().unwrap();
        assert_eq!(spec.guest, Some(PathBuf::from("/b")));
        assert!(!spec.read_only);

        let spec: MountSpec = "/a:rw".parse().unwrap();
        assert_eq!(spec.guest, None);
        assert!(!spec.read_only);

        let spec: MountSpec = "/a:/b:ro".parse().unwrap();
        assert_eq!(spec.host, PathBuf::from("/a"));
        assert_eq!(spec.guest, Some(PathBuf::from("/b")));
        assert!(spec.read_only);

        let spec: MountSpec = "/a:ro".parse().unwrap();
        assert_eq!(spec.guest, None);
        assert!(spec.read_only);

        assert!("/a:/b:/c".parse::<MountSpec>().is_err());
        assert!(":/b".parse::<MountSpec>().is_err());
    }

    #[test]
    fn parses_config_file() {
        let config = Config::parse(
            r#"
            cpus = 4
            memory = "8G"
            mounts = ["~/.cargo/registry:/home/dev/.cargo/registry:ro"]
            network = "open"

            [images.rust]
            memory = "12G"

            [projects."/tmp/foo"]
            cpus = 8
            expose-git = true
            image = "rust"
            network = "none"
            network-allow = ["host:11434", "[fd00::1]:80"]
            "#,
        )
        .unwrap();
        assert_eq!(config.defaults.cpus, Some(4));
        assert_eq!(config.defaults.memory, Some(ByteSize::gib(8)));
        assert_eq!(config.defaults.mounts.len(), 1);
        let project = &config.projects[Path::new("/tmp/foo")];
        assert_eq!(project.cpus, Some(8));
        assert_eq!(project.expose_git, Some(GitAccess::ReadWrite));
        assert_eq!(project.image, Some("rust".parse().unwrap()));
        assert_eq!(config.defaults.network, Some(Mode::Open));
        assert_eq!(project.network, Some(Mode::Offline));
        assert_eq!(
            project.network_allow,
            [
                "host:11434".parse().unwrap(),
                "[fd00::1]:80".parse().unwrap()
            ]
        );
        let rust = "rust".parse().unwrap();
        assert_eq!(config.images[&rust].memory, Some(ByteSize::gib(12)));

        assert!(Config::parse("image = \"Rust\"").is_err());
        assert!(Config::parse("[images.\"../x\"]\ncpus = 1").is_err());
        assert!(Config::parse("network = \"offline\"").is_err());
        let git = |text: &str| Config::parse(text).map(|c| c.defaults.expose_git);
        assert_eq!(git("expose-git = false").unwrap(), Some(GitAccess::Hidden));
        assert_eq!(
            git("expose-git = \"read-only\"").unwrap(),
            Some(GitAccess::ReadOnly)
        );
        let err = git("expose-git = \"yes\"").unwrap_err().to_string();
        assert!(err.contains(r#"false, "read-only" or true"#), "{err}");
        assert!(git("expose-git = \"true\"").is_err());
        assert!(git("expose-git = 1").is_err());
        assert!(Config::parse("network-allow = [\"example.com\"]").is_err());
    }

    #[test]
    fn resolves_provision_resources() {
        let rust: ImageName = "rust".parse().unwrap();
        let resolve = |config: &str, cli: Resources| {
            Config::parse(config)
                .unwrap()
                .resolve_provision(&rust, &cli)
        };
        let none = Resources::default;
        let defaults = ProvisionSettings {
            cpus: DEFAULT_CPUS,
            memory: DEFAULT_MEMORY,
        };
        assert_eq!(resolve("", none()).unwrap(), defaults);

        let top_level = "cpus = 1\nmemory = \"2G\"\n";
        let settings = resolve(top_level, none()).unwrap();
        assert_eq!((settings.cpus, settings.memory), (1, ByteSize::gib(2)));

        // Only the image's own table applies, above the top-level keys, and
        // the flags above both.
        let images = format!("{top_level}[images.rust]\ncpus = 2\n[images.go]\ncpus = 6\n");
        let settings = resolve(&images, none()).unwrap();
        assert_eq!((settings.cpus, settings.memory), (2, ByteSize::gib(2)));
        let cli = Resources {
            cpus: None,
            memory: Some(ByteSize::gib(1)),
        };
        assert_eq!(
            resolve(&images, cli).unwrap(),
            ProvisionSettings {
                cpus: 2,
                memory: ByteSize::gib(1)
            }
        );

        assert!(resolve("[images.rust]\ncpus = 0", none()).is_err());
        assert!(resolve("[images.rust]\nmemory = \"256M\"", none()).is_err());

        // The image's other settings are only for its VMs, where these would
        // be errors.
        let vms_only = "[images.rust]\ndisk-size = \"4G\"\nmounts = [\"/not-here\"]\n";
        assert_eq!(resolve(vms_only, none()).unwrap(), defaults);
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::parse("cpu = 4").is_err());
        assert!(Config::parse("[projects.\"/x\"]\nram = \"4G\"").is_err());
        assert!(Config::parse("[images.rust]\nram = \"4G\"").is_err());
        let err = Config::parse("[images.rust]\nimage = \"go\"").unwrap_err();
        let err = err.to_string();
        assert!(err.contains("[images.rust] can't set `image`"), "{err}");
    }

    struct Fixture {
        dir: PathBuf,
        paths: Paths,
        project: Project,
        _temp: TempDir,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let temp = TempDir::new(name);
            let dir = temp.path().to_path_buf();
            fs::create_dir_all(dir.join("home/extra")).unwrap();
            fs::create_dir_all(dir.join("proj")).unwrap();
            let paths = Paths::new(dir.join("home"));
            let project = Project::at(&dir.join("proj")).unwrap();
            Self {
                dir,
                paths,
                project,
                _temp: temp,
            }
        }
    }

    #[test]
    fn merges_layers() {
        let fx = Fixture::new("merge");
        let config = Config::parse(&format!(
            r#"
            cpus = 1
            memory = "2G"
            mounts = ["~/extra"]
            read-only = true

            network-allow = ["host:11434", "10.0.0.0/8"]

            [projects."{}"]
            memory = "3G"
            expose-git = true
            network = "none"
            network-allow = ["10.0.0.0/8", "host"]
            "#,
            fx.project.root.display()
        ))
        .unwrap();
        let cli = Settings {
            memory: Some(ByteSize::gib(1)),
            mounts: vec!["proj:/data:rw".parse().unwrap()],
            network_allow: vec!["[fd00::1]:80".parse().unwrap()],
            ..Settings::default()
        };

        let vm = config
            .resolve(&fx.paths, &fx.project, &cli, &fx.dir, false)
            .unwrap();
        assert_eq!(vm.cpus, 1);
        assert_eq!(vm.memory, ByteSize::gib(1));
        assert_eq!(vm.disk_size, DEFAULT_DISK_SIZE);
        assert_eq!(vm.expose_git, GitAccess::ReadWrite);
        // A later layer hides it again.
        let hide = Settings {
            expose_git: Some(GitAccess::Hidden),
            ..Settings::default()
        };
        let hidden = config.resolve(&fx.paths, &fx.project, &hide, &fx.dir, false);
        assert_eq!(hidden.unwrap().expose_git, GitAccess::Hidden);
        assert_eq!(vm.image, None);
        assert_eq!(vm.network.mode, Mode::Offline);
        // In layer order, each once.
        let allow: Vec<_> = vm.network.allow.iter().map(Allow::to_string).collect();
        assert_eq!(allow, ["host:11434", "10.0.0.0/8", "host", "[fd00::1]:80"]);
        let mounts: Vec<_> = vm
            .mounts
            .iter()
            .map(|m| (m.host.clone(), m.guest.clone(), m.read_only))
            .collect();
        assert_eq!(
            mounts,
            [
                (
                    fx.project.root.clone(),
                    PathBuf::from("/home/dev/proj"),
                    true
                ),
                (fx.dir.join("home/extra"), PathBuf::from("/mnt/extra"), true),
                (fx.dir.join("proj"), PathBuf::from("/data"), false),
            ]
        );
    }

    #[test]
    fn resolves_images() {
        let fx = Fixture::new("chosen-images");
        let image = |name: &str| Some(name.parse::<ImageName>().unwrap());
        let project =
            |settings: &str| format!("[projects.\"{}\"]\n{settings}\n", fx.project.root.display());
        let resolve = |config: &str, cli: Option<&str>| {
            let config = Config::parse(config).unwrap();
            let cli = Settings {
                image: cli.and_then(image),
                ..Settings::default()
            };
            let vm = config
                .resolve(&fx.paths, &fx.project, &cli, &fx.dir, false)
                .unwrap();
            if cli.image.is_none() {
                assert_eq!(
                    config.resolve_image(&fx.paths, &fx.project).unwrap(),
                    vm.image
                );
            }
            vm.image
        };

        assert_eq!(resolve("", None), None);
        assert_eq!(resolve("image = \"go\"", None), image("go"));
        let both = format!("image = \"go\"\n{}", project("image = \"rust\""));
        assert_eq!(resolve(&both, None), image("rust"));
        assert_eq!(resolve(&both, Some("zig")), image("zig"));
        // A project table without an image keeps the top-level one.
        let other = format!("image = \"go\"\n{}", project("cpus = 3"));
        assert_eq!(resolve(&other, None), image("go"));

        let config = Config::parse(&format!("[images.a]\n{}", project("image = \"b\""))).unwrap();
        let named: Vec<_> = config.images().map(ImageName::as_str).collect();
        assert_eq!(named, ["a", "b"]);
    }

    #[test]
    fn resolves_image_resources() {
        let fx = Fixture::new("image-resources");
        let resolve = |config: &str, cli: Settings| {
            let vm = Config::parse(config)
                .unwrap()
                .resolve(&fx.paths, &fx.project, &cli, &fx.dir, false)
                .unwrap();
            (vm.cpus, vm.memory)
        };
        let none = Settings::default;
        let images = "cpus = 1\nmemory = \"2G\"\n\
                      [images.default]\ncpus = 3\n\
                      [images.rust]\ncpus = 2\nmemory = \"6G\"\n";
        // Without a choice, and without a VM, it's the default image.
        assert_eq!(resolve(images, none()), (3, ByteSize::gib(2)));
        let rust = Settings {
            image: Some("rust".parse().unwrap()),
            ..Settings::default()
        };
        assert_eq!(resolve(images, rust.clone()), (2, ByteSize::gib(6)));

        // The project's table and the flags rank above the image's.
        let project = format!(
            "image = \"rust\"\n{images}[projects.\"{}\"]\ncpus = 3\n",
            fx.project.root.display()
        );
        assert_eq!(resolve(&project, none()), (3, ByteSize::gib(6)));
        let cli = Settings {
            memory: Some(ByteSize::gib(1)),
            ..rust
        };
        assert_eq!(resolve(&project, cli), (3, ByteSize::gib(1)));
    }

    #[test]
    fn images_take_every_other_setting() {
        let fx = Fixture::new("image-settings");
        let resolve = |config: &str| {
            Config::parse(config)
                .unwrap()
                .resolve(&fx.paths, &fx.project, &Settings::default(), &fx.dir, false)
                .unwrap()
        };
        let config = r#"
            image = "rust"
            disk-size = "20G"
            banner = true
            network = "open"
            network-allow = ["host:1"]
            mounts = ["~/extra:/top"]

            [images.rust]
            disk-size = "30G"
            read-only = true
            expose-git = "read-only"
            banner = false
            network = "none"
            network-allow = ["host:2"]
            mounts = ["~/extra:/image"]

            [images.go]
            disk-size = "40G"
            mounts = ["~/extra:/go"]
            "#;
        let allow =
            |vm: &VmSettings| -> Vec<_> { vm.network.allow.iter().map(Allow::to_string).collect() };
        let guests = |vm: &VmSettings| -> Vec<_> {
            vm.mounts[1..].iter().map(|m| m.guest.clone()).collect()
        };

        let vm = resolve(config);
        assert_eq!(vm.disk_size, ByteSize::gib(30));
        assert!(vm.project().read_only);
        assert_eq!(vm.expose_git, GitAccess::ReadOnly);
        assert!(!vm.banner);
        assert_eq!(vm.network.mode, Mode::Offline);
        assert_eq!(allow(&vm), ["host:1", "host:2"]);
        assert_eq!(guests(&vm), ["/top", "/image"].map(PathBuf::from));

        // The project's table ranks above the image's.
        let vm = resolve(&format!(
            "{config}\n[projects.\"{}\"]\ndisk-size = \"50G\"\nread-only = false\n\
             expose-git = false\nbanner = true\nnetwork = \"internet\"\n\
             network-allow = [\"host:3\"]\nmounts = [\"~/extra:/project\"]\n",
            fx.project.root.display()
        ));
        assert_eq!(vm.disk_size, ByteSize::gib(50));
        assert!(!vm.project().read_only);
        assert_eq!(vm.expose_git, GitAccess::Hidden);
        assert!(vm.banner);
        assert_eq!(vm.network.mode, Mode::Internet);
        assert_eq!(allow(&vm), ["host:1", "host:2", "host:3"]);
        assert_eq!(
            guests(&vm),
            ["/top", "/image", "/project"].map(PathBuf::from)
        );
    }

    #[test]
    fn resolves_resources_of_the_vm_image() {
        let fx = Fixture::new("vm-image-resources");
        let vm = project_vm::dir(&fx.paths, &fx.project);
        fs::create_dir_all(vm.path()).unwrap();
        fs::write(
            vm.metadata(),
            "project_path = \"/p\"\nimage = \"rust\"\nbase_revision = 8\n",
        )
        .unwrap();
        let vm = Config::parse("[images.rust]\ncpus = 3\n")
            .unwrap()
            .resolve(&fx.paths, &fx.project, &Settings::default(), &fx.dir, false)
            .unwrap();
        assert_eq!(vm.cpus, 3);
        assert_eq!(vm.image, None);
    }

    #[test]
    fn adds_mounts_from_custom_scripts() {
        let fx = Fixture::new("resolve-script-mounts");
        let rust = "rust".parse().unwrap();
        // What the scripts asked for when the image was built, not what
        // they ask for now.
        let marker = provision::marker(&fx.paths, &rust);
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(
            marker,
            format!(
                "revision = {}\ncustom_scripts = []\nbuilt = 1\n\
                 [[mounts]]\nscript = \"images/rust.sh\"\n\
                 mount = \"~/extra:/home/dev/.cargo/registry:ro\"\n\
                 [[mounts]]\nscript = \"tool.sh\"\nmount = \"~/not-here:ro\"\n",
                provision::BASE_REVISION
            ),
        )
        .unwrap();
        let image_file = fx.paths.image_file(&rust);
        fs::create_dir_all(image_file.parent().unwrap()).unwrap();
        fs::write(image_file, "# sendit-mount: ~/extra:/later\n").unwrap();
        let resolve = |config: &str| {
            let cli = Settings {
                mounts: vec!["proj:/data".parse().unwrap()],
                ..Settings::default()
            };
            let vm = Config::parse(config)
                .unwrap()
                .resolve(&fx.paths, &fx.project, &cli, &fx.dir, false)
                .unwrap();
            let guests: Vec<_> = vm.mounts[1..].iter().map(|m| m.guest.clone()).collect();
            guests
        };

        // Only VMs made from the image get them, ranked between the
        // top-level mounts and the image table's, and without the missing one.
        assert_eq!(resolve(""), [PathBuf::from("/data")]);
        let config = format!(
            "image = \"rust\"\nmounts = [\"~/extra:/top\"]\n\
             [images.rust]\nmounts = [\"~/extra:/image\"]\n\
             [projects.\"{}\"]\nmounts = [\"~/extra:/project\"]\n",
            fx.project.root.display()
        );
        assert_eq!(
            resolve(&config),
            [
                "/top",
                "/home/dev/.cargo/registry",
                "/image",
                "/project",
                "/data"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn validates_settings() {
        let fx = Fixture::new("validate");
        let resolve = |config: &str, cli: Settings| {
            Config::parse(config)
                .unwrap()
                .resolve(&fx.paths, &fx.project, &cli, &fx.dir, false)
        };

        let defaults = resolve("", Settings::default()).unwrap();
        assert_eq!(defaults.network.mode, Mode::Internet);
        assert!(defaults.network.allow.is_empty());
        assert!(resolve("cpus = 0", Settings::default()).is_err());
        assert!(resolve("memory = \"256M\"", Settings::default()).is_err());
        assert!(resolve("disk-size = \"4G\"", Settings::default()).is_err());
        // Relative host paths are only allowed on the command line.
        assert!(resolve("mounts = [\"proj\"]", Settings::default()).is_err());
        // Guest paths must be absolute, and may not collide.
        let cli = |spec: &str| Settings {
            mounts: vec![spec.parse().unwrap()],
            ..Settings::default()
        };
        assert!(resolve("", cli("proj:data")).is_err());
        assert!(resolve("", cli("proj:/")).is_err());
        assert!(resolve("", cli("proj:/home/dev/proj")).is_err());
        assert!(resolve("", cli("missing:/data")).is_err());
        assert!(resolve("", cli("proj:/mnt/a\nhide /")).is_err());
        assert!(resolve("", cli("proj:/mnt/a ")).is_err());
    }

    #[test]
    fn worktrees_fall_back_to_the_main_worktree_table() {
        let fx = Fixture::new("worktree-table");
        let (main, wt) = worktree::layout(&fx.dir);
        let wt = Project::at(&wt).unwrap();
        let resolve = |config: &str| {
            Config::parse(config)
                .unwrap()
                .resolve(&fx.paths, &wt, &Settings::default(), &fx.dir, false)
                .unwrap()
        };
        let main_table = format!("[projects.\"{}\"]\ncpus = 1\n", main.display());
        assert_eq!(resolve(&main_table).cpus, 1);
        let own_table = format!("[projects.\"{}\"]\ncpus = 2\n", wt.root.display());
        assert_eq!(resolve(&(main_table + &own_table)).cpus, 2);
    }

    #[test]
    fn worktree_subdirectories_fall_back_to_the_main_worktree_table() {
        let fx = Fixture::new("worktree-sub-table");
        let (main, wt) = worktree::layout(&fx.dir);
        let wt = wt.join("proj");
        fs::create_dir(&wt).unwrap();
        let wt = Project::at(&wt).unwrap();
        let resolve = |config: &str| {
            Config::parse(config)
                .unwrap()
                .resolve(&fx.paths, &wt, &Settings::default(), &fx.dir, false)
                .unwrap()
        };
        // Even without the subdirectory in the main worktree.
        let table = format!("[projects.\"{}\"]\ncpus = 1\n", main.join("proj").display());
        assert_eq!(resolve(&table).cpus, 1);
        // Not the table of the repository's root.
        let root_table = format!("[projects.\"{}\"]\ncpus = 3\n", main.display());
        assert_eq!(resolve(&root_table).cpus, DEFAULT_CPUS);
    }

    #[test]
    fn rejects_duplicate_project_tables() {
        let fx = Fixture::new("duplicate");
        let config = Config::parse(&format!(
            "[projects.\"{}\"]\ncpus = 1\n[projects.\"{}/../proj\"]\ncpus = 2\n",
            fx.project.root.display(),
            fx.project.root.display()
        ))
        .unwrap();
        let error = config
            .resolve(&fx.paths, &fx.project, &Settings::default(), &fx.dir, false)
            .unwrap_err();
        assert!(error.to_string().contains("both configure"), "{error}");
    }
}
