#!/usr/bin/env python3
import os
import signal
import subprocess
import sys
import time


helper, = sys.argv[1:]
child_pid = None
child_pgid = None
try:
    passed = subprocess.run(
        [sys.executable, helper, "5", sys.executable, "-c", "import sys; print('normal-output'); sys.exit(7)"],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert passed.returncode == 7, passed
    assert passed.stdout == "normal-output\n", passed.stdout

    started = time.monotonic()
    hung = subprocess.run(
        [
            sys.executable,
            helper,
            "1",
            sys.executable,
            "-c",
            "import os, subprocess, sys; "
            "child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], "
            "start_new_session=True); print(child.pid, os.getpgrp(), flush=True); child.wait()",
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    child_pid, child_pgid = map(int, hung.stdout.split())
    assert hung.returncode == 124, hung
    assert "command timed out after 1s" in hung.stderr, hung.stderr
    assert "--- process" in hung.stderr, hung.stderr
    assert time.monotonic() - started < 8, "watchdog did not fail promptly"
    try:
        os.kill(child_pid, 0)
    except ProcessLookupError:
        pass
    else:
        raise AssertionError(f"descendant {child_pid} survived the watchdog")
finally:
    if child_pid is not None:
        try:
            os.killpg(child_pgid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        try:
            os.kill(child_pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

print("run_with_timeout.py: ALL PASSED")
