//! Linked git worktrees, whose VMs start as copies of the VM of their main
//! worktree: recognizing them, and making them for `sendit run --worktree`.
//!
//! A linked worktree's `.git` is a file, `gitdir: <main>/.git/worktrees/<name>`,
//! and that directory's `gitdir` file points back at the worktree's `.git`.
//! Either may hold a path relative to its own directory
//! (`worktree.useRelativePaths`).
//!
//! The worktree's `.git` is shared with its VM, which can rewrite it when
//! `.git` is exposed read-write, or create one where there is none. Trusted
//! alone, it would let a VM name any other project as its main worktree,
//! and get a copy of that project's VM on its next creation. The back link
//! lives in the main worktree's `.git`, which the VM can change only when
//! that is its own repository, so both must agree.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::util;

/// The most of a link file that is read; a VM could make `.git` huge.
const MAX_LINK_FILE: u64 = 4096;

/// The counterpart of `root` in its main worktree, as `linked_worktree`
/// finds it.
pub fn main_worktree(root: &Path) -> Option<PathBuf> {
    linked_worktree(root).map(|(main, _)| main)
}

/// The counterpart of `root`, a canonical path, in its main worktree, and
/// the top of the linked worktree `root` is in, if `root` is in a linked
/// worktree of a non-bare repository that isn't inside the main worktree.
/// The counterpart is the main worktree itself for the linked one, and the
/// same subdirectory for one of its subdirectories, as in a monorepo. That
/// subdirectory needn't exist in the main worktree.
pub fn linked_worktree(root: &Path) -> Option<(PathBuf, &Path)> {
    // The innermost `.git` is the repository's, as for git.
    let top = root
        .ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())?;
    let dot_git = top.join(".git");
    let gitdir = read_link(&dot_git, "gitdir: ")?;
    let worktrees = gitdir.parent()?;
    let common = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || common.file_name()? != ".git" {
        return None;
    }
    let main = common.parent()?;
    // A main worktree inside the linked one would be the VM's own doing.
    if main.starts_with(top) || read_link(&gitdir.join("gitdir"), "")? != dot_git {
        return None;
    }
    let sub = root.strip_prefix(top).ok()?;
    let main = if sub.as_os_str().is_empty() {
        main.to_path_buf()
    } else {
        main.join(sub)
    };
    Some((main, top))
}

/// The git metadata of a linked worktree, as its VM shares it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedGit {
    /// The repository's common directory, the main worktree's `.git`.
    pub common: PathBuf,
    /// The worktree's directory in `<common>/worktrees/`.
    pub id: String,
}

/// The git metadata of `root` if it is the top of a linked worktree, as
/// `linked_worktree` checks it, not a subdirectory of one: git in the VM
/// finds the repository through the project's own `.git` only.
pub fn linked_git(root: &Path) -> Option<LinkedGit> {
    let (_, top) = linked_worktree(root)?;
    if top != root {
        return None;
    }
    let gitdir = read_link(&root.join(".git"), "gitdir: ")?;
    let common = gitdir.parent()?.parent()?.to_path_buf();
    let id = gitdir.file_name()?.to_str()?.to_string();
    // As git names them; the guest's mount manifest is line-based and
    // space-separated.
    valid_id(&id).then_some(LinkedGit { common, id })
}

/// Whether `id`, a worktree's directory in `<common>/worktrees/`, fits the
/// guest's line-based, space-separated mount manifest. git makes ids from
/// the worktree's folder, without spaces but e.g. with umlauts. The
/// guest's mount script checks the same.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && !id
            .chars()
            .any(|c| c == '/' || c.is_whitespace() || c.is_control())
}

/// The canonical directory that `dot_git`, a `.git` directory, symlink or
/// file, leads to, if it does by a relative path, which git in a VM that
/// shares the directories on the way can follow too.
pub fn relative_repository(dot_git: &Path) -> Option<PathBuf> {
    let metadata = fs::symlink_metadata(dot_git).ok()?;
    if metadata.is_file() {
        if Path::new(&link_text(dot_git, "gitdir: ")?).is_absolute() {
            return None;
        }
        read_link(dot_git, "gitdir: ")
    } else {
        if metadata.is_symlink() && fs::read_link(dot_git).ok()?.is_absolute() {
            return None;
        }
        dot_git.canonicalize().ok()
    }
}

