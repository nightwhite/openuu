#!/usr/bin/env python3
import importlib.util
import os
import signal
import subprocess
import sys
import time
from unittest.mock import Mock, call, patch


helper, = sys.argv[1:]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("run_with_timeout", helper)
watchdog = importlib.util.module_from_spec(spec)
spec.loader.exec_module(watchdog)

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
            "start_new_session=True); print(child.pid, os.getpgid(child.pid), flush=True); child.wait()",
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
        except OSError:
            pass
        try:
            os.kill(child_pid, signal.SIGKILL)
        except OSError:
            pass

# A zombie-only process group returns EPERM on macOS. Cleanup must continue
# through every observed group rather than aborting the timeout path.
process = Mock(pid=4242)
calls = []
order = []
snapshots = iter([
    [(1, 1001, "one"), (2, 1002, "two"), (3, 1003, "three")],
    [(4, 1004, "spawned-during-sample")],
    [(5, 1005, "spawned-during-term-grace")],
])


def process_groups(*_args, **_kwargs):
    order.append("snapshot")
    return next(snapshots)


def signal_group(pgid, signum):
    calls.append((pgid, signum))
    raise PermissionError(1, "Operation not permitted")


with patch.object(watchdog, "process_tree", side_effect=process_groups), patch.object(
    watchdog, "dump_samples", side_effect=lambda _pid: order.append("sample")
), patch.object(watchdog.os, "killpg", side_effect=signal_group):
    watchdog.terminate(process, sample=True)

assert order == ["snapshot", "sample", "snapshot", "snapshot"]
process.wait.assert_has_calls([call(timeout=2), call()])
expected_groups = {1001, 1002, 1003, 1004, 1005, process.pid}
expected_term_groups = expected_groups - {1005}
assert {pgid for pgid, signum in calls if signum == signal.SIGTERM} == expected_term_groups
assert {pgid for pgid, signum in calls if signum == signal.SIGKILL} == expected_groups

print("run_with_timeout.py: ALL PASSED")
