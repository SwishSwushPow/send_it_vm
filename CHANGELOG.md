# Changelog

## 0.12.0 - 2026-12-16

### Added

- `expose-git = "read-only"`, or `sendit run --expose-git=read-only`, lets git in the VM read the project's repository but not change it: `git status`, `diff`, `log` and `blame` work, commits and branches fail, and the VM still changes the code, e.g. for an agent that should draw on the history but not commit. `true` and a bare `--expose-git` still share it read-write, and `--expose-git=false` hides it again where the config exposes it.
- Git works in a linked worktree's VM: with `expose-git` read-only or `true`, the VM shares the main worktree's `.git`, which holds the history, and the worktree's `.git` file in the VM points there. Before, git in it found no repository.
- `sendit run` and `sendit status` say when git in the VM can't use the repository as `expose-git` asks, e.g. for a project in a subdirectory of the repository, or a submodule's `.git` file with `"read-only"`.

### Changed

- A project table with `expose-git = true`, which the project's worktrees use too, now gives each worktree's VM the main worktree's `.git` read-write, with every branch, the hooks and the config.
- `sendit status` shows `.git` as `read-only` or `read-write` where it showed `visible`.
- `sendit run --expose-git true`, `false` or `read-only` is an error that asks for `--expose-git=VALUE`. Before, `true` and `false` ran as the command in the VM; with `--` before them, they still do.
- `provision-scripts/claude-md.sh` tells agents in the VM what hidden, read-only and read-write `.git` look like, so that a commit failing with "Read-only file system" isn't taken for a read-only project. Copy it to `~/.config/sendit/provision-scripts/` again.
- `[images.<name>]` takes every setting that the top level and `[projects."<path>"]` take, except `image`: besides `cpus` and `memory`, also `disk-size`, `mounts`, `read-only`, `expose-git`, `banner`, `network` and `network-allow`. They apply to the VMs made from the image; building it still uses only `cpus` and `memory`.

### Fixed

- With `expose-git` read-only or `true`, git in the VM no longer takes the repository for someone else's when the VM's root has just looked at it, nor reads every file again because the Mac's index doesn't match, and `git gc` there leaves the metadata of worktrees whose paths only the Mac has. The VM's `/etc/gitconfig` includes a few settings for that.

## 0.11.0 - 2026-11-12

### Added

- sendit's crate has a library too, `send_it_vm`, through which a desktop app can read the VMs, base images and configuration as data, and whether `sendit ssh-config` is set up. It exports only what reads; the app runs `sendit` for the rest. It is sendit's internals, not a stable API. `sendit list`, `images`, `status` and `prune` print the same as before.
- `sendit ssh-config` lets ssh, and the programs that use it, reach each running VM as `sendit-<name>`, e.g. `ssh sendit-my-app`, or in Rex, the host `ssh://sendit-my-app`. It writes a `Host sendit-*` block to `~/.cache/sendit/ssh/config` and asks to include it at the top of `~/.ssh/config`. For each connection, the block's ProxyCommand, `sendit ssh-proxy`, finds the VM by its name and connects to it as `sendit ssh` does, checking the VM's host key, so the block stays the same while VMs boot with other IP addresses, are renamed or reset.

### Changed