/// The git directories that git on the Mac may use in `root` or one of the
/// directories above it, inner ones first: each `.git` on the way up, and
/// for a `.git` file, as in a linked worktree or a submodule, the common
/// directory of the directory it points to, e.g. the main worktree's
/// `.git`, then that directory itself. The common one comes first so that
/// a share of the main worktree is said to contain its `.git`. Only those
/// that exist.
pub fn git_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in root.ancestors() {
        let dot_git = dir.join(".git");
        if fs::symlink_metadata(&dot_git).is_err() {
            continue;
        }
        dirs.push(dot_git.clone());
        if let Some(gitdir) = read_link(&dot_git, "gitdir: ") {
            if let Some(common) = read_link(&gitdir.join("commondir"), "") {
                dirs.push(common);
            }
            dirs.push(gitdir);
        }
    }
    dirs
}

/// The counterpart of `dir` in the worktree of `branch` in the git
/// repository at `dir`: the worktree itself, or for a subdirectory of the
/// repository, as in a monorepo, the same one in the worktree. The
/// worktree is made if needed: see `open_worktree`.
pub fn open(dir: &Path, branch: &str, from: Option<&str>, path: Option<&Path>) -> Result<PathBuf> {
    let sub = git(dir, &["rev-parse", "--show-prefix"])
        .with_context(|| format!("finding the git repository of {}", dir.display()))?;
    let worktree = open_worktree(dir, branch, from, path)?;
    if sub.is_empty() {
        return Ok(worktree);
    }
    let sub = PathBuf::from(OsString::from_vec(sub));
    let project = worktree.join(&sub);
    ensure!(
        project.is_dir(),
        "{} is not in the worktree of {branch}, {}",
        sub.display(),
        worktree.display()
    );
    Ok(project.canonicalize()?)
}

/// The worktree of `branch` in the git repository at `dir`, made if
/// needed: the one `branch` is checked out in, else a new one at `path`,
/// by default `<main>.worktrees/<branch>` next to the main worktree. A new
/// branch starts at `from`, else HEAD; one that only a single remote has
/// tracks it, as with `git checkout`, and one that several remotes have
/// needs `from` to pick one.
fn open_worktree(
    dir: &Path,
    branch: &str,
    from: Option<&str>,
    path: Option<&Path>,
) -> Result<PathBuf> {
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(OsString::from_vec(top)).canonicalize()?;
    let main = if top.join(".git").is_dir() {
        top
    } else {
        main_worktree(&top)
            .with_context(|| format!("can't find the main worktree of {}", top.display()))?
    };
    git(&main, &["check-ref-format", "--branch", branch])
        .with_context(|| format!("{branch:?} is not a valid branch name"))?;
    let exists = |what: &str| format!("{branch} {what}; --from only applies to new branches");

    let list = git(&main, &["worktree", "list", "--porcelain"])?;
    if let Some(existing) = worktree_of(&String::from_utf8_lossy(&list), branch) {
        ensure!(from.is_none(), "{}", exists("is checked out already"));
        ensure!(
            existing.exists(),
            "the worktree of {branch}, {}, is gone; `git worktree prune` forgets it",
            existing.display()
        );
        let existing = existing.canonicalize()?;
        if let Some(path) = path {
            ensure!(
                path.canonicalize().ok().as_ref() == Some(&existing),
                "{branch} is checked out in {} already",
                existing.display()
            );
        }
        eprintln!("Using the worktree of {branch} in {}", existing.display());
        return Ok(existing);
    }

    let path = match path {
        Some(path) => std::path::absolute(path)?,
        None => default_path(&main, branch),
    };
    let local = git(
        &main,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok();
    let remotes = git(
        &main,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("refs/remotes/*/{branch}"),
        ],
    )?;
    let remotes = remotes
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .count();
    let mut add = Command::new("git");
    add.arg("-C").arg(&main).args(["worktree", "add"]);
    if local {
        ensure!(from.is_none(), "{}", exists("exists already"));
        add.arg(&path).arg(branch);
    } else if remotes > 0 && from.is_none() {
        // A new branch from HEAD would hardly be what was meant.
        ensure!(
            remotes == 1,
            "{branch} is a branch of several remotes; pick one with --from <remote>/{branch}"
        );
        add.arg(&path).arg(branch);
    } else {
        add.args(["-b", branch]).arg(&path).args(from);
    }
    // Its report goes with sendit's own: stdout is the command's.
    util::run(add.stdout(std::io::stderr()))?;
    Ok(path.canonicalize()?)
}

