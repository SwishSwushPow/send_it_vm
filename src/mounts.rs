//! Turning the configured mounts into virtiofs shares, plus the manifest that
//! tells the guest where to mount them and which time zone to use.
//!
//! Every VM gets a read-only `sendit-meta` share holding the manifest, the
//! script that applies it (`assets/sendit-mounts.sh`), the login message,
//! and the VM's network rules with the script that applies them
//! (`assets/sendit-network.sh`, see `network`). The base image only knows
//! to mount that share and run the scripts, so the mount logic, the time
//! zone, the message and the network rules can change without
//! re-provisioning.
//!
//! Hiding `.git` keeps it out of reach of the guest user, which has no root
//! rights to unmount the mask. Only the host can become root in the guest
//! (`sendit ssh --root`). Read-only access to git keeps the mask and mounts
//! a read-only share of the repository over it, so the mask stays if that
//! fails. For a linked worktree, whose `.git` file points to the main
//! worktree's `.git` on the Mac, that share is the main worktree's `.git`,
//! and the guest masks the `.git` file with one that points to the share.

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::{GitAccess, VmSettings};
use crate::network;
use crate::worktree::{self, LinkedGit};

pub const META_TAG: &str = "sendit-meta";
const MOUNT_SCRIPT: &str = include_str!("assets/sendit-mounts.sh");
const NETWORK_SCRIPT: &str = include_str!("assets/sendit-network.sh");
const BANNER: &str = include_str!("assets/banner.txt");

/// The virtiofs tag of the shared git repository.
const GIT_TAG: &str = "git";
/// Where the guest mounts a linked worktree's common git directory, the
/// main worktree's `.git`: next to the meta share, out of the way of
/// configured mounts.
const LINKED_GIT_GUEST: &str = "/run/sendit/git";

/// The login message below the banner.
const MOTD: &str = "  Light and fast VMs. Your project is in your home directory.
  Logging out of the console (exit or Ctrl-D) shuts the VM down.
  There is no sudo here; for root, run `sendit ssh --root` on the host.

";

/// A host directory exposed to the guest under a virtiofs tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    pub tag: String,
    pub host: PathBuf,
    pub read_only: bool,
}

/// Writes the manifest, mount script, login message, network rules and
/// network script into `meta_dir` and returns all shares for the VM, the
/// meta share first. The network rules block the Mac's networks as they
/// are now (see `network::host_networks`).
pub fn prepare(settings: &VmSettings, meta_dir: &Path) -> Result<Vec<Share>> {
    fs::create_dir_all(meta_dir).with_context(|| format!("creating {}", meta_dir.display()))?;
    let git = Git::of(settings);
    fs::write(
        meta_dir.join("mounts"),
        manifest(settings, &git, host_timezone().as_deref()),
    )?;
    // Written even while `.git` is hidden: the VM's /etc/gitconfig keeps
    // including it once git was exposed.
    fs::write(
        meta_dir.join("gitconfig"),
        gitconfig(settings.expose_git, &settings.project().guest),
    )?;
    fs::write(meta_dir.join("mount.sh"), MOUNT_SCRIPT)?;
    fs::write(meta_dir.join("motd"), motd(settings))?;
    fs::write(
        meta_dir.join(network::RULESET_FILE),
        network::ruleset(&settings.network, &network::host_networks()),
    )?;
    fs::write(meta_dir.join("network.sh"), NETWORK_SCRIPT)?;
    Ok(shares(settings, &git, meta_dir))
}

/// Why git in the VM can't use the project's repository as `expose-git`
/// asks, if it can't.
pub fn git_limit(settings: &VmSettings) -> Option<&'static str> {
    let host = &settings.project().host;
    let dot_git = host.join(".git");
    let git = Git::of(settings);
    if settings.expose_git == GitAccess::Hidden {
        None
    } else if fs::symlink_metadata(&dot_git).is_err() {
        // In a subdirectory of the repository, as in a monorepo.
        (!worktree::git_dirs(host).is_empty())
            .then_some("the repository's .git is above the project, out of the VM's sight")
    } else if git == Git::Hidden {
        Some(
            "the project's .git is a symlink, or a file that isn't a linked worktree's, which can't be \
             shared read-only, so it is treated as with expose-git = false",
        )
    } else if git == Git::Exposed
        && !worktree::relative_repository(&dot_git).is_some_and(|r| r.starts_with(host))
    {
        // E.g. a submodule's, whose repository is in the superproject's
        // `.git`, or one that names the Mac's path of the project.
        Some(
            "the project's .git leads outside the project, or by a path on the Mac, where the VM \
             doesn't see the repository",
        )
    } else {
        None
    }
}

