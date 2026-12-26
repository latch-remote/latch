#!/usr/bin/env python3
"""List, and with --delete remove, old build output in this repo's worktrees.

    python3 scripts/dev/clean-targets.py               # list only
    python3 scripts/dev/clean-targets.py --delete      # unused for 7 days
    python3 scripts/dev/clean-targets.py --days 2 --delete

Only the profile folders Cargo makes (target/debug, target/release,
target/<triple>/...) are removed; the next build there makes them again.
Everything else under target/, such as latch-data and pairs recordings,
stays, and so do the worktrees and their files. A folder that Cargo is
using now is skipped.
"""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import time


def worktrees():
    out = subprocess.run(["git", "worktree", "list", "--porcelain", "-z"],
                         check=True, capture_output=True, text=True).stdout
    return [Path(line[9:]) for line in out.split("\0") if line.startswith("worktree ")]


def profiles(target):
    """Cargo's profile folders: target/<profile> and target/<triple>/<profile>."""
    # Not CACHEDIR.TAG: Cargo leaves it out if something else made target/ first.
    if target.is_symlink():
        return
    for depth in ("*", "*/*"):
        for folder in target.glob(depth):
            if folder.is_dir() and not folder.is_symlink() and (folder / ".cargo-lock").is_file():
                yield folder


def measure(folder):
    """Bytes on disk, and when Cargo last wrote anything here."""
    size, newest, seen = 0, 0, set()
    for root, _, files in os.walk(folder):
        for name in files:
            try:
                info = os.lstat(os.path.join(root, name))
            except OSError:
                continue
            newest = max(newest, info.st_mtime)
            # Cargo hard-links its final outputs; count each file once.
            if info.st_nlink > 1:
                if (info.st_dev, info.st_ino) in seen:
                    continue
                seen.add((info.st_dev, info.st_ino))
            size += getattr(info, "st_blocks", 0) * 512 or info.st_size
    return size, newest


def busy(folder):
    """Whether Cargo holds one of the folder's locks."""
    for lock in folder.glob(".cargo*lock"):
        try:
            with open(lock, "r+b") as file:
                if os.name == "nt":
                    import msvcrt
                    msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
                    file.seek(0)
                    msvcrt.locking(file.fileno(), msvcrt.LK_UNLCK, 1)
                else:
                    import fcntl
                    fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            return True
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--days", type=float, default=7, help="age that counts as unused (default: 7)")
    parser.add_argument("--delete", action="store_true", help="remove the unused folders")
    args = parser.parse_args()
    total = 0
    for tree in worktrees():
        for folder in profiles(tree / "target"):
            size, newest = measure(folder)
            age = (time.time() - newest) / 86400
            if age < args.days:
                verdict = "keep"
            elif busy(folder):
                verdict = "in use"
            else:
                verdict = "unused"
                total += size
                if args.delete:
                    shutil.rmtree(folder)
                    verdict = "deleted"
            print(f"{size / 1e9:7.1f} GB  {age:5.1f} days  {verdict:8} {folder}")
    print(f"{total / 1e9:7.1f} GB {'freed' if args.delete else 'can be freed with --delete'}")


if __name__ == "__main__":
    main()