- **Breaking:** sendit no longer names VMs made before 0.10 by itself. Such a VM shows as `?` in `sendit list`, and `-n` and `ssh sendit-<name>` don't find it, until `sendit rename NEW` gives it a name; it still works from its project directory. VMs that sendit 0.10 has listed, looked up or run have their names already.
- **Breaking:** `provision-scripts/rex.sh` no longer needs Tailscale: it installs Rex and runs a Rex server as `dev` from boot, also while nobody is logged in, which Rex for Mac reaches over SSH as `ssh://sendit-<name>` after `sendit ssh-config`. To keep reaching the VM over your tailnet too, e.g. from Rex for iOS, call the new `provision-scripts/rex-tailscale.sh` instead, which calls `rex.sh` and `tailscale.sh` and sets up the login server and Tailscale Serve as `rex.sh` did. Copy both scripts to `~/.config/sendit/provision-scripts/`. Over either, `dev`'s server is the same one, now started by systemd (`rex.socket` and `rex.service`) instead of on the first connection.
- `SENDIT_VM_DIR` should name a folder that holds only sendit's VMs, since sendit excludes it from Time Machine backups as a whole. With anything else in it, every command warns and names what's there; move those things elsewhere and they are backed up again, as the exclusion is on the folder, not on them. sendit now creates the folder when it doesn't exist, as long as the folder it is in does. A folder under `/Volumes` on a drive that isn't connected is an error, also when it exists, since what is left there is on the Mac's own disk.
- `sendit run` for a git worktree whose main worktree's VM is running asks whether to start from the image before it asks about risky shares, and asks about shares once, for the build the new VM is really made from. It asked about the shares of the main worktree's VM's build first, then again if the image's latest build asked for others.
- `sendit run` says that the image is not provisioned yet, or outdated, before it asks about risky shares, so that you don't confirm shares for a VM it can't make.
- Only one sendit process at a time makes, runs, copies or deletes a VM: `sendit run` holds the VM's lock from before it decides whether to make the VM, also while it asks about it. Until the VM boots, the VM is "busy": a second `sendit run`, `ssh`, `stop` and `reset` say so instead of taking it for running, `sendit list` and `sendit status` show it as busy, and `sendit prune` skips it. Each VM's lock is now a file next to its directory, `.<project>_<uuid>.lock`, which stays when the VM is deleted. Stop running VMs before upgrading: this version doesn't see the locks of VMs started by earlier ones.

### Removed

- sendit no longer stops with an error while `~/.config/sendit/provision-scripts/` has subfolders, the layout before 0.8 that image files replaced. It ignores them, so move any scripts still in them up a level and call them from an image file.

### Fixed

- **Security:** `sendit run` shared the project's `.git` without a word through any other share that contained it, e.g. `mounts = ["~/Code"]`, though only the project's own share hides it. It now asks first, unless `.git` is exposed. The same goes for the repository that a project in one of its subfolders is in, and the one that a linked worktree's or submodule's `.git` file points to, also when that is in the project, e.g. a `.git` file that points to `.bare`.
- **Security:** VMs whose path has a space in it, e.g. with `SENDIT_VM_DIR` on a drive called "My Drive", didn't have their SSH host key stored or checked, since ssh split the path of their `known_hosts` file. A `%` or `${` in the paths of that file or of the SSH key was expanded by ssh too.
- Two `sendit run`s of a project started at the same time could both make its VM, and one could boot a disk that the other was still copying, e.g. with `SENDIT_VM_DIR` on another drive.
- `sendit run` while `sendit reset` deleted the VM could boot the disk being deleted.
- `sendit stop` at the same moment as another command checked the VM, e.g. `sendit list`, could take the stopped VM for running and signal the process of its last run, or whatever process had that PID since.
- Two `sendit run -d` of a project at the same time could both empty the VM's console log, and the one that lost then claimed that the VM had stopped.

## 0.10.0 - 2026-11-06

### Added

- Each VM has a name, so that you can reach it from any directory: `-n NAME` (`--name`) picks the project whose VM has that name, in place of `-C DIR`, e.g. `sendit -n my-app ssh` or `sendit stop -n my-app`, and works with every command that acts on a project; the others (`list`, `images`, `prune`, and `provision` with an image or `--all`) refuse it, so that e.g. `sendit -n my-app prune --all` doesn't delete every stopped VM. A new VM is named after its project's folder, lowercased with anything but letters and digits turned into dashes, and numbered (`my-app-2`) if another VM has that name; a git worktree's VM after its main worktree's VM and the worktree's folder, e.g. `my-app-feature-x`. VMs made by earlier versions get their name the first time a command shows or looks up names (`list`, `status`, `prune`, `-n`), or makes or runs a VM. By name, a VM is found even when its project directory is gone, e.g. for `sendit -n old-app reset`.
- `sendit rename NEW` renames the project's VM, also while it runs: up to 64 lowercase letters, digits and dashes, not starting with a dash.
- `network` in the config file, or `sendit run --network`, says what a VM may connect to: `internet`, the default, lets it reach the internet but not the local network, the Mac or other VMs; `none` nothing; `open` everything, as before. It blocks the private and special-purpose address ranges, IPv6's included, and the networks of the Mac's interfaces when the VM boots, also through NAT64. `network-allow` (or `--network-allow`) lets the VM connect to more anyway: `host[:PORT]` for the Mac, `ADDR[/LEN][:PORT]`, or for IPv6, `IPV6[/LEN]` or `[IPV6[/LEN]]:PORT`, e.g. `network-allow = ["host:11434"]`; entries from all layers are combined. Blocked TCP connections fail at once with "Connection refused". The rules only filter connections that the VM, or a container in it, opens through its network card: `sendit ssh`, servers in the VM that the Mac reaches, and Tailscale connections to it keep working. The VM applies them as root on every boot, and says on the console if it can't (for `run -d`, in its log); `sendit status` shows them, and for a running VM, the ones it started with if flags or a later change to the config file made them differ.

