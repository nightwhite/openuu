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
    # The hosted platform matrix is opt-in through a label, and the label needs
    # its own event to start a run. The list replaces GitHub's default types,
    # so it is pinned: a pull request that never runs is worse than one that
    # runs late.
    assert set(on_block["pull_request"].get("types", [])) == {
        "opened", "synchronize", "reopened", "labeled", "unlabeled",
    }, on_block["pull_request"]

    jobs = ci["jobs"]
    phase_a = {"rust-core", "ui-and-nsh-ext", "signal-container"}
    phase_b = {"macos-app", "ios-app", "android-app"}
    cache_jobs = {"ios-native-shell-cache"}
    for name in phase_a | phase_b | cache_jobs | {"ci-gate"}:
        assert name in jobs, f"Missing job '{name}' in ci.yml"

    # Linux phase-A jobs run on the self-hosted openuu runners (runner-1/runner-2, PVE VMs);
    # the heavy platform matrix stays on hosted runners but only for PR/manual validation.
    for name in phase_a:
        runs_on = jobs[name].get("runs-on", [])
        assert "self-hosted" in runs_on and "openuu" in runs_on, (
            f"{name} must run on [self-hosted, linux, x64, openuu], got {runs_on}"
        )
    assert "openuu-container" in jobs["signal-container"].get("runs-on", [])
    assert jobs["signal-container"].get("timeout-minutes", 0) >= 45, (
        "signal-container timeout-minutes is too low for a cold image build"
    )
    assert "openuu-android" in jobs["android-app"].get("runs-on", [])
    for name in phase_b:
        cond = str(jobs[name].get("if", ""))
        assert "pull_request" in cond, (
            f"{name} must be gated to pull_request/manual to control hosted-minutes cost, got if={cond!r}"
        )

    # Every job on a hosted runner costs money per minute, ten times the Linux
    # rate for macOS. Every hosted job therefore runs only for pull requests
    # that carry the ci-platform label, or on a manual dispatch; the
    # self-hosted Linux jobs still validate every commit. Two hosted jobs are
    # exempt: ci-gate has to report every run, and the NativeShell cache job
    # has to run on every push to main, because a pull request can only
    # restore the cache of its base branch.
    for name, job in jobs.items():
        runs_on = job.get("runs-on", [])
        hosted = [runs_on] if isinstance(runs_on, str) else list(runs_on)
        if "self-hosted" in hosted or name == "ci-gate" or name in cache_jobs:
            continue
        cond = " ".join(str(job.get("if", "")).split())
        # The whole predicate, not just the label in it: a condition that says
        # "the label or any pull request" would spend the minutes this policy
        # exists to save while every assertion below still passed.
        assert cond == (
            "(github.event_name == 'pull_request' "
            "&& github.event.pull_request.head.repo.full_name == github.repository "
            "&& contains(github.event.pull_request.labels.*.name, 'ci-platform')) "
            "|| github.event_name == 'workflow_dispatch'"
        ), (
            f"{name} runs on a hosted runner ({hosted}) and must run only for a "
            f"labelled pull request or a manual dispatch, got if={cond!r}"
        )

    for name in phase_b:
        needs = set(jobs[name].get("needs", []))
        assert needs == {"rust-core", "ui-and-nsh-ext"}, (
            f"{name} must need ['rust-core', 'ui-and-nsh-ext'], got {needs}"
        )

    gate = jobs["ci-gate"]
    assert gate.get("if") == "always()", gate.get("if")
    # The cache job is maintenance, not validation: it runs on a hosted macOS
    # runner on every push to main, and it must not be able to fail the gate
    # of a pull request that it never validated.
    assert set(gate.get("needs", [])) == (phase_a | phase_b), gate.get("needs")
    fork_guard = "github.event.pull_request.head.repo.full_name == github.repository"
    for name in phase_a | phase_b:
        cond = str(jobs[name].get("if", ""))
        assert fork_guard in cond, (
            f"{name} must not run for pull requests from forks, got if={cond!r}"
        )
    fork_steps = [
        step
        for step in gate.get("steps", [])
        if "head.repo.full_name != github.repository" in str(step.get("if", ""))
    ]
    assert len(fork_steps) == 1, (
        f"ci-gate must have exactly one step that reports a fork pull request, "
        f"got {len(fork_steps)}"
    )
    fork_step_if = str(fork_steps[0].get("if", ""))
    assert "github.event_name == 'pull_request'" in fork_step_if, (
        "the fork step must run for pull requests only, or it fails every push to "
        f"the default branch, got if={fork_step_if!r}"
    )

    assert "scripts/tests/verify_runner_test.sh" in job_scripts(jobs["rust-core"])
    assert "scripts/start-test-postgres-macos.sh" in job_scripts(jobs["macos-app"])

    for lint_job in ("ui-and-nsh-ext", "macos-app"):
        steps = jobs[lint_job]["steps"]
        rust_steps = [s for s in steps if str(s.get("uses", "")).startswith("dtolnay/rust-toolchain")]
        assert rust_steps, f"{lint_job} missing dtolnay/rust-toolchain"
        comps = str(rust_steps[0].get("with", {}).get("components", ""))
        assert "rustfmt" in comps and "clippy" in comps, f"{lint_job} missing rustfmt/clippy: {comps}"

    # The first run of a pull request builds the Rust workspace, the NSH and the
    # Swift packages from scratch, because the caches of a pull request are
    # invisible to the next one. Measured on 2026-12-09, the macOS job was
    # still compiling the Swift packages after 74 minutes.
    macos_timeout = jobs["macos-app"].get("timeout-minutes", 0)
    assert macos_timeout >= 120, (
        f"macos-app timeout-minutes={macos_timeout} is too low for a cold run "
        "(need >= 120)"
    )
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

    # android-app also runs on the self-hosted runner with a pre-provisioned SDK at
    # /opt/android-sdk; it must verify (not install) the SDK and must not run hosted cleanup.
    android_steps = jobs["android-app"]["steps"]
    assert not any(
        "rm -rf" in str(s.get("run", "")) and "/usr/share/dotnet" in str(s.get("run", ""))
        for s in android_steps
    ), "android-app must not run hosted-runner disk cleanup on the self-hosted runner"
    assert not any("sdkmanager" in str(s.get("run", "")) for s in android_steps), (
        "android-app must not install the SDK per-job; provision it on the runner image instead"
    )
    assert any(
        "/opt/android-sdk" in str(s.get("run", "")) for s in android_steps
    ), "android-app must verify the pre-provisioned SDK at /opt/android-sdk"
    android_runs_on = jobs["android-app"].get("runs-on", [])
    assert "self-hosted" in android_runs_on and "openuu" in android_runs_on, (
        f"android-app must run on the self-hosted openuu runner, got {android_runs_on}"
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

    # JDK 17 is pre-provisioned on the runner via apt (openjdk-17), no setup-java step.
    assert not any(
        str(s.get("uses", "")).startswith("actions/setup-java") for s in android_steps
    ), "android-app must use the runner's pre-provisioned JDK, not actions/setup-java"
    gradle_steps = [s for s in android_steps if str(s.get("uses", "")).startswith("gradle/actions/setup-gradle")]
    assert gradle_steps and str(gradle_steps[0].get("with", {}).get("gradle-version")) == "8.10.2", gradle_steps

    ios_yaml = json.dumps(jobs["ios-app"])
    assert "dd26ba28fb9c8dbc82f4be3085e8d112a4e2a4e654e1786a9977a748c24c4912" in ios_yaml

    # The NativeShell cross build is 14.7 of the 20.8 minutes of the iOS job and
    # is never in the cargo target cache, so the finished xcframework is cached
    # under the compiler version it was built with.
    nativeshell_caches = [
        s
        for s in jobs["ios-app"]["steps"]
        if str(s.get("uses", "")).startswith("actions/cache")
        and "reference/nsh/dist/nsh/embed/ios" in str(s.get("with", {}).get("path", ""))
    ]
    assert len(nativeshell_caches) == 1, (
        f"ios-app must cache the NativeShell xcframework exactly once, got {len(nativeshell_caches)}"
    )
    nativeshell_key = str(nativeshell_caches[0].get("with", {}).get("key", ""))
    assert "steps.toolchain-versions.outputs.version" in nativeshell_key, (
        f"the NativeShell cache key must carry the compiler and SDK versions, got {nativeshell_key!r}"
    )
    assert any(
        str(s.get("id", "")) == "toolchain-versions" for s in jobs["ios-app"]["steps"]
    ), "ios-app must have the toolchain-versions step the NativeShell cache key refers to"
    assert "reference/nsh/crates" in nativeshell_key, (
        f"the NativeShell cache key must carry the NSH sources, got {nativeshell_key!r}"
    )
    assert "reference/nsh/Cargo.toml" in nativeshell_key, (
        f"the NativeShell cache key must carry the NSH manifest, got {nativeshell_key!r}"
    )
    assert "reference/nsh/rust-toolchain.toml" in nativeshell_key, (
        "the NativeShell cache key must carry the toolchain of the NSH workspace, "
        "or a submodule that pins another compiler restores a runtime built with "
        f"the old one, got {nativeshell_key!r}"
    )
    nativeshell_script = "apps/ios/scripts/build-nativeshell.sh"
    assert nativeshell_script in nativeshell_key, (
        "the NativeShell cache key must carry the build script, or a change of "
        "its flags restores a framework built with the old ones"
    )

    # A skipped platform job counts as a pass, so the gate has to require the
    # label when the pull request changes platform code.
    gate_scripts = job_scripts(gate)
    assert "contains(github.event.pull_request.labels.*.name, 'ci-platform')" in gate_scripts, (
        "ci-gate must require the ci-platform label for pull requests that change platform code"
    )
    assert "git diff --name-only" in gate_scripts, (
        "ci-gate must compare the pull request against its base to find platform changes"
    )
    assert "git diff --name-only --no-renames" in gate_scripts, (
        "ci-gate must diff without rename detection, or a platform file moved out of "
        "a platform tree is reported under its new path only and goes unnoticed"
    )
    # A labelled pull request must have been validated by the matrix: a
    # skipped platform job means the matrix never ran, not that it passed.
    validate_step = next(
        (s for s in gate.get("steps", []) if s.get("name") == "Validate all CI jobs passed"),
        {},
    )
    validate_script = str(validate_step.get("run", ""))
    assert "contains(github.event.pull_request.labels.*.name, 'ci-platform')" in validate_script, (
        "the gate must require the platform matrix to have succeeded when the "
        f"label is present, got run={validate_script!r}"
    )
    assert "needs.macos-app.result" in validate_script, (
        "the gate must look at the result of the macOS job"
    )
    assert "needs.ios-app.result" in validate_script, (
        "the gate must look at the result of the iOS job"
    )
    assert '"$r" != "success"' in validate_script, (
        "a labelled pull request must fail the gate when a platform job did not "
        f"succeed, got run={validate_script!r}"
    )

    # The gate's platform paths and the documentation have to agree: a
    # contributor who reads the table has to learn what the gate demands.
    paths_match = re.search(r"platform_paths='\^\((.*)\)'", gate_scripts)
    assert paths_match, "ci-gate must have a platform_paths list"
    platform_path_list = [p.replace("\\.", ".") for p in paths_match.group(1).split("|")]
    doc = open(os.path.join(ROOT, "docs/ci-runner-provisioning.md"), encoding="utf-8").read()
    for path in platform_path_list:
        assert path in doc, (
            f"the platform path {path!r} of the gate is not in the documentation table"
        )

    # The Android debug APK is 98 MB compressed and the artifact storage of the
    # account is a hard quota, so the upload follows the label like the hosted
    # matrix does. The job itself stays on every commit: it is free.
    android_uploads = [
        s
        for s in jobs["android-app"]["steps"]
        if str(s.get("uses", "")).startswith("actions/upload-artifact")
    ]
    assert len(android_uploads) == 1, (
        f"android-app must upload the debug APK exactly once, got {len(android_uploads)}"
    )
    upload_if = str(android_uploads[0].get("if", ""))
    assert "contains(github.event.pull_request.labels.*.name, 'ci-platform')" in upload_if, (
        f"the Android artifact must follow the ci-platform label, got if={upload_if!r}"
    )
    assert "workflow_dispatch" in upload_if, (
        f"the Android artifact must stay reachable by a manual dispatch, got if={upload_if!r}"
    )

    # The NativeShell cache has to live on the default branch: a pull request
    # can only restore the cache of its base branch or of the default branch,
    # so without this job every new pull request would rebuild the runtime.
    warmer = jobs.get("ios-native-shell-cache")
    assert warmer is not None, (
        "the workflow must keep the NativeShell cache of main current, "
        "otherwise every pull request rebuilds the runtime"
    )
    assert "push" in str(warmer.get("if", "")), (
        f"the NativeShell cache job must run on pushes to main, got if={warmer.get('if')!r}"
    )
    warmer_caches = [
        s
        for s in warmer["steps"]
        if str(s.get("uses", "")).startswith("actions/cache")
        and "reference/nsh/dist/nsh/embed/ios" in str(s.get("with", {}).get("path", ""))
    ]
    assert len(warmer_caches) == 1, (
        f"the NativeShell cache job must cache the xcframework exactly once, got {len(warmer_caches)}"
    )
    assert warmer_caches[0].get("with", {}).get("key") == nativeshell_caches[0].get("with", {}).get("key"), (
        "the pull request job and the cache job must use the same cache key, "
        "or the pull request restores nothing"
    )
    # The key carries the compiler and SDK versions at runtime, so the two jobs
    # have to compute them the same way; a different script would give the two
    # keys different versions and the pull request would restore nothing.
    def toolchain_step(job: dict) -> dict:
        for step in job.get("steps", []):
            if str(step.get("id", "")) == "toolchain-versions":
                return step
        return {}

    pr_versions = toolchain_step(jobs["ios-app"])
    assert pr_versions, "ios-app must have the toolchain-versions step the cache key refers to"
    warmer_versions = toolchain_step(warmer)
    assert warmer_versions, "the NativeShell cache job must have the toolchain-versions step its key refers to"
    assert warmer_versions.get("run") == pr_versions.get("run"), (
        "the two jobs must compute the cache key version the same way, or the pull "
        "request restores nothing"
    )
    # One build command for the runtime: the cache job and the build script
    # must not drift apart, or the cached framework is built with other flags
    # than the script asks for.
    assert nativeshell_script in job_scripts(warmer), (
        f"the NativeShell cache job must build the runtime through {nativeshell_script}"
    )
    build_script = open(os.path.join(ROOT, nativeshell_script), encoding="utf-8").read()
    assert nativeshell_script in open(
        os.path.join(ROOT, "apps/ios/scripts/build-ios-deps.sh"), encoding="utf-8"
    ).read(), (
        f"build-ios-deps.sh must build the runtime through {nativeshell_script}"
    )
    # The cache must store exactly the framework the build script guards on:
    # a cache that misses it restores nothing and every run rebuilds the
    # runtime, and a cache that covers more than the framework stores
    # whatever else lands next to it.
    cache_path = str(nativeshell_caches[0].get("with", {}).get("path", ""))
    framework = re.search(r'IOS_EMBED_DIR="\$ROOT_DIR/([^"]+)"', build_script)
    assert framework, f"{nativeshell_script} must name the framework directory it builds"
    assert cache_path == framework.group(1), (
        f"the cache path {cache_path!r} must be the framework {framework.group(1)!r} "
        f"that {nativeshell_script} builds and guards on"
    )
    warmer_cache_path = str(warmer_caches[0].get("with", {}).get("path", ""))
    assert warmer_cache_path == cache_path, (
        f"the cache job stores {warmer_cache_path!r} while the pull request job "
        f"stores {cache_path!r}; they have to be the same artifact"
    )
    # The cache job restores the cargo target of the NSH workspace only when
    # it has to build the runtime: on a push to main that changed nothing the
    # xcframework cache hits, and the restore is a download of hundreds of
    # megabytes that nothing reads.
    warmer_rust_caches = [
        s for s in warmer["steps"] if str(s.get("uses", "")).startswith("Swatinem/rust-cache")
    ]
    assert len(warmer_rust_caches) == 1, (
        f"the cache job must restore the NSH cargo target exactly once, got {len(warmer_rust_caches)}"
    )
    assert any(
        str(s.get("id", "")) == "nativeshell-cache" for s in warmer["steps"]
    ), "the cache job must give the xcframework cache the id its cargo restore guard refers to"
    cargo_guard = str(warmer_rust_caches[0].get("if", ""))
    assert "cache-hit" in cargo_guard and "!= 'true'" in cargo_guard, (
        f"the cargo target of the cache job must be restored only when the runtime "
        f"has to be built, got if={cargo_guard!r}"
    )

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

    # cache-warm.yml keeps the caches of ci.yml's macOS and iOS jobs on main:
    # a pull request can only restore the cache of its base branch or of the
    # default branch, and those jobs do not run on main. The cache keys carry
    # github.job (the job id), so the warm jobs must use the same ids, and
    # every cache step of a job in ci.yml must exist here with the same path
    # and key — otherwise the pull request restores nothing.
    warm = load_yaml(".github/workflows/cache-warm.yml")
    warm_on = warm.get("on") or warm.get("true")
    assert isinstance(warm_on, dict), warm_on
    assert warm_on.get("push", {}).get("branches") == ["main"], warm_on
    for job_id in ("macos-app", "ios-app"):
        assert job_id in warm["jobs"], f"cache-warm.yml must warm the {job_id} caches"
        # The xcframework cache of ios-app is warmed by ios-native-shell-cache
        # in ci.yml, so cache-warm.yml covers everything but that step.
        ci_steps = [
            s for s in jobs[job_id]["steps"]
            if str(s.get("uses", "")).startswith("actions/cache")
            or str(s.get("uses", "")).startswith("Swatinem/rust-cache")
        ]
        if job_id == "ios-app":
            ci_steps = [
                s for s in ci_steps
                if "reference/nsh/dist/nsh/embed/ios" not in str((s.get("with", {}) or {}).get("path", ""))
            ]
        warm_steps = [
            s for s in warm["jobs"][job_id]["steps"]
            if str(s.get("uses", "")).startswith("actions/cache")
            or str(s.get("uses", "")).startswith("Swatinem/rust-cache")
        ]
        assert len(ci_steps) == len(warm_steps), (
            f"{job_id}: ci.yml has {len(ci_steps)} warmable cache steps but "
            f"cache-warm.yml has {len(warm_steps)}; the caches must mirror each "
            "other or the pull request restores nothing"
        )
        for ci_step, warm_step in zip(ci_steps, warm_steps):
            assert str(ci_step.get("uses", "")).split("@")[0] == str(warm_step.get("uses", "")).split("@")[0], (
                f"{job_id}: cache steps in different order or kinds"
            )
            ci_with = ci_step.get("with", {}) or {}
            warm_with = warm_step.get("with", {}) or {}
            for key in ("path", "key", "workspaces"):
                if key in ci_with:
                    assert str(ci_with.get(key)) == str(warm_with.get(key)), (
                        f"{job_id}: the cache '{key}' differs between ci.yml and "
                        f"cache-warm.yml ({ci_with.get(key)!r} != {warm_with.get(key)!r}); "
                        "the pull request would restore nothing"
                    )
        # The warm job only writes the caches it was meant to when it saves on
        # main. rust-cache must not keep its save-if guard from ci.yml.
        for warm_step in warm_steps:
            if str(warm_step.get("uses", "")).startswith("Swatinem/rust-cache"):
                assert str((warm_step.get("with", {}) or {}).get("save-if", "")) == "true", (
                    f"{job_id}: the warmer must save the cargo target on every run"
                )
    # The xcframework cache itself is warmed by ios-native-shell-cache in
    # ci.yml, whose key the warm file must not duplicate.
    warm_text = json.dumps(warm)
    assert "ios-nativeshell-" not in warm_text, (
        "the xcframework cache belongs to ios-native-shell-cache in ci.yml, "
        "not to cache-warm.yml"
    )
    assert "build-ios-deps.sh" in job_scripts(warm["jobs"]["ios-app"]), (
        "the iOS warmer must compile the release UI workspace through build-ios-deps.sh"
    )
    assert "--profile ci-macos --stage L0" in job_scripts(warm["jobs"]["macos-app"]), (
        "the macOS warmer must compile the cold parts of the ci-macos profile"
    )

    rel = load_yaml(".github/workflows/release-signal.yml")
    rel_on = rel.get("on") or rel.get("true")
    assert isinstance(rel_on, dict), rel_on
    assert set(rel_on.keys()) == {"push", "workflow_dispatch"}, rel_on
    assert rel_on["push"].get("tags") == ["v*"], rel_on["push"]
    assert rel.get("permissions") == {"contents": "read"}, rel.get("permissions")
    rel_text = json.dumps(rel)
    assert "ghcr.io/nightwhite/openuu-server" in rel_text
    assert "/healthz" in rel_text
    rel_jobs = rel["jobs"]
    assert rel_jobs["server"].get("permissions", {}).get("packages") == "write", (
        rel_jobs["server"].get("permissions")
    )
    assert rel_jobs["publish"].get("permissions", {}).get("contents") == "write", (
        rel_jobs["publish"].get("permissions")
    )
    for name, job in rel_jobs.items():
        for step in job.get("steps", []):
            run = str(step.get("run", ""))
            assert "${{ inputs." not in run and "${{ github.event.inputs." not in run, (
                f"release job '{name}' interpolates a dispatch input into a run block; pass it through env"
            )
    assert "scripts/start-test-postgres-macos.sh" in job_scripts(rel_jobs["macos-app"])
    for name in ("version", "server", "macos-app", "ios-app", "android-app", "publish"):
        assert name in rel_jobs, f"Missing release job '{name}'"
    assert "openuu-android" in rel_jobs["android-app"].get("runs-on", [])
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
