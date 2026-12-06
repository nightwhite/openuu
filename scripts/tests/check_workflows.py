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
    assert isinstance(on_block, dict) and set(on_block.keys()) == {"workflow_dispatch"}, on_block

    jobs = ci["jobs"]
    phase_a = {"rust-core", "ui-and-nsh-ext", "signal-container"}
    phase_b = {"macos-app", "ios-app", "android-app"}
    for name in phase_a | phase_b | {"ci-gate"}:
        assert name in jobs, f"Missing job '{name}' in ci.yml"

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

    for linux_nsh_job in ("ui-and-nsh-ext", "android-app"):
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
        if linux_nsh_job == "ui-and-nsh-ext":
            assert "/usr/local/lib/android" in cleanup_run, (
                "ui-and-nsh-ext disk cleanup should remove /usr/local/lib/android"
            )
        else:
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
    assert isinstance(rel_on, dict) and set(rel_on.keys()) == {"workflow_dispatch"}, rel_on
    assert rel.get("permissions", {}).get("packages") == "write", rel.get("permissions")
    rel_text = json.dumps(rel)
    assert "ghcr.io/${{ github.repository_owner }}/rsdesk-signal" in rel_text
    assert "/healthz" in rel_text

    print("check_workflows.py: ALL PASSED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