### Changed

- **Breaking:** VMs no longer reach the local network, the Mac or other VMs unless `network = "open"` or `network-allow` lets them; e.g. a service on the Mac at `host.sendit.internal` needs `network-allow = ["host:PORT"]`.
- `provision-scripts/helix.sh` installs Helix from its release build, with the grammars already compiled, instead of building it from source. It no longer runs `rust.sh`: an image file that relied on it for Rust has to list `rust.sh` itself.
- `provision-scripts/rex.sh` installs Rex from its now public package repository, without a token: its install script no longer accepts `--token`, so builds with the old `rex.sh` failed. `rex-secret.sh` is no longer needed; delete it from `~/.config/sendit/provision-scripts/`. It installs from the preview channel explicitly, since without one Rex's install script now falls back to snapshot builds, and checks that apt installed Rex rather than Debian's unrelated `rex` package.
- `sendit list` shows each VM's name in a new first column, `sendit status` in a `name` line, and `sendit prune` next to each VM it would delete. `sendit reset` names the VM it asks about.
- The commands sendit suggests for a VM, e.g. after `run -d`, in `status` and in errors about the VM, work where you ran sendit: outside the project directory, they pick the VM with `-n NAME`, or with `-C <path>` before it has a name, instead of a plain `sendit …` that would act on the project in the current directory. `run` tells you how to stop a worktree's running main VM by its name, too.

### Fixed

- When the VM fails to mount a shared directory, or to hide `.git`, it says so on the console. It only wrote that to its journal: what systemd took for the console isn't the one sendit shows.

### Base image

The base revision is now 11: rebuild images from 0.9.0 and earlier with `sendit provision --all`, then delete their VMs with `sendit prune --outdated`. Until then, sendit can't make VMs from the old images or run the VMs made from them.

- bash in the VM marks each prompt and command with OSC 133, so terminals such as Ghostty and Rex can jump between commands in the scrollback (Cmd+Up and Cmd+Down). Debian's bash doesn't, and Rex doesn't add the marks itself. Images get it when they are rebuilt with `sendit provision NAME --force`, and existing VMs when they are made again from such an image with `sendit reset`.
- Base images install nftables and load rules that let nothing out of the VM but DHCP before its network comes up; once it is up, the VM applies its own rules from sendit, and keeps the first ones if that fails.

## 0.9.0 - 2026-10-23

### Added

- `sendit run -d` (`--detach`) runs the VM in the background: sendit returns once the VM answers over SSH, `sendit ssh` reaches it and `sendit stop` shuts it down, and closing the terminal doesn't. Ctrl-C before then, or the VM not answering within two minutes, shuts it down again. Its console output goes to `run/console.log` in the VM's directory.
- Two example provisioning scripts: `provision-scripts/tailscale.sh` joins each VM to your tailnet on boot, as an ephemeral device named `sendit-<project>` with the tag `tag:sendit`, so your other devices can reach it, e.g. with Tailscale SSH as `dev`. It authenticates with an OAuth client secret that only root in the VM can read; the script describes the setup in the Tailscale admin console. `provision-scripts/rex.sh` installs Rex and serves it over HTTPS through Tailscale Serve, so Rex for Mac and the `rex` CLI on your other devices can reach the VM; logging in to the VM shows the address. It calls `tailscale.sh`.

### Changed

- `sendit run` and `sendit ssh` reject an option they don't know, e.g. a mistyped `sendit run --detatch`, instead of running it in the VM as the command. A command that starts with `-` goes after `--`. Options after the command's first word are still the command's.
- sendit makes `~/.cache/sendit/` and the VM directory (`~/.sendit/` or `$SENDIT_VM_DIR`) accessible only to you, on every run, so directories made by earlier versions are fixed too. Other users of the Mac could read them before: the base images, the VM disks, and the copies of the provisioning scripts that a build keeps, which hold whatever the scripts put there, secrets included.
- VM disks go through the Mac's file cache (Virtualization's `Cached` caching mode) instead of the mode Virtualization picks itself. With that one, VMs under memory pressure on the Mac lost writes to their memory, which crashed programs and the kernel, showed up as I/O errors and froze `sendit provision`; with this one, none have so far. UTM does the same for every Linux VM. It takes effect the next time a VM starts.

