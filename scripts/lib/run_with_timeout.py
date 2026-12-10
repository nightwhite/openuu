#!/usr/bin/env python3
"""Run a command with a deadline and dump macOS samples before killing it."""

import os
import shutil
import signal
import subprocess
import sys


def process_tree(root_pid, limit=4):
    result = subprocess.run(
        ["ps", "-axo", "pid=,ppid=,pgid=,command="],
        check=False,
        capture_output=True,
        text=True,
    )
    children = {}
    processes = {}
    for line in result.stdout.splitlines():
        fields = line.strip().split(None, 3)
        if len(fields) < 4:
            continue
        pid, ppid, pgid = map(int, fields[:3])
        children.setdefault(ppid, []).append(pid)
        processes[pid] = (pgid, fields[3])
    ordered = []
    pending = [root_pid]
    while pending and len(ordered) < limit:
        pid = pending.pop(0)
        if pid in ordered:
            continue
        ordered.append(pid)
        pending.extend(children.get(pid, []))
    return [(pid, *processes.get(pid, (pid, ""))) for pid in ordered]


def dump_samples(root_pid):
    sample = shutil.which("sample")
    for pid, _pgid, command in process_tree(root_pid):
        print(f"--- process {pid}: {command} ---", file=sys.stderr, flush=True)
        if sample and sys.platform == "darwin":
            try:
                subprocess.run(
                    [sample, str(pid), "1", "5"],
                    check=False,
                    stdout=sys.stderr,
                    stderr=sys.stderr,
                    timeout=5,
                )
            except (OSError, subprocess.TimeoutExpired) as error:
                print(f"sample failed: {error}", file=sys.stderr, flush=True)


def terminate(process, sample=False):
    # Foundation and SwiftPM can start helpers in their own process groups.
    # Snapshot them before sampling: a parent that exits during `sample` can
    # orphan its helpers, making them invisible to a later process-tree walk.
    groups = {pgid for _pid, pgid, _command in process_tree(process.pid, limit=4096)}
    groups.add(process.pid)
    if sample:
        dump_samples(process.pid)
    groups.update(pgid for _pid, pgid, _command in process_tree(process.pid, limit=4096))
    for pgid in groups:
        try:
            os.killpg(pgid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            # ESRCH means the group is gone; macOS can also return EPERM for a
            # zombie-only group. Neither should abort cleanup of other groups.
            pass
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        pass
    # Always escalate: the direct child may have exited on SIGTERM while a
    # helper in another group ignored it or was spawned during the grace period.
    groups.update(pgid for _pid, pgid, _command in process_tree(process.pid, limit=4096))
    for pgid in groups:
        try:
            os.killpg(pgid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    process.wait()


def main():
    if len(sys.argv) < 3:
        print(f"usage: {sys.argv[0]} SECONDS COMMAND [ARG ...]", file=sys.stderr)
        return 2
    try:
        seconds = float(sys.argv[1])
    except ValueError:
        print("SECONDS must be a positive number", file=sys.stderr)
        return 2
    if seconds <= 0:
        print("SECONDS must be a positive number", file=sys.stderr)
        return 2

    process = subprocess.Popen(sys.argv[2:], start_new_session=True)

    def interrupted(_signum, _frame):
        raise KeyboardInterrupt

    previous_handlers = {
        sig: signal.signal(sig, interrupted) for sig in (signal.SIGINT, signal.SIGTERM)
    }
    try:
        try:
            return process.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            print(
                f"FATAL: command timed out after {seconds:g}s: {sys.argv[2]!r}",
                file=sys.stderr,
                flush=True,
            )
            terminate(process, sample=True)
            return 124
    except KeyboardInterrupt:
        terminate(process)
        return 130
    finally:
        for sig, handler in previous_handlers.items():
            signal.signal(sig, handler)


if __name__ == "__main__":
    raise SystemExit(main())
