#!/usr/bin/env python3
"""Contract checks for GitHub Actions workflow files using Ruby stdlib YAML."""

import json
import os
import re
import subprocess
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))


def load_yaml(rel_path: str) -> dict:
    full = os.path.join(ROOT, rel_path)
    if not os.path.isfile(full):
        raise FileNotFoundError(f"Missing workflow file: {rel_path}")
    out = subprocess.check_output(
        [
            "ruby",
            "-ryaml",
            "-rjson",
            "-e",
            "puts JSON.generate(YAML.safe_load(File.read(ARGV[0])))",
            full,
        ],
        text=True,
    )
    return json.loads(out)


def job_scripts(job: dict) -> str:
    return "\n".join(str(step.get("run", "")) for step in job.get("steps", []))


def main() -> int:
    ci = load_yaml(".github/workflows/ci.yml")
    assert ci.get("permissions") == {"contents": "read"}, ci.get("permissions")
    assert ci.get("concurrency", {}).get("cancel-in-progress") is True, ci.get("concurrency")
    on_block = ci.get("on") or ci.get("true")
    assert isinstance(on_block, dict), on_block
    assert set(on_block.keys()) == {"push", "pull_request", "workflow_dispatch"}, on_block
    assert on_block["push"].get("branches") == ["main"], on_block["push"]
    assert on_block["pull_request"].get("branches") == ["main"], on_block["pull_request"]

    jobs = ci["jobs"]
    phase_a = {"rust-core", "ui-and-nsh-ext", "signal-container"}
    phase_b = {"macos-app", "ios-app", "android-app"}
    for name in phase_a | phase_b | {"ci-gate"}:
        assert name in jobs, f"Missing job '{name}' in ci.yml"

    # Linux phase-A jobs run on the self-hosted openuu runners (runner-1/runner-2, PVE VMs);
    # the heavy platform matrix stays on hosted runners but only for PR/manual validation.
    for name in phase_a:
        runs_on = jobs[name].get("runs-on", [])
        assert "self-hosted" in runs_on and "openuu" in runs_on, (
            f"{name} must run on [self-hosted, linux, x64, openuu], got {runs_on}"
        )
    for name in phase_b:
        cond = str(jobs[name].get("if", ""))
        assert "pull_request" in cond, (
            f"{name} must be gated to pull_request/manual to control hosted-minutes cost, got if={cond!r}"
        )

    for name in phase_b:
        needs = set(jobs[name].get("needs", []))
        assert needs == {"rust-core", "ui-and-nsh-ext"}, (
            f"{name} must need ['rust-core', 'ui-and-nsh-ext'], got {needs}"
        )

    gate = jobs["ci-gate"]
    assert gate.get("if") == "always()", gate.get("if")
    assert set(gate.get("needs", [])) == (phase_a | phase_b), gate.get("needs")

    assert "scripts/tests/verify_runner_test.sh" in job_scripts(jobs["rust-core"])

    for lint_job in ("ui-and-nsh-ext", "macos-app"):
        steps = jobs[lint_job]["steps"]
        rust_steps = [s for s in steps if str(s.get("uses", "")).startswith("dtolnay/rust-toolchain")]
        assert rust_steps, f"{lint_job} missing dtolnay/rust-toolchain"
        comps = str(rust_steps[0].get("with", {}).get("components", ""))
        assert "rustfmt" in comps and "clippy" in comps, f"{lint_job} missing rustfmt/clippy: {comps}"

    for nsh_job in ("ui-and-nsh-ext", "macos-app", "ios-app", "android-app"):
        timeout_min = jobs[nsh_job].get("timeout-minutes", 0)
        assert timeout_min >= 60, (
            f"{nsh_job} timeout-minutes={timeout_min} is too low for cold NSH Rust builds (need >= 60)"
        )
        steps = jobs[nsh_job]["steps"]
        stale_ui_caches = [
            s
            for s in steps
            if str(s.get("uses", "")).startswith("actions/cache")
            and "ui/.nsh/rust/target" in str(s.get("with", {}).get("path", ""))
        ]
        assert not stale_ui_caches, (
            f"{nsh_job} caches nonexistent ui/.nsh/rust/target; NSH compiles into ui/target"
        )
        nsh_ui_caches = [
            s
            for s in steps
            if str(s.get("uses", "")).startswith("actions/cache")
            and "ui/target" in [p.strip() for p in str(s.get("with", {}).get("path", "")).splitlines()]
        ]
        assert nsh_ui_caches, f"{nsh_job} missing actions/cache step for ui/target"
        cache_with = nsh_ui_caches[0].get("with", {})
        cache_key = str(cache_with.get("key", ""))
        restore_keys = str(cache_with.get("restore-keys", ""))
        assert "${{ github.job }}" in cache_key or nsh_job in cache_key, (
            f"{nsh_job} ui/target cache key must be job-scoped to prevent cross-job collisions: {cache_key}"
        )
        assert "${{ github.job }}" in restore_keys or nsh_job in restore_keys, (
            f"{nsh_job} ui/target restore-keys must be job-scoped: {restore_keys}"
        )

    for ui_verify_job in ("ui-and-nsh-ext", "macos-app"):
        job_env = jobs[ui_verify_job].get("env", {}) or {}
        rustflags = str(job_env.get("RUSTFLAGS", ""))
        assert "-C debuginfo=0" in rustflags, (
            f"{ui_verify_job} must set RUSTFLAGS containing '-C debuginfo=0' "
            f"to override generated ui/.nsh/rust/Cargo.toml per-package debug=true (got {rustflags!r})"
        )

    # ui-and-nsh-ext runs on the persistent self-hosted runner: the hosted-runner
    # disk-cleanup step does not apply there (and must not delete the shared ci-target cache).
    ui_steps = jobs["ui-and-nsh-ext"]["steps"]
    assert not any(
        "rm -rf" in str(s.get("run", "")) and "/usr/share/dotnet" in str(s.get("run", ""))
        for s in ui_steps
    ), "ui-and-nsh-ext must not run hosted-runner disk cleanup on the self-hosted runner"

    # android-app stays on hosted ubuntu — its disk cleanup contract is unchanged.
    for linux_nsh_job in ("android-app",):
        steps = jobs[linux_nsh_job]["steps"]
        cleanup_idx = next(
            (
                i
                for i, s in enumerate(steps)
                if "rm -rf" in str(s.get("run", "")) and "/usr/share/dotnet" in str(s.get("run", ""))
            ),
            None,
        )
        assert cleanup_idx is not None, (
            f"{linux_nsh_job} missing runner disk-space cleanup step before NSH build"
        )
        cleanup_run = str(steps[cleanup_idx].get("run", ""))
        assert "df -h" in cleanup_run, f"{linux_nsh_job} disk cleanup step should log 'df -h'"
        for expected_dir in (
            "/usr/share/dotnet",
            "/opt/ghc",
            "/usr/local/.ghcup",
            "/usr/local/share/boost",
            "/opt/hostedtoolcache/CodeQL",
        ):
            assert expected_dir in cleanup_run, (
                f"{linux_nsh_job} disk cleanup missing {expected_dir}"
            )
        verify_idx = next(
            i for i, s in enumerate(steps) if "verify-e2e.sh" in str(s.get("run", ""))
        )
        assert cleanup_idx < verify_idx, f"{linux_nsh_job} disk cleanup must run before verify-e2e.sh"
        assert "/usr/local/lib/android" not in cleanup_run, (
            "android-app disk cleanup must preserve /usr/local/lib/android"
        )
        sdk_idx = next(
            i for i, s in enumerate(steps) if "sdkmanager" in str(s.get("run", ""))
        )
        assert cleanup_idx < sdk_idx, (
            "android-app disk cleanup must run before Android SDK installation"
        )

    for job_name, job in jobs.items():
        for step in job.get("steps", []):
            if str(step.get("uses", "")).startswith("Swatinem/rust-cache"):
                ws_raw = str(step.get("with", {}).get("workspaces", ""))
                for line in ws_raw.splitlines():
                    line = line.strip()
                    if "->" in line:
                        ws, tgt = [part.strip() for part in line.split("->", 1)]
                        assert ws == "." or not tgt.startswith(f"{ws}/"), (
                            f"{job_name} rust-cache doubles workspace prefix in '{line}'; "
                            f"target is relative to workspace (use '{ws} -> target')"
                        )

    android_steps = jobs["android-app"]["steps"]
    java_steps = [s for s in android_steps if str(s.get("uses", "")).startswith("actions/setup-java")]
    gradle_steps = [s for s in android_steps if str(s.get("uses", "")).startswith("gradle/actions/setup-gradle")]
    assert java_steps and str(java_steps[0].get("with", {}).get("java-version")) == "17", java_steps
    assert gradle_steps and str(gradle_steps[0].get("with", {}).get("gradle-version")) == "8.10.2", gradle_steps

    ios_yaml = json.dumps(jobs["ios-app"])
    assert "dd26ba28fb9c8dbc82f4be3085e8d112a4e2a4e654e1786a9977a748c24c4912" in ios_yaml

    all_ci_text = "\n".join(job_scripts(j) for j in jobs.values())
    assert not re.search(r"\b(?:find|ls)\b[^\n]*\|\s*head\b", all_ci_text), (
        "Avoid 'find/ls ... | head' under pipefail (causes SIGPIPE 141)"
    )
    profiles = set(re.findall(r"verify-e2e\.sh[^\n]*--profile\s+([a-z0-9-]+)", all_ci_text))
    assert profiles == {"ci-linux-core", "ci-ui", "ci-macos", "ci-ios", "ci-android"}, profiles
    for profile in sorted(profiles):
        subprocess.run(
            ["bash", os.path.join(ROOT, "scripts/verify-e2e.sh"), "--profile", profile, "--plan"],
            check=True,
            stdout=subprocess.DEVNULL,
        )

    rel = load_yaml(".github/workflows/release-signal.yml")
    rel_on = rel.get("on") or rel.get("true")
    assert isinstance(rel_on, dict), rel_on
    assert set(rel_on.keys()) == {"push", "workflow_dispatch"}, rel_on
    assert rel_on["push"].get("tags") == ["v*"], rel_on["push"]
    assert rel.get("permissions", {}).get("packages") == "write", rel.get("permissions")
    assert rel.get("permissions", {}).get("contents") == "write", rel.get("permissions")
    rel_text = json.dumps(rel)
    assert "ghcr.io/nightwhite/rsdesk-signal" in rel_text
    assert "/healthz" in rel_text
    rel_jobs = rel["jobs"]
    for name in ("version", "server", "macos-app", "ios-app", "android-app", "publish"):
        assert name in rel_jobs, f"Missing release job '{name}'"
    server_runs_on = rel_jobs["server"].get("runs-on", [])
    assert "self-hosted" in server_runs_on and "openuu" in server_runs_on, (
        f"release server job must run on the self-hosted openuu runner, got {server_runs_on}"
    )
    assert "x86_64-unknown-linux-musl" in json.dumps(rel_jobs["server"]), (
        "release server job must build static musl binaries"
    )
    assert set(rel_jobs["publish"].get("needs", [])) == {
        "version", "server", "macos-app", "ios-app", "android-app",
    }, rel_jobs["publish"].get("needs")
    assert "gh release create" in job_scripts(rel_jobs["publish"]), "publish job must create a GitHub Release"

    print("check_workflows.py: ALL PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