### Base image

- Base images boot the cloud image's kernel with 4 KiB pages again instead of Debian's kernel with 16 KiB pages (`linux-image-arm64-16k`): the disk caching mode above takes its place against the lost writes. Images get it when they are rebuilt with `sendit provision NAME --force`, and existing VMs when they are made again from such an image with `sendit reset`. Images that still boot the 16 KiB kernel keep working.
- The console no longer sometimes starts at 24×80 instead of the size of your terminal, until the window is resized. It happened when the VM was busy while booting, e.g. with other VMs running. Images get the fix when they are rebuilt with `sendit provision NAME --force`, and existing VMs when they are made again from such an image with `sendit reset`.

## 0.8.0 - 2026-10-17

### Added

- VMs swap to compressed memory (zram): up to half of their memory, compressed with zstd, which may itself take at most a quarter of it. A build that briefly needs more memory than the VM has slows down instead of being killed. Images get it when they are rebuilt with `sendit provision NAME --force`, and existing VMs when they are made again from such an image with `sendit reset`.
- `sendit status` tells when the project's VM was made from an earlier build of its image than the latest, and that `sendit reset` makes it again from the current one; for a worktree's VM that would be a copy of its main worktree's VM, also when that VM is, and that `sendit run --fresh` after the reset does. `sendit list` marks such VMs with "(earlier build)" after their image. Images record when they were built from now on, so this shows up for VMs made before the next build of their image.
- `sendit images --delete NAME` deletes a base image you no longer want, and the console log of its last build, also what a first build that failed left behind; repeat `--delete` for more images. The VMs made from it keep working; once one is reset, `sendit run` can't make it again from the image until `sendit provision NAME` builds it again. Its image file stays, and `sendit provision --all` builds the image again while it does or the config file names the image, and always for `default`; sendit says so after deleting it.
- An example provisioning script, `provision-scripts/claude-md.sh`, installs a `CLAUDE.md` that tells Claude Code about the VM: no sudo, the hidden `.git`, the host's name, and that the project runs on the Mac later. It goes to `/etc/claude-code/CLAUDE.md`, Claude Code's managed memory file, so a `~/.claude` shared from the Mac doesn't hide it and nothing in the VM can change it.

### Changed

- **Breaking:** each image with custom provisioning is defined by an image file, `~/.config/sendit/images/NAME.sh`. It is a bash script that calls the shared scripts in `~/.config/sendit/provision-scripts/` with `sendit-provision SCRIPT.sh`, in the order it needs them, and can run commands of its own in between. Shared scripts can call `sendit-provision` too, and each script runs at most once per build. The image file and the scripts run with `bash -e -o pipefail`, so a failing command, pipelines included, stops the script it's in, a failing script stops the build, and a script that fails also fails the build when the script that called it carries on, as does one still running when the image file ends, e.g. in the background. After each `sendit-provision`, the calling script reads `~/.profile` again, so its next commands see what the called script added, e.g. to the `PATH`. [`images/example.sh`](images/example.sh) is an example. An image file that is a symlink to nothing, e.g. into a dotfiles repository that isn't cloned yet, stops `sendit provision` instead of building the image without it, and `sendit status` and `sendit images` show an image built before the link was made as changed, not as provisioned; so does a mistake in the scripts, e.g. a call of a script that doesn't exist, a call with more than one script name, or a mount line sendit can't read.

  Scripts at the top level of `provision-scripts/` no longer run for every image, only when an image file calls them, and subfolders of `provision-scripts/` are no longer supported: sendit stops with an error while there is one. Without `images/default.sh`, the `default` image is the plain base image. To get the old behaviour back, move the scripts of each `provision-scripts/NAME/` to `provision-scripts/`, renaming those whose name a shared script has, and write `images/NAME.sh` to call them together with the shared scripts they didn't replace, in the order they ran before: by file name. For the `default` image, call the shared scripts from `images/default.sh`, e.g.:

  ```bash
  sendit-provision 00-rust.sh
  sendit-provision 01-helix.sh
  sendit-provision 10-claude-code.sh
  ```

  Images built with custom scripts show "custom scripts changed" once.