/// How the VM gets at the project's git repository.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Git {
    /// `<project>/.git` is masked with an empty read-only mount, if it
    /// exists. Also for read-only access to a `.git` that can't be shared
    /// read-only: a file that isn't a linked worktree's, e.g. a
    /// submodule's, which the VM could point elsewhere, or a symlink.
    Hidden,
    /// `<project>/.git` is part of the project share.
    Exposed,
    /// The `.git` directory, masked and then shared read-only on top.
    ReadOnly(PathBuf),
    /// A linked worktree: its `.git` file masked with one that points to
    /// the main worktree's `.git`, shared at `LINKED_GIT_GUEST`.
    Linked(LinkedGit),
}

impl Git {
    fn of(settings: &VmSettings) -> Self {
        let host = &settings.project().host;
        if settings.expose_git == GitAccess::Hidden {
            return Self::Hidden;
        }
        if let Some(linked) = worktree::linked_git(host) {
            return Self::Linked(linked);
        }
        let dot_git = host.join(".git");
        match settings.expose_git {
            GitAccess::ReadWrite => Self::Exposed,
            _ if fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_dir()) => {
                Self::ReadOnly(dot_git)
            }
            _ => Self::Hidden,
        }
    }

    /// The share of the repository, if it has one of its own.
    fn share(&self, access: GitAccess) -> Option<Share> {
        let (host, read_only) = match self {
            Self::ReadOnly(dot_git) => (dot_git.clone(), true),
            Self::Linked(linked) => (linked.common.clone(), access != GitAccess::ReadWrite),
            Self::Hidden | Self::Exposed => return None,
        };
        Some(Share {
            tag: GIT_TAG.into(),
            host,
            read_only,
        })
    }
}

/// Git settings for the VM, which its /etc/gitconfig includes. Empty while
/// `.git` is hidden.
///
/// Files in a share look owned by whoever asks, and for about a second
/// after root looked at them, by root: git would then refuse the
/// repository as someone else's. Trusted are only the shared repositories:
/// git running as root elsewhere keeps refusing those of the user. The stat data that git on the Mac keeps
/// in the index (inode, device, owner) never matches what the VM sees, so
/// every file would look changed and be read again on each `git status`.
/// Worktrees of the shared repository that the VM can't see, at paths
/// only the Mac has, would look gone, and `git gc` would delete their
/// metadata after three months.
fn gitconfig(access: GitAccess, project: &Path) -> String {
    let mut text = String::from("# Written by sendit on every boot.\n");
    if access != GitAccess::Hidden {
        // The project, repositories in it, e.g. submodules, and a linked
        // worktree's main `.git`.
        let project = project.display().to_string();
        text.push_str("[safe]\n");
        for dir in [&project, &format!("{project}/*"), LINKED_GIT_GUEST] {
            let quoted = dir.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(text, "\tdirectory = \"{quoted}\"");
        }
        text.push_str("[core]\n\tcheckStat = minimal\n");
    }
    if access == GitAccess::ReadWrite {
        text.push_str("[gc]\n\tworktreePruneExpire = never\n");
    }
    text
}

/// The virtiofs tag of `settings.mounts[i]`.
fn tag(i: usize) -> String {
    match i {
        0 => "project".into(),
        _ => format!("m{}", i - 1),
    }
}

fn shares(settings: &VmSettings, git: &Git, meta_dir: &Path) -> Vec<Share> {
    let meta = Share {
        tag: META_TAG.into(),
        host: meta_dir.to_path_buf(),
        read_only: true,
    };
    let mounts = settings.mounts.iter().enumerate().map(|(i, mount)| Share {
        tag: tag(i),
        host: mount.host.clone(),
        read_only: mount.read_only,
    });
    std::iter::once(meta)
        .chain(mounts)
        .chain(git.share(settings.expose_git))
        .collect()
}

/// The host's time zone as an IANA name such as `Europe/Berlin`, read from
/// the /etc/localtime symlink that macOS keeps pointing at the zone set in
/// System Settings. None if it can't be told, which leaves the guest on UTC.
fn host_timezone() -> Option<String> {
    timezone_name(&fs::read_link("/etc/localtime").ok()?)
}

/// The zone name in a link target such as
/// `/var/db/timezone/zoneinfo/Europe/Berlin`, if it looks like one: the guest
/// looks it up below /usr/share/zoneinfo as root.
fn timezone_name(target: &Path) -> Option<String> {
    let target = target.to_str()?;
    let (_, name) = target.rsplit_once("/zoneinfo/")?;
    let valid = !name.is_empty()
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_+-.".contains(c))
        });
    valid.then(|| name.to_string())
}

