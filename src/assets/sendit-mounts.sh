#!/bin/sh
# Applies sendit's mount manifest and installs the login message next to it,
# and removes the mount points that the manifest no longer has.
# Runs as root on every boot, started by sendit-mounts.service from the
# read-only sendit-meta share, so it always matches the sendit version that
# booted the VM.
# Usage: mount.sh <manifest>
#
# Manifest lines, applied in order:
#   share <virtiofs tag> <ro|rw> <guest path>
#   hide <guest path>     (masks a directory or file with an empty read-only one)
#   gitfile <guest path> <gitdir>
#                         (masks a linked worktree's .git file with one that
#                         points at <gitdir> in the VM)
#   worktrees <common> <id> <.git>
#                         (masks the back link of each worktree of the git
#                         repository at <common> with a path that exists here:
#                         the worktree <id>'s with <.git>, the others' with a
#                         placeholder, so that git here doesn't take them for
#                         gone and delete their metadata)
#   gitconfig             (includes the gitconfig next to the manifest in
#                         /etc/gitconfig)
#   workdir <guest path>  (where interactive login shells start)
#   timezone <name>       (the host's time zone, e.g. Europe/Berlin)
set -u

user=dev
status=0
profile=/etc/profile.d/sendit-workdir.sh
# The mount points of the last boot. On the VM's disk, so a copy of a VM,
# e.g. for a git worktree, knows those of the VM it was copied from.
points=/var/lib/sendit/mount-points

# Also on the console: systemd's "console" is /dev/console, which is tty0
# here, not sendit's console on hvc0. Its output is always read, if only to
# be discarded, so writing to it doesn't block. Only once it exists: this
# runs early, and writing would otherwise make a plain file in its place.
fail() {
    printf 'sendit-mounts: %s\n' "$*" >&2
    if [ -c /dev/hvc0 ]; then
        printf 'sendit-mounts: %s\n' "$*" > /dev/hvc0 2> /dev/null || true
    fi
    status=1
}

# Whether $1 or one of its parents is a symlink. The user may have planted
# one below its home to make this script, which runs as root, mount or
# chown something elsewhere. Expects a normalized absolute path.
has_symlink() {
    p=$1
    while [ "$p" != / ]; do
        [ -L "$p" ] && return 0
        p=$(dirname "$p")
    done
    return 1
}

# Whether the newest mount of source $1 is at $2. Something writing to a
# share at the same time, e.g. another VM sharing the same directory, could
# swap a directory on $2 for a symlink after has_symlink looked, and take
# the mount elsewhere; the kernel records where it really went.
mounted_at() {
    [ "$(findmnt -n -o TARGET -S "$1" | tail -n 1)" = "$2" ]
}

# Undoes the newest mount of source $1, wherever it went.
unmount_source() {
    umount "$(findmnt -n -o TARGET -S "$1" | tail -n 1)"
}

# Makes the mount at $1 private. A bind mount joins its source's peer
# group, and systemd makes / and /dev shared: a mount made on top of a mask
# of /dev/null, e.g. of a linked worktree's .git file, would land on
# /dev/null as well.
private() {
    mount --make-private "$1" || fail "could not make the mount at $1 private"
}

# Masks the file $1 with a read-only file of root's holding the line $2.
# Each mask has a file of its own in $pins, by which the kernel's record of
# the mount is found: a symlink swapped in on the way after has_symlink
# looked would have taken the mount elsewhere, where it is undone.
pins=/run/sendit/pins
pin() {
    if has_symlink "$1" || [ ! -e "$1" ] || [ -d "$1" ]; then
        fail "not masking $1: it is missing, a directory, or leads through a symlink"
        return 1
    fi
    # On top of a shared mount, e.g. a mask of /dev/null that couldn't be
    # made private, the mask would land on its peers too.
    case $(findmnt -n -o PROPAGATION --mountpoint "$1") in
        *shared*)
            fail "not masking $1: the mount there is shared"
            return 1
            ;;
    esac
    if ! mkdir -p "$pins" || ! file=$(mktemp -p "$pins") ||
        ! printf '%s\n' "$2" > "$file" || ! chmod 0444 "$file"; then
        fail "could not write the mask for $1"
        return 1
    fi
    if ! mount --bind -o ro "$file" "$1"; then
        fail "could not mask $1"
        return 1
    fi
    # The file's path within the file system it is on, as findmnt shows it,
    # and wherever it is mounted.
    root=$(findmnt -n -o TARGET -T "$pins")
    within=/${file#"${root%/}"/}
    at=$(findmnt -n -l -o FSROOT,TARGET | while read -r fsroot target; do
        [ "$fsroot" = "$within" ] && printf '%s\n' "$target"
    done)
    found=
    stray=
    while IFS= read -r target; do
        if [ "$target" = "$1" ]; then
            found=1
        elif [ -n "$target" ] && ! umount "$target"; then
            stray=$target
        fi
    done <<EOF
$at
EOF
    if [ -z "$found" ]; then
        fail "not masking $1: a symlink appeared on the way"
        return 1
    elif [ -n "$stray" ]; then
        fail "could not undo the mask of $1 at $stray"
        return 1
    fi
    private "$1"
}