- **Breaking:** the directories that an image's scripts ask to share with `# sendit-mount:` lines are recorded when the image is built, and each VM keeps those of the build it was made from. Editing a mount line no longer changes the shares of existing VMs: it marks the image as changed, and takes effect with the next build, `sendit provision NAME --force`, for the VMs made after it; `sendit reset` remakes an existing one. A worktree's VM that is a copy of its main worktree's VM keeps that VM's, also when made again, unless `sendit run --fresh` makes it from the image. `sendit status` says when a VM shares what an earlier build asked for, and how to make it again from the current one. `run` and `status` no longer take shares from the scripts, nor fail on mistakes in them; `status` still tells when they changed. Images built before this share nothing for their scripts until they are rebuilt; VMs made before this share what the latest build of their image asked for.
- **Breaking:** building an image takes its CPUs and memory from the same places as the VMs made from it: the top-level keys, then its `[images.<name>]` table, then the flags of `sendit provision`. The `[provision]` and `[provision.<name>]` tables are gone; configs that have them must move their settings to `[images.<name>]`, or pass `--cpus` and `--memory` to `sendit provision` for a build that needs more.

### Removed

- sendit no longer reports its own status with the Program Status Protocol (OSC 7501), and no longer clears the records that programs in the VM left when it stops. The console still passes their reports through unchanged.

### Fixed

- `sendit run` also asks before sharing the target of a provisioning script or image file that is a symlink, e.g. into a dotfiles repository, even if the target doesn't exist yet, and of each symlink on the way to it, symlinked directories such as a linked `~/.config` included, also for sendit's own directories. Through them, the VM could change what runs with sudo in the next build of an image.
- `sendit run --worktree` in a subdirectory of a repository, as in a monorepo, boots the VM of the same subdirectory of the worktree instead of the worktree's root. That VM starts as a copy of the VM of the subdirectory in the main checkout, with its image, and uses its `[projects."<path>"]` table. A subdirectory of a linked worktree is recognized as one also without `--worktree`.

## 0.7.0 - 2026-10-09

### Added

- `sendit run <command>` boots the VM, runs the command over SSH once the VM answers, as `sendit ssh <command>` does, and shuts the VM down when it ends. sendit exits with the command's exit code, or with 128 plus the signal's number if `sendit stop`, Ctrl-C or a closed terminal stops the VM first. The console isn't shown then.
- `sendit run --worktree <branch>` checks out a branch in a new git worktree next to the main checkout, in `<repo>.worktrees/`, and boots its VM. `--from` sets where a new branch starts and `--worktree-path` where the worktree goes. For a branch that has a worktree already, it boots that one's VM.
- The VM of a linked git worktree starts as a copy of the main worktree's VM, if that has one and it is stopped, instead of the base image: with everything installed and cached there. While the main worktree's VM runs, `sendit run` asks whether to start from the base image instead.
- A linked git worktree without a `[projects."<path>"]` table of its own uses its main worktree's.
- `sendit status` shows which VM the project's VM is a copy of, or will be when `sendit run` creates it.

### Changed

- Commands given to `sendit ssh` run in a login shell, in the project directory, like an interactive session: they find what the provisioning scripts added to the PATH in `~/.profile`. In a terminal, they get one in the VM too, so interactive programs work.
- A boot removes the empty mount points of mounts the VM no longer has, e.g. after a mount was dropped from the config, or in a worktree's copy of its main worktree's VM, that VM's project directory.
- Answering no to one of sendit's questions, e.g. whether to share the home directory or to delete a VM, makes it exit with 1, as nothing was done.
- When the VM is already running, `sendit run` points to `sendit ssh`, or for `sendit run <command>`, to `sendit ssh <command>`, with `-C` if the project isn't the current directory.
- `sendit provision` rebuilds an image made by an older version of sendit without `--force`: VMs can't be made from it anymore. For an image whose custom scripts changed, it says so instead of only that the image is provisioned already.
- `sendit status` says that the VM was made from another image than the one chosen, or from an outdated base image, also while the VM runs.

### Fixed

