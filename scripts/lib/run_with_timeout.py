#!/usr/bin/env python3
"""Run a command with a deadline and dump macOS samples before killing it."""

import os
import shutil
import signal
import subprocess
import sys


def process_tree(root_pid):
    result = subprocess.run(
        ["ps", "-axo", "pid=,ppid=,command="],
        check=False,
        capture_output=True,
        text=True,
    )
    children = {}
    commands = {}
    for line in result.stdout.splitlines():
        fields = line.strip().split(None, 2)
        if len(fields) < 3:
            continue
        pid, ppid = int(fields[0]), int(fields[1])
        children.setdefault(ppid, []).append(pid)
        commands[pid] = fields[2]
    ordered = []
    pending = [root_pid]
    while pending and len(ordered) < 4:
        pid = pending.pop(0)
        if pid in ordered:
            continue
        ordered.append(pid)
        pending.extend(children.get(pid, []))
    return [(pid, commands.get(pid, "")) for pid in ordered]


def dump_samples(root_pid):
    sample = shutil.which("sample")
    for pid, command in process_tree(root_pid):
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


def terminate(process):
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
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
            dump_samples(process.pid)
            terminate(process)
            return 124
    except KeyboardInterrupt:
        terminate(process)
        return 130
    finally:
        for sig, handler in previous_handlers.items():
            signal.signal(sig, handler)


if __name__ == "__main__":
    raise SystemExit(main())
