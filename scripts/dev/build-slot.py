#!/usr/bin/env python3
"""Run a heavy command in one of this machine's few build slots.

    python3 scripts/dev/build-slot.py cargo test -p latch-engine

Every checkout and agent on the machine shares the slots. When all are
taken the command waits its turn, so builds queue instead of slowing each
other down. A slot is free again as soon as this process ends, however it
ends. The exit status is the command's own.

LATCH_BUILD_SLOTS   how many run at once (default: one per 6 CPUs)
CARGO_BUILD_JOBS    left alone if set, otherwise this slot's share of CPUs
LATCH_MIN_FREE_GB   refuse to start below this much free disk (default: 10)
"""
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

HELD = "LATCH_BUILD_SLOT_HELD"


def try_lock(file):
    try:
        if os.name == "nt":
            import msvcrt
            file.seek(0)
            msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return True
    except OSError:
        return False


def take_slot(slots):
    # Per user, and outside any checkout, so that all worktrees share it.
    user = os.environ.get("USERNAME") or str(getattr(os, "getuid", lambda: "user")())
    base = Path(tempfile.gettempdir()) if os.name == "nt" else Path("/tmp")
    folder = base / f"latch-build-slots-{user}"
    folder.mkdir(mode=0o700, exist_ok=True)
    if os.name != "nt" and folder.stat().st_uid != os.getuid():
        sys.exit(f"build-slot: {folder} belongs to another user")
    files = [open(folder / f"{n}.lock", "a+b") for n in range(slots)]
    started = time.monotonic()
    waiting = False
    while True:
        for file in files:
            if try_lock(file):
                if waiting:
                    print(f"build-slot: started after {time.monotonic() - started:.0f} s", file=sys.stderr)
                return file
        if not waiting:
            print(f"build-slot: all {slots} build slots are busy; waiting", file=sys.stderr, flush=True)
            waiting = True
        time.sleep(1)


def main():
    command = sys.argv[1:]
    if not command or command[0] in ("-h", "--help"):
        print(__doc__)
        return 0 if command else 2
    env = dict(os.environ)
    slot = None
    # A script that already holds a slot may call this again.
    if HELD not in env:
        cpus = os.cpu_count() or 1
        slots = max(1, int(env.get("LATCH_BUILD_SLOTS") or cpus // 6))
        slot = take_slot(slots)
        env[HELD] = "1"
        env.setdefault("CARGO_BUILD_JOBS", str(max(1, cpus // slots)))
        # Checked after the wait: the builds ahead may have filled the disk.
        least = float(env.get("LATCH_MIN_FREE_GB") or 10)
        target = env.get("CARGO_TARGET_DIR", "")
        free = shutil.disk_usage(target if os.path.isdir(target) else ".").free / 1e9
        if free < least:
            print(f"build-slot: only {free:.1f} GB of disk is free (LATCH_MIN_FREE_GB={least:g}); not starting", file=sys.stderr)
            return 1
    try:
        child = subprocess.Popen(command, env=env)
    except OSError as error:
        print(f"build-slot: {command[0]}: {error.strerror}", file=sys.stderr)
        return 127
    # Ctrl-C reaches the child by itself. Pass on a request to stop.
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    signal.signal(signal.SIGTERM, lambda *_: child.terminate())
    status = child.wait()
    if slot:
        slot.close()
    return status if status >= 0 else 128 - status


if __name__ == "__main__":
    sys.exit(main())