- Two `sendit provision` running at once no longer break each other's images: the second one waits until the first is done. Building the same image twice at once could leave a base image behind that a provisioning VM was still writing to.
- `sendit stop` no longer signals whichever process now has the PID of the VM's last run while `sendit reset` or `prune` deletes the VM, or a git worktree's VM is copied from it.
- A crash or power cut during a VM's first boot can no longer leave its MAC address or machine identifier file empty, which kept the VM from starting again.
- `sendit run` reports that it failed to the terminal also when it fails before the VM starts, e.g. because the image isn't provisioned or the VM is already running.
- A failed `sendit provision` deletes the image it was building, which took up gigabytes in `~/.cache/sendit/images/` until the image was built again. The console log stays.
- A VM that fails to be created, e.g. for lack of space, no longer leaves a hidden partial copy in the VM directory that no command lists or deletes.

## 0.6.0 - 2026-10-09

### Added

- `sendit run --read-only`, or `read-only = true` in the config file, shares the project directory read-only. With `--expose-git`, `.git` is read-only too.
- `SENDIT_VM_DIR` keeps the project VMs in another directory instead of `~/.sendit`, e.g. on an external drive. See the README for its limits.
- Programs in the VM can report their status to the terminal with the Program Status Protocol (OSC 7501). The console already passed the reports through; sendit now clears the records they left when the VM stops.
- sendit reports its own status with the Program Status Protocol too: building base images (and whether they are ready or failed), waiting for an answer, waiting for `sendit stop`, and `sendit run` ending with an error. Terminals that support it can show this e.g. in a tab that isn't in front.

### Changed

- `disk-size` in the config file must be at least 16 GiB, the size of a base image's disk, instead of 8 GiB. A VM's disk can't shrink below its base image's, so smaller sizes only got a warning on every run.
- `sendit status` and `sendit run` describe a base image that needs building in the same words, e.g. "not provisioned yet; run `sendit provision`".

### Fixed

- A Ctrl-C or other signal that ended one VM no longer stops the next one as soon as it starts, e.g. the next image's VM in `sendit provision --all`. Between VMs, Ctrl-C ends sendit right away again.
- `sendit list`, `images` and `prune` only take directories named like a VM for VMs, so `sendit prune --all` leaves other folders in the VM directory alone. VMs of projects whose folder name starts with a dot are no longer skipped.
- When an SSH key is missing, `sendit ssh` says that the images need rebuilding and the VM a reset, not just `sendit provision --force`.
- On boot, the VM checks that each share and the `.git` mask landed where they belong, and undoes them otherwise: something writing to a shared directory meanwhile, such as another VM, could have swapped a folder on the way for a symlink.
- Mount points that the VM creates in the user's home are created as the user instead of by root and handed over, so a symlink swapped in on the way can't leave a folder owned by the user elsewhere, e.g. in `/etc`.
- `sendit provision` no longer hangs after a custom script ran out of memory. The out-of-memory killer took cloud-init down too, which then never powered the VM off; it now powers off on its own.

### Base image

The base revision is now 10: rebuild images from 0.5.0 with `sendit provision --all --force`, then delete their VMs with `sendit prune --outdated`. Until then, sendit can't make VMs from the old images or run the VMs made from them.

- Base images boot Debian's kernel with 16 KiB pages (`linux-image-arm64-16k`) instead of the cloud kernel with 4 KiB pages. Under memory pressure on the Mac, VMs running the cloud kernel lost writes to their memory, which crashed programs and the kernel and showed up as I/O errors; so far, none running the 16 KiB kernel have.
- Base images get a 16 GiB disk instead of 8 GiB, which leaves custom provisioning scripts more room.
- A root partition that fails to grow shows up as a failed `sendit-growfs` service instead of being ignored.
- The shares are mounted before cron and atd start, should a custom script install them, so that their jobs can't plant symlinks while the shares are mounted as root.

## 0.5.0 - 2026-10-02

### Added

- Custom provisioning scripts can ask for host directories to be shared with the VMs made from their image, with `# sendit-mount: HOST[:GUEST][:ro|rw]` lines in the comments at their top. A directory that doesn't exist on the Mac is left out with a notice.

### Changed

- Changing the comments at the top of a custom provisioning script, before its first command, no longer marks the images built with it as changed. Images built with custom scripts by earlier versions show up as changed once; `sendit provision NAME --force` rebuilds them.
- sendit excludes `~/.cache/sendit/` and `~/.sendit/` from Time Machine backups. Both hold only downloads, base images and VMs that sendit can make again, and every run of a VM made Time Machine copy its whole disk again. Files in a VM outside the project directory are no longer backed up.