/// `<main>.worktrees/<branch>` next to the main worktree, with each `/` of
/// the branch name replaced by `-`: the folder name also goes into the
/// VM's name, e.g. `send-it-feature-x`.
fn default_path(main: &Path, branch: &str) -> PathBuf {
    let name = main
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or("root".into());
    let parent = main.parent().unwrap_or(main);
    parent
        .join(format!("{name}.worktrees"))
        .join(branch.replace('/', "-"))
}

/// The worktree that `branch` is checked out in, from the output of
/// `git worktree list --porcelain`.
fn worktree_of(list: &str, branch: &str) -> Option<PathBuf> {
    let wanted = format!("refs/heads/{branch}");
    let mut path = None;
    for line in list.lines() {
        if let Some(worktree) = line.strip_prefix("worktree ") {
            path = Some(worktree);
        } else if line.strip_prefix("branch ") == Some(&wanted) {
            return path.map(PathBuf::from);
        }
    }
    None
}

/// Runs git in `dir` and returns its output without the final newline.
fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut output = util::run_output(Command::new("git").arg("-C").arg(dir).args(args))?;
    if output.last() == Some(&b'\n') {
        output.pop();
    }
    Ok(output)
}

/// The canonical path in a one-line link file, after `prefix`. Relative
/// paths are relative to the file's directory.
fn read_link(file: &Path, prefix: &str) -> Option<PathBuf> {
    let target = link_text(file, prefix)?;
    file.parent()?.join(target).canonicalize().ok()
}

/// The path in a one-line link file, after `prefix`, as written.
fn link_text(file: &Path, prefix: &str) -> Option<String> {
    // Not a symlink, nor a FIFO, which would block the read.
    if !fs::symlink_metadata(file).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    File::open(file)
        .ok()?
        .take(MAX_LINK_FILE)
        .read_to_string(&mut text)
        .ok()?;
    let target = text.strip_prefix(prefix)?.trim_end_matches(['\n', '\r']);
    if target.is_empty() || target.contains('\n') {
        return None;
    }
    Some(target.to_string())
}

