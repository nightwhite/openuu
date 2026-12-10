#!/usr/bin/env python3
import os
import signal
import subprocess
import sys
import time


helper, = sys.argv[1:]
child_pid = None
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
        [sys.executable, helper, "1", "/bin/sh", "-c", "sleep 30 & child=$!; echo $child; wait"],
        capture_output=True,
        text=True,
        timeout=10,
    )
    child_pid = int(hung.stdout.strip())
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
            os.kill(child_pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

print("run_with_timeout.py: ALL PASSED")