### Fixed

- VMs use the host's time zone instead of UTC. sendit passes it on every boot, so existing VMs pick it up without rebuilding their image.

## 0.4.0 - 2026-09-30

### Added

- `sendit prune --outdated` also deletes VMs made from an outdated base image.
- `sendit prune --all` deletes every VM that isn't running.
- `banner = false` in the config file, or in a project's table, leaves the "Send It" banner out of the login message. The message now comes from the host on every boot, so existing VMs pick up the setting without rebuilding their image.

### Fixed

- A shutdown that the VM started itself, such as after `exit`, is forced off after 30 seconds, like one that sendit asked for.
- Logging out of the console no longer prints "The system will power off now!" after the shutdown message.
- Starting a VM scrolls earlier terminal output into the scrollback instead of clearing it.

### Base image

The base revision is now 9: rebuild images from 0.3.1 with `sendit provision --all --force`, then delete their VMs with `sendit prune --outdated`.

- Removed unattended-upgrades and the apt-daily timers. Upgrades running in the background could delay shutting down by up to 30 minutes; updates now come with a rebuilt image.
- Added cmake, unzip, jq, ripgrep, fd and htop.
- `sendit ssh --root` gets a coloured shell with a red prompt.

## 0.3.1 - 2026-09-28

### Fixed

- After provisioning, the cursor no longer jumps back up, letting the next image's output overwrite what was shown. sendit leaves the alternate screen only if the guest entered it.
- `sendit provision --all` no longer swallows the first key pressed for the next image's VM, e.g. a Ctrl-] to stop it.
- A project VM's console starts on a clean screen again.
- Provisioning output stops at the build's result line; what the guest prints while shutting down afterwards only goes to the console log, so a failing script's message stays in view.
- The Debian tarball is deleted once it is unpacked, saving a few hundred MB of cache.
- `sendit provision --all` no longer leaks a thread and a pipe per image.
- Custom provisioning scripts are listed one per line, with the image's folder named once.

## 0.3.0 - 2026-09-27

### Changed

- **Breaking:** extra mounts are read-only unless `:rw` is given. Configs that relied on the read-write default must add `:rw`.
- `sendit run` asks before any share that contains the home directory or sendit's own files, read-only ones included. Through those the VM could become root or add shares for the next run.

### Fixed

- `sendit ssh` no longer reads `~/.ssh/config`, so settings meant for trusted hosts, like `ForwardAgent yes`, no longer apply to the VM.
- A provisioning build only passes on its own success line, which ends in a token sendit makes up for each build. Before, a custom script printing the success marker could let a failed build through.
- The readme has a Limits section on what the VM can still do to the Mac.

## 0.2.0 - 2026-09-26

### Changed

- **Breaking:** `[images.<name>]` now sets the CPUs and memory of the VMs made from an image. Resources for building an image move to `[provision.<name>]`, so configs that used `[images.<name>]` for building must rename it.

### Added

- Inside the VM, `host.sendit.internal` points at the host, whatever subnet macOS gives its VMs.

### Fixed

- The first command line in the console is no longer garbled by a late reply to systemd's terminal size query.
- The readme gives the right minimum macOS version, 13.

### Base image

The base revision is now 8: rebuild images from 0.1.0 with `sendit provision --all --force`, then reset their VMs.

## 0.1.0 - 2026-09-25

First release.

- Each project gets its own Debian VM on Virtualization.framework, created as an APFS clone of a base image built once with cloud-init.
- The project is shared into the VM over virtiofs at `/home/dev/<name>`, with its `.git` hidden, plus extra mounts from the config file or `--mount`.
- Commands: `provision`, `run`, `ssh`, `stop`, `reset`, `status`, `list`, `images` and `prune`.
- Named base images, each with its own custom provisioning scripts, chosen per project.
- CPUs, memory and disk size from the config file, globally or per project; CPUs and memory also on the command line, and for building each image.
- The console follows the host terminal's size and type; logging out of it shuts the VM down.
- The VM's user has no sudo rights; only the host becomes root, with `sendit ssh --root`.
- Example provisioning scripts for Rust, Helix, Claude Code and Pi.