# Creates a mount point and any missing parents. Inside the user's home, the
# user creates them, so they belong to the user (e.g. ~/.cache stays
# writable), and a symlink swapped in on the way can only lead to where the
# user could create directories anyway. Created by root and handed over,
# one could end up e.g. in /etc/systemd/system, owned by the user.
mkpoint() {
    [ -d "$1" ] && return 0
    mkpoint "$(dirname "$1")" || return 1
    case $1 in
        "/home/$user"/*) as_user mkdir -- "$1" ;;
        *) mkdir -- "$1" ;;
    esac
}

# Runs a command as the user. Not runuser: it opens a PAM session, which
# this early in boot may wait for logind.
as_user() {
    setpriv --reuid="$user" --regid="$(id -g "$user")" --clear-groups "$@"
}

# Removes the mount points of the last boot that this one doesn't use, e.g.
# of a mount dropped from the config, or in a copy of a worktree's main VM,
# that VM's project. Only empty ones: rmdir leaves anything written there
# while nothing was mounted. Runs before anything is mounted, so they are
# on the VM's disk rather than in a share; and before the user's logins and
# services, so nothing swaps a directory on the way for a symlink.
remove_old_points() {
    [ -f "$points" ] || return 0
    while IFS= read -r path; do
        [ -n "$path" ] || continue
        printf '%s\n' "$current" | grep -qxF -- "$path" && continue
        if has_symlink "$path" || [ "$(findmnt -n -o TARGET -T "$path")" != / ]; then
            continue
        fi
        case $path in
            "/home/$user"/*) as_user rmdir -- "$path" 2>/dev/null ;;
            *) rmdir -- "$path" 2>/dev/null ;;
        esac && echo "sendit-mounts: removed the unused mount point $path"
    done < "$points"
}

# This boot's mount points.
current=$(sed -n 's/^share [^ ]* [^ ]* //p' "$1")
remove_old_points

rm -f "$profile"
cp "$(dirname "$1")/motd" /etc/motd || fail "could not write /etc/motd"

while read -r kind rest; do
    case $kind in
        share)
            tag=${rest%% *}
            rest=${rest#* }
            mode=${rest%% *}
            path=${rest#* }
            if has_symlink "$path"; then
                fail "not mounting $tag at $path: it leads through a symlink"
            elif ! mkpoint "$path" || ! mount -t virtiofs -o "$mode" "$tag" "$path"; then
                fail "could not mount $tag at $path"
            elif ! mounted_at "$tag" "$path"; then
                unmount_source "$tag"
                fail "not mounting $tag at $path: a symlink appeared on the way"
            else
                echo "sendit-mounts: $path ($mode)"
            fi
            ;;
        hide)
            path=$rest
            if has_symlink "$path"; then
                fail "not hiding $path: it leads through a symlink"
            elif [ -d "$path" ]; then
                if ! mount -t tmpfs -o ro,mode=0555,size=4k sendit-hidden "$path"; then
                    fail "could not hide $path"
                elif ! mounted_at sendit-hidden "$path"; then
                    unmount_source sendit-hidden
                    fail "could not hide $path: a symlink appeared on the way"
                else
                    private "$path"
                fi
            elif [ -e "$path" ]; then
                # A file, e.g. the .git file of a worktree. Not checked with
                # mounted_at: findmnt names the source after /dev's file
                # system. Whatever could race this shares the project and
                # can change the file anyway.
                if mount --bind -o ro /dev/null "$path"; then
                    private "$path"
                else
                    fail "could not hide $path"
                fi
            fi
            ;;
        gitfile)
            pin "${rest% *}" "gitdir: ${rest##* }"
            ;;
        worktrees)
            common=${rest%% *}
            rest=${rest#* }
            id=${rest%% *}
            dot_git=${rest#* }
            for dir in "$common"/worktrees/*; do
                name=${dir##*/}
                # Only names that fit a line of the manifest, as
                # worktree::valid_id checks them, which also rules out the
                # unmatched pattern.
                case $name in
                    .* | *[[:space:][:cntrl:]]* | '*') continue ;;
                esac
                [ -f "$dir/gitdir" ] || continue
                if [ "$name" = "$id" ]; then
                    pin "$dir/gitdir" "$dot_git"
                else
                    placeholder=/run/sendit/worktrees/$name/.git
                    mkdir -p "${placeholder%/*}" && : > "$placeholder" &&
                        pin "$dir/gitdir" "$placeholder"
                fi
            done
            ;;
        gitconfig)
            include=$(dirname "$1")/gitconfig
            if ! grep -qxF "	path = $include" /etc/gitconfig 2> /dev/null; then
                printf '[include]\n\tpath = %s\n' "$include" >> /etc/gitconfig ||
                    fail "could not include $include in /etc/gitconfig"
            fi
            ;;
        workdir)
            # Single-quote the path for the profile script.
            quoted=$(printf '%s' "$rest" | sed "s/'/'\\\\''/g")
            cat > "$profile" <<EOF || fail "could not write $profile"
# Written by sendit-mounts on boot: start login shells in the project.
[ "\$PWD" = "\$HOME" ] && cd '$quoted' 2>/dev/null
EOF
            ;;
        timezone)
            # Like timedatectl set-timezone, which needs systemd-timedated
            # and D-Bus, neither of which is up yet. systemd notices the
            # change; login shells, which start after this, see the new zone.
            zone=/usr/share/zoneinfo/$rest
            if [ -f "$zone" ]; then
                ln -sf "$zone" /etc/localtime || fail "could not set the time zone to $rest"
            else
                fail "unknown time zone $rest; staying on $(readlink /etc/localtime)"
            fi
            ;;
        '' | '#'*) ;;
        *) fail "unknown manifest line: $kind $rest" ;;
    esac
done < "$1"

# Even those that failed to mount: they are still meant to be there.
mkdir -p "$(dirname "$points")" &&
    printf '%s\n' "$current" > "$points.new" &&
    mv "$points.new" "$points" ||
    fail "could not record the mount points in $points"

exit $status