/// One line per action, applied in order:
/// `share <tag> <ro|rw> <guest path>`, `hide <guest path>`,
/// `gitfile <guest path> <gitdir>`, `worktrees <common> <id> <.git>`,
/// `gitconfig`, `workdir <guest path>` and `timezone <name>`.
/// `Config::resolve` has made sure the guest paths fit on a line.
fn manifest(settings: &VmSettings, git: &Git, timezone: Option<&str>) -> String {
    let mut text = String::from("# Generated by sendit; applied by mount.sh on boot.\n");
    for (i, mount) in settings.mounts.iter().enumerate() {
        let _ = writeln!(
            text,
            "share {} {} {}",
            tag(i),
            mount.mode(),
            mount.guest.display()
        );
    }
    let project = &settings.project().guest;
    let dot_git = project.join(".git");
    // Masked first, so that it stays masked if what goes on top fails.
    if *git != Git::Exposed {
        let _ = writeln!(text, "hide {}", dot_git.display());
    }
    if let Some(share) = git.share(settings.expose_git) {
        let mode = if share.read_only { "ro" } else { "rw" };
        match git {
            Git::Linked(linked) => {
                let _ = writeln!(text, "share {GIT_TAG} {mode} {LINKED_GIT_GUEST}");
                let _ = writeln!(
                    text,
                    "gitfile {} {LINKED_GIT_GUEST}/worktrees/{}",
                    dot_git.display(),
                    linked.id
                );
                let _ = writeln!(
                    text,
                    "worktrees {LINKED_GIT_GUEST} {} {}",
                    linked.id,
                    dot_git.display()
                );
            }
            _ => {
                let _ = writeln!(text, "share {GIT_TAG} {mode} {}", dot_git.display());
            }
        }
    }
    if settings.expose_git != GitAccess::Hidden {
        text.push_str("gitconfig\n");
    }
    let _ = writeln!(text, "workdir {}", project.display());
    if let Some(timezone) = timezone {
        let _ = writeln!(text, "timezone {timezone}");
    }
    text
}