#[cfg(test)]
/// A main worktree at `<temp>/main` and the git metadata of a linked
/// worktree `wt` at `<temp>/wt`, as `git worktree add` leaves them.
pub fn layout(temp: &Path) -> (PathBuf, PathBuf) {
    let main = temp.join("main");
    let wt = temp.join("wt");
    let gitdir = main.join(".git/worktrees/wt");
    fs::create_dir_all(&gitdir).unwrap();
    fs::create_dir_all(&wt).unwrap();
    fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
    fs::write(
        gitdir.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
    fs::write(gitdir.join("commondir"), "../..\n").unwrap();
    (main, wt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;
    use std::process::Command;

    #[test]
    fn finds_the_main_worktree() {
        let temp = TempDir::new("worktree-main");
        let (main, wt) = layout(temp.path());
        assert_eq!(main_worktree(&wt), Some(main.clone()));
        assert_eq!(main_worktree(&main), None);
        assert_eq!(main_worktree(temp.path()), None);
    }

    #[test]
    fn finds_the_same_subdirectory_of_the_main_worktree() {
        let temp = TempDir::new("worktree-main-sub");
        let (main, wt) = layout(temp.path());
        let sub = wt.join("apps/web");
        fs::create_dir_all(&sub).unwrap();
        // Whether or not the main worktree has it.
        assert_eq!(main_worktree(&sub), Some(main.join("apps/web")));
        assert_eq!(
            linked_worktree(&sub),
            Some((main.join("apps/web"), wt.as_path()))
        );
        fs::create_dir_all(main.join("apps/web")).unwrap();
        assert_eq!(main_worktree(&main.join("apps/web")), None);

        // A repository of its own inside the worktree.
        let vendored = wt.join("vendor/lib");
        fs::create_dir_all(vendored.join(".git")).unwrap();
        assert_eq!(main_worktree(&vendored), None);
        fs::create_dir(vendored.join("src")).unwrap();
        assert_eq!(main_worktree(&vendored.join("src")), None);
    }

    #[test]
    fn follows_relative_links() {
        let temp = TempDir::new("worktree-relative");
        let (main, wt) = layout(temp.path());
        fs::write(wt.join(".git"), "gitdir: ../main/.git/worktrees/wt\n").unwrap();
        fs::write(
            main.join(".git/worktrees/wt/gitdir"),
            "../../../../wt/.git\n",
        )
        .unwrap();
        assert_eq!(main_worktree(&wt), Some(main));
    }

    #[test]
    fn needs_the_link_back() {
        let temp = TempDir::new("worktree-back-link");
        let (main, wt) = layout(temp.path());
        // Another directory claiming to be the worktree `wt`.
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::copy(wt.join(".git"), other.join(".git")).unwrap();
        assert_eq!(main_worktree(&other), None);

        fs::remove_file(main.join(".git/worktrees/wt/gitdir")).unwrap();
        assert_eq!(main_worktree(&wt), None);
    }

    #[test]
    fn ignores_what_only_the_project_vouches_for() {
        let temp = TempDir::new("worktree-inside");
        // A repository planted inside the project, linking back to it.
        let (_, wt) = layout(temp.path());
        let planted = wt.join("sub");
        let gitdir = planted.join(".git/worktrees/wt");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        fs::write(
            gitdir.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .unwrap();
        assert_eq!(main_worktree(&wt), None);
    }

    #[test]
    fn ignores_submodules() {
        let temp = TempDir::new("worktree-submodule");
        let modules = temp.path().join("super/.git/modules/sub");
        let sub = temp.path().join("super/sub");
        fs::create_dir_all(&modules).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".git"), format!("gitdir: {}\n", modules.display())).unwrap();
        assert_eq!(main_worktree(&sub), None);
    }

    /// Runs git in `dir` without the user's config, and checks it succeeds.
    fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// A repository at `<temp>/repo` with one commit.
    fn repo(temp: &Path) -> PathBuf {
        let repo = temp.join("repo");
        fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        let commit = ["-c", "user.name=t", "-c", "user.email=t@t", "commit"];
        git_in(
            &repo,
            &[&commit[..], &["-q", "--allow-empty", "-m", "t"]].concat(),
        );
        repo
    }

    #[test]
    fn understands_git() {
        let temp = TempDir::new("worktree-git");
        let repo = repo(temp.path());
        git_in(&repo, &["worktree", "add", "-q", "--detach", "../wt"]);
        assert_eq!(main_worktree(&temp.path().join("wt")), Some(repo));
    }

    #[test]
    fn finds_the_git_dirs_of_a_project() {
        let temp = TempDir::new("worktree-git-dirs");
        assert_eq!(git_dirs(temp.path()), Vec::<PathBuf>::new());

        // A subdirectory of a repository, as in a monorepo.
        let repo = repo(temp.path());
        let web = repo.join("apps/web");
        fs::create_dir_all(&web).unwrap();
        assert_eq!(git_dirs(&web), [repo.join(".git")]);

        // A linked worktree: its `.git` file, the main worktree's `.git`
        // and the worktree's directory in that.
        git_in(&repo, &["worktree", "add", "-q", "--detach", "../wt"]);
        let wt = temp.path().join("wt");
        assert_eq!(
            git_dirs(&wt),
            [
                wt.join(".git"),
                repo.join(".git"),
                repo.join(".git/worktrees/wt")
            ]
        );

        // A submodule, whose repository is in its superproject's `.git`,
        // which comes next anyway.
        let modules = repo.join(".git/modules/sub");
        let sub = repo.join("sub");
        fs::create_dir_all(&modules).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        assert_eq!(
            git_dirs(&sub),
            [sub.join(".git"), modules, repo.join(".git")]
        );
    }

    #[test]
    fn opens_worktrees_for_branches() {
        let temp = TempDir::new("worktree-open");
        let repo = repo(temp.path());
        let branch = |dir: &Path| git_in(dir, &["branch", "--show-current"]);

        // A new branch, next to the main worktree.
        let wt = open(&repo, "feature/x", None, None).unwrap();
        assert_eq!(wt, temp.path().join("repo.worktrees/feature-x"));
        assert_eq!(branch(&wt), "feature/x");
        // Its worktree, from the main worktree or the worktree itself.
        assert_eq!(open(&repo, "feature/x", None, None).unwrap(), wt);
        assert_eq!(open(&wt, "feature/x", None, Some(&wt)).unwrap(), wt);
        assert!(open(&repo, "feature/x", Some("HEAD"), None).is_err());
        assert!(open(&repo, "feature/x", None, Some(&temp.path().join("y"))).is_err());

        // An existing branch without a worktree.
        git_in(&repo, &["branch", "old"]);
        assert!(open(&repo, "old", Some("HEAD"), None).is_err());
        let old = open(&repo, "old", None, None).unwrap();
        assert_eq!(branch(&old), "old");

        // Elsewhere, from a given commit.
        let elsewhere = temp.path().join("elsewhere");
        assert_eq!(
            open(&repo, "new", Some("old"), Some(&elsewhere)).unwrap(),
            elsewhere
        );
        assert_eq!(branch(&elsewhere), "new");

        assert!(open(&repo, "a..b", None, None).is_err());
        assert!(open(temp.path(), "x", None, None).is_err());
    }

    #[test]
    fn opens_the_same_subdirectory_of_worktrees() {
        let temp = TempDir::new("worktree-open-sub");
        let repo = repo(temp.path());
        fs::create_dir_all(repo.join("apps/web")).unwrap();
        fs::write(repo.join("apps/web/file"), "").unwrap();
        git_in(&repo, &["add", "."]);
        let commit = ["-c", "user.name=t", "-c", "user.email=t@t", "commit"];
        git_in(&repo, &[&commit[..], &["-q", "-m", "web"]].concat());

        let web = open(&repo.join("apps/web"), "x", None, None).unwrap();
        let wt = temp.path().join("repo.worktrees/x");
        assert_eq!(web, wt.join("apps/web"));
        assert_eq!(main_worktree(&web), Some(repo.join("apps/web")));
        // And back, from the worktree's subdirectory or its root.
        assert_eq!(open(&web, "x", None, None).unwrap(), web);
        assert_eq!(
            open(&wt.join("apps"), "x", None, None).unwrap(),
            wt.join("apps")
        );
        assert_eq!(open(&repo, "x", None, None).unwrap(), wt);

        // A directory the branch doesn't have.
        fs::create_dir(repo.join("new")).unwrap();
        let error = open(&repo.join("new"), "x", None, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("new/ is not in the worktree of x"),
            "{error:#}"
        );
    }

    #[test]
    fn tracks_remote_branches() {
        let temp = TempDir::new("worktree-remote");
        let repo = repo(temp.path());
        let upstream = |dir: &Path| git_in(dir, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
        for remote in ["a", "b"] {
            git_in(&repo, &["remote", "add", remote, "/nonexistent"]);
        }
        git_in(&repo, &["update-ref", "refs/remotes/a/x", "HEAD"]);
        let x = open(&repo, "x", None, None).unwrap();
        assert_eq!(upstream(&x), "a/x");

        // Not guessing between remotes.
        git_in(&repo, &["update-ref", "refs/remotes/a/y", "HEAD"]);
        git_in(&repo, &["update-ref", "refs/remotes/b/y", "HEAD"]);
        let error = open(&repo, "y", None, None).unwrap_err();
        assert!(error.to_string().contains("--from <remote>/y"), "{error:#}");
        let y = open(&repo, "y", Some("b/y"), None).unwrap();
        assert_eq!(upstream(&y), "b/y");
    }

    #[test]
    fn finds_the_git_metadata_of_a_linked_worktree() {
        let temp = TempDir::new("worktree-linked-git");
        let (main, wt) = layout(temp.path());
        assert_eq!(
            linked_git(&wt),
            Some(LinkedGit {
                common: main.join(".git"),
                id: "wt".into()
            })
        );
        // Not for the main worktree, nor a subdirectory of the linked one.
        assert_eq!(linked_git(&main), None);
        let sub = wt.join("src");
        fs::create_dir(&sub).unwrap();
        assert_eq!(linked_git(&sub), None);

        assert!(valid_id("feature-x.2_b"));
        assert!(valid_id("über"));
        for id in ["", ".hidden", "a b", "a\tb", "a\nb"] {
            assert!(!valid_id(id), "{id:?}");
        }
    }

    #[test]
    fn finds_the_worktree_of_a_branch() {
        let list = "worktree /r\nHEAD 1\nbranch refs/heads/main\n\n\
                    worktree /r.worktrees/a-b\nHEAD 2\nbranch refs/heads/a/b\n\n\
                    worktree /d\nHEAD 3\ndetached\n";
        assert_eq!(
            worktree_of(list, "a/b"),
            Some(PathBuf::from("/r.worktrees/a-b"))
        );
        assert_eq!(worktree_of(list, "main"), Some(PathBuf::from("/r")));
        assert_eq!(worktree_of(list, "a"), None);
    }
}