/// The login message, which mount.sh installs as /etc/motd: the banner in
/// orange, unless turned off, then `MOTD`.
fn motd(settings: &VmSettings) -> String {
    if settings.banner {
        format!("\x1b[1;38;5;208m{BANNER}\x1b[0m{MOTD}")
    } else {
        // Apart from the kernel line the login shows before it.
        format!("\n{MOTD}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ByteSize, GUEST_USER, Mount};
    use crate::util::TempDir;

    fn settings(expose_git: GitAccess) -> VmSettings {
        let mount = |host: &str, guest: &str, read_only| Mount {
            host: host.into(),
            guest: guest.into(),
            read_only,
        };
        VmSettings {
            cpus: 1,
            memory: ByteSize::gib(1),
            disk_size: ByteSize::gib(8),
            mounts: vec![
                mount("/p", "/home/dev/p", false),
                mount("/data", "/mnt/my data", true),
                mount("/cache", "/home/dev/.cache", false),
            ],
            expose_git,
            banner: true,
            image: None,
            network: network::Network::default(),
        }
    }

    #[test]
    fn builds_shares_and_manifest() {
        let settings = settings(GitAccess::Hidden);
        let shares = shares(&settings, &Git::Hidden, Path::new("/vm/run/meta"));
        let tags: Vec<_> = shares.iter().map(|s| s.tag.as_str()).collect();
        assert_eq!(tags, ["sendit-meta", "project", "m0", "m1"]);
        assert!(shares[0].read_only);
        assert_eq!(shares[2].host, Path::new("/data"));
        assert!(shares[2].read_only);

        assert_eq!(
            manifest(&settings, &Git::Hidden, Some("Europe/Berlin")),
            "# Generated by sendit; applied by mount.sh on boot.\n\
             share project rw /home/dev/p\n\
             share m0 ro /mnt/my data\n\
             share m1 rw /home/dev/.cache\n\
             hide /home/dev/p/.git\n\
             workdir /home/dev/p\n\
             timezone Europe/Berlin\n"
        );
        assert!(!manifest(&settings, &Git::Hidden, None).contains("timezone"));
    }

    #[test]
    fn reads_the_timezone_from_the_link_target() {
        let name = |target: &str| timezone_name(Path::new(target));
        assert_eq!(
            name("/var/db/timezone/zoneinfo/Europe/Berlin").as_deref(),
            Some("Europe/Berlin")
        );
        assert_eq!(
            name("/usr/share/zoneinfo/America/Argentina/Buenos_Aires").as_deref(),
            Some("America/Argentina/Buenos_Aires")
        );
        assert_eq!(
            name("/var/db/timezone/zoneinfo/Etc/GMT+1").as_deref(),
            Some("Etc/GMT+1")
        );
        assert_eq!(
            name("/var/db/timezone/zoneinfo/UTC").as_deref(),
            Some("UTC")
        );
        assert_eq!(name("/var/db/timezone/zoneinfo/../../../etc/shadow"), None);
        assert_eq!(name("/var/db/timezone/zoneinfo/Europe/"), None);
        assert_eq!(name("/var/db/timezone/zoneinfo/Europe/Ber lin"), None);
        assert_eq!(name("/etc/localtime.bak"), None);
    }

    #[test]
    fn leaves_out_the_banner_on_request() {
        let mut settings = settings(GitAccess::Hidden);
        assert!(motd(&settings).contains(BANNER));
        settings.banner = false;
        assert!(!motd(&settings).contains(BANNER));
        assert!(motd(&settings).ends_with(MOTD));
    }

    /// The git lines of the manifest, and the git share, if any.
    fn git_parts(access: GitAccess, git: &Git) -> (String, Option<Share>) {
        let settings = settings(access);
        let text = manifest(&settings, git, None);
        let start = text.find("share m1").unwrap();
        let lines = text[start..]
            .lines()
            .skip(1)
            .filter(|line| !line.starts_with("workdir"))
            .map(|line| format!("{line}\n"))
            .collect();
        let share = shares(&settings, git, Path::new("/meta"))
            .into_iter()
            .find(|share| share.tag == GIT_TAG);
        (lines, share)
    }

    #[test]
    fn exposes_git_on_request() {
        let (lines, share) = git_parts(GitAccess::ReadWrite, &Git::Exposed);
        assert_eq!(lines, "gitconfig\n");
        assert_eq!(share, None);
    }

    #[test]
    fn shares_git_read_only_on_top_of_the_mask() {
        let git = Git::ReadOnly("/p/.git".into());
        let (lines, share) = git_parts(GitAccess::ReadOnly, &git);
        assert_eq!(
            lines,
            "hide /home/dev/p/.git\n\
             share git ro /home/dev/p/.git\n\
             gitconfig\n"
        );
        let share = share.unwrap();
        assert_eq!(share.host, Path::new("/p/.git"));
        assert!(share.read_only);
    }

    #[test]
    fn shares_a_linked_worktrees_repository() {
        let git = Git::Linked(LinkedGit {
            common: "/r/.git".into(),
            id: "feat".into(),
        });
        for (access, mode) in [(GitAccess::ReadOnly, "ro"), (GitAccess::ReadWrite, "rw")] {
            let (lines, share) = git_parts(access, &git);
            assert_eq!(
                lines,
                format!(
                    "hide /home/dev/p/.git\n\
                     share git {mode} /run/sendit/git\n\
                     gitfile /home/dev/p/.git /run/sendit/git/worktrees/feat\n\
                     worktrees /run/sendit/git feat /home/dev/p/.git\n\
                     gitconfig\n"
                )
            );
            let share = share.unwrap();
            assert_eq!(share.host, Path::new("/r/.git"));
            assert_eq!(share.read_only, mode == "ro");
        }
    }

    #[test]
    fn picks_how_to_share_git() {
        let temp = TempDir::new("mounts-git");
        let of = |access, project: &Path| {
            let mut settings = settings(access);
            settings.mounts[0].host = project.to_path_buf();
            Git::of(&settings)
        };
        use GitAccess::*;

        let (main, wt) = worktree::layout(temp.path());
        fs::create_dir(main.join(".git/objects")).unwrap();
        let linked = Git::Linked(worktree::linked_git(&wt).unwrap());
        assert_eq!(of(Hidden, &wt), Git::Hidden);
        assert_eq!(of(ReadOnly, &wt), linked);
        assert_eq!(of(ReadWrite, &wt), linked);

        assert_eq!(of(Hidden, &main), Git::Hidden);
        assert_eq!(of(ReadOnly, &main), Git::ReadOnly(main.join(".git")));
        assert_eq!(of(ReadWrite, &main), Git::Exposed);

        // A .git file that isn't a linked worktree's, which the VM could
        // point elsewhere, and a symlink, stay hidden for read-only access.
        let other = temp.path().join("other");
        fs::create_dir_all(other.join(".bare")).unwrap();
        fs::write(other.join(".git"), "gitdir: .bare\n").unwrap();
        assert_eq!(of(ReadOnly, &other), Git::Hidden);
        assert_eq!(of(ReadWrite, &other), Git::Exposed);
        fs::remove_file(other.join(".git")).unwrap();
        std::os::unix::fs::symlink(".bare", other.join(".git")).unwrap();
        assert_eq!(of(ReadOnly, &other), Git::Hidden);
        // As does a project without a .git of its own.
        assert_eq!(of(ReadOnly, &main.join(".git/objects")), Git::Hidden);
    }

    #[test]
    fn says_when_git_cant_be_shared_as_asked() {
        let temp = TempDir::new("mounts-git-limit");
        let limit = |access, project: &Path| {
            let mut settings = settings(access);
            settings.mounts[0].host = project.to_path_buf();
            git_limit(&settings)
        };
        let (main, _) = worktree::layout(temp.path());
        let sub = main.join("web");
        fs::create_dir(&sub).unwrap();
        assert_eq!(limit(GitAccess::ReadOnly, &main), None);
        assert_eq!(limit(GitAccess::Hidden, &sub), None);
        assert!(limit(GitAccess::ReadWrite, &sub).unwrap().contains("above"));

        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        // Not in a repository at all, as far as the test can tell: `temp`
        // may be in one.
        if worktree::git_dirs(&other).is_empty() {
            assert_eq!(limit(GitAccess::ReadOnly, &other), None);
        }
        fs::write(other.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert!(
            limit(GitAccess::ReadOnly, &other)
                .unwrap()
                .contains("= false")
        );
        assert!(
            limit(GitAccess::ReadWrite, &other)
                .unwrap()
                .contains("outside")
        );
        // Unless it leads into the project.
        fs::create_dir(other.join(".bare")).unwrap();
        fs::write(other.join(".git"), "gitdir: .bare\n").unwrap();
        assert_eq!(limit(GitAccess::ReadWrite, &other), None);
        fs::remove_file(other.join(".git")).unwrap();
        std::os::unix::fs::symlink(".bare", other.join(".git")).unwrap();
        assert_eq!(limit(GitAccess::ReadWrite, &other), None);
        fs::remove_file(other.join(".git")).unwrap();
        std::os::unix::fs::symlink(&main, other.join(".git")).unwrap();
        assert!(
            limit(GitAccess::ReadWrite, &other)
                .unwrap()
                .contains("outside")
        );
        // Into the project, but by the Mac's path.
        fs::remove_file(other.join(".git")).unwrap();
        std::os::unix::fs::symlink(other.join(".bare"), other.join(".git")).unwrap();
        assert!(limit(GitAccess::ReadWrite, &other).is_some());
        fs::remove_file(other.join(".git")).unwrap();
        let absolute = format!("gitdir: {}\n", other.join(".bare").display());
        fs::write(other.join(".git"), absolute).unwrap();
        assert!(limit(GitAccess::ReadWrite, &other).is_some());
        assert_eq!(limit(GitAccess::ReadWrite, &main), None);
    }

    #[test]
    fn configures_git_for_shared_repositories() {
        let project = Path::new("/home/dev/my \"app\"");
        let hidden = gitconfig(GitAccess::Hidden, project);
        assert!(!hidden.contains('['), "{hidden}");
        let read_only = gitconfig(GitAccess::ReadOnly, project);
        assert!(
            read_only.contains(
                "[safe]\n\
                 \tdirectory = \"/home/dev/my \\\"app\\\"\"\n\
                 \tdirectory = \"/home/dev/my \\\"app\\\"/*\"\n\
                 \tdirectory = \"/run/sendit/git\"\n"
            ),
            "{read_only}"
        );
        assert!(read_only.contains("checkStat = minimal"));
        assert!(!read_only.contains("worktreePruneExpire"));
        let read_write = gitconfig(GitAccess::ReadWrite, project);
        assert!(read_write.contains("worktreePruneExpire = never"));
    }

    #[test]
    fn script_understands_the_manifest() {
        assert!(MOUNT_SCRIPT.contains("share)"));
        assert!(MOUNT_SCRIPT.contains("hide)"));
        assert!(MOUNT_SCRIPT.contains("workdir)"));
        assert!(MOUNT_SCRIPT.contains("timezone)"));
        for kind in ["gitfile)", "worktrees)", "gitconfig)"] {
            assert!(MOUNT_SCRIPT.contains(kind), "{kind}");
        }
        assert!(MOUNT_SCRIPT.contains(&format!("\nuser={GUEST_USER}\n")));
    }
}
