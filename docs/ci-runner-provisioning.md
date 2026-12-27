# CI runner topology and caching

All CI and release workflows in this repository run on GitHub-hosted runners
(`ubuntu-24.04` for Linux and Android, `macos-15` for macOS and iOS). No
self-hosted runner machines are required.

## Runner specifications and environment

| Workflow / Job | Runner | Spec | Key per-job setup |
| --- | --- | --- | --- |
| `ci.yml`: `rust-core` | `ubuntu-24.04` | 4 vCPU, 16 GB RAM | Threshold disk guard (`scripts/ci-free-disk-space.sh`), ephemeral PostgreSQL (`scripts/start-test-postgres-linux.sh`), `Swatinem/rust-cache` |
| `ci.yml`: `ui-and-nsh-ext` | `ubuntu-24.04` | 4 vCPU, 16 GB RAM | Threshold disk guard (`scripts/ci-free-disk-space.sh`), ephemeral PostgreSQL, `clang`/`libclang-dev`/`pkg-config`, `rust-cache` + `ui/target` cache |
| `ci.yml`: `signal-container` | `ubuntu-24.04` | 4 vCPU, 16 GB RAM | Threshold disk guard (`scripts/ci-free-disk-space.sh`), BuildKit GHA cache (writes on `main` only), `scripts/ci-verify-server-container.sh` |
| `ci.yml`: `android-app` | `ubuntu-24.04` | 4 vCPU, 16 GB RAM | Threshold disk guard (`--keep-android`), `clang`/`libclang-dev`/`pkg-config`, Temurin JDK 17, `scripts/ci-ensure-android-sdk.sh`, `rust-cache` + `ui/target` + Gradle cache |
| `ci.yml`: `macos-app`, `ios-app` | `macos-15` | 3 vCPU, 7 GB RAM | `CARGO_BUILD_JOBS=2`, `OPENUU_SWIFT_JOBS=2`, ephemeral PostgreSQL (`scripts/start-test-postgres-macos.sh`), opt-in via `ci-platform` label |
| `ci.yml`: `ios-native-shell-cache` | `macos-15` | 3 vCPU, 7 GB RAM | Runs on `push` to `main`; keeps `NativeShell.xcframework` cached in `main` scope |
| `ci.yml`: `ci-gate` | `ubuntu-24.04` | 4 vCPU, 16 GB RAM | Enforces fork rejection, `ci-platform` label on platform paths, and upstream results |
| `cache-warm.yml`: `macos-app`, `ios-app` | `macos-15` | 3 vCPU, 7 GB RAM | Runs on `push` to `main`; mirrors `ci.yml` cache keys so PR platform runs start warm |
| `release-signal.yml`: `server` | `ubuntu-24.04` | 4 vCPU, 16 GB RAM | Threshold disk guard, `musl-tools`, static `x86_64-unknown-linux-musl` binaries, restore-only BuildKit GHA cache from `main`, `scripts/ci-verify-server-container.sh` (90 min timeout) |
| `release-signal.yml`: `android-app` | `ubuntu-24.04` | 4 vCPU, 16 GB RAM | Threshold disk guard (`--keep-android`), `clang`/`libclang-dev`/`pkg-config`, Temurin JDK 17, `scripts/ci-ensure-android-sdk.sh` |

Linux jobs pin the Ubuntu LTS major version (`ubuntu-24.04`) rather than
`ubuntu-latest` so OS major upgrades happen explicitly. GitHub still rolls
preinstalled tool updates within the `ubuntu-24.04` image series, so the
Android SDK helper (`scripts/ci-ensure-android-sdk.sh`) reuses any preinstalled
NDK r27 (`27.*`) before falling back to `sdkmanager`.

All six check jobs (`rust-core`, `ui-and-nsh-ext`, `signal-container`,
`android-app`, plus label-gated `macos-app` and `ios-app`) have no cross-job
data dependencies and start in parallel at `t=0`; `ci-gate` aggregates all six
results.

Current `ubuntu-24.04` runners start with ~85 GB free on `/` (145 GB root
volume), though older runner images had as little as ~14 GB free. Heavy Rust,
Docker, and Android jobs call `scripts/ci-free-disk-space.sh` (with
`--keep-android` for Android jobs), which checks available space first and
skips cleanup in <1 s whenever at least `OPENUU_MIN_FREE_DISK_GB` (default
`25` GiB) is already free; if a smaller runner is assigned, it removes
preinstalled toolchains (`/usr/share/dotnet`, `/opt/ghc`, `/usr/local/.ghcup`,
`/usr/local/share/boost`, `/opt/hostedtoolcache/CodeQL`, and
`/usr/local/lib/android` for non-Android jobs), freeing ~10–22 GB.

## PostgreSQL in CI and local development

`openuu-server` stores all server state in PostgreSQL. Each test fixture creates
a scratch database (`openuu_test_<pid>_<n>_<rand>`) and drops it on teardown;
`scripts/verify-e2e.sh` creates `openuu_smoke_*` scratch databases for live
smoke servers. The default connection URL everywhere is:

    postgres://postgres@127.0.0.1/postgres

(overridable via `OPENUU_TEST_DATABASE_URL`).

On hosted CI runners, no shared database cluster is provisioned ahead of time:

- **Linux (`rust-core`, `ui-and-nsh-ext`)**: `scripts/start-test-postgres-linux.sh`
  initializes a disposable PostgreSQL cluster under `$RUNNER_TEMP` on an
  ephemeral loopback port (`trust` auth, `fsync=off`, socket directory inside
  `$RUNNER_TEMP`), starts it with `pg_ctl`, and exports
  `OPENUU_TEST_DATABASE_URL` to `$GITHUB_ENV`.
- **macOS (`macos-app`)**: `scripts/start-test-postgres-macos.sh` performs the
  equivalent setup with Homebrew `postgresql@16`.
- **Container smoke (`signal-container`, `release-signal.yml` `server`)**: runs
  a `postgres:16-alpine` sidecar on a throwaway private Docker bridge network
  and waits up to 100 s for cold cluster initialization before booting
  `openuu-server`.

For local development against a persistent PostgreSQL instance, killed test
processes can occasionally leave `openuu_test_%` / `openuu_smoke_%` databases
behind. Confirm no run is using them before cleaning up:

```sql
SELECT datname FROM pg_database WHERE datname LIKE 'openuu\_test\_%' OR datname LIKE 'openuu\_smoke\_%';
-- then DROP DATABASE "<name>" WITH (FORCE); for each
```

## Caching topology (keeping hosted CI fast)

`actions/cache` scopes entries to the branch that wrote them: a pull request can
restore caches from its own branch, its base branch, or the default branch
(`main`), never from another pull request.

- **Linux jobs (`rust-core`, `ui-and-nsh-ext`, `signal-container`, `android-app`)**:
  All four run on every `push` to `main` as well as on non-fork pull requests.
  Because `main` runs them on every merge, `Swatinem/rust-cache`, `ui/target`,
  Gradle, and BuildKit (`type=gha`) caches stay warm in `main`'s scope without a
  separate warmer workflow. Only the first run after a cache miss pays a cold
  build (~20–45 min); subsequent PRs restore incremental state from `main`.
- **macOS / iOS jobs (`macos-app`, `ios-app`)**: These do not run on `push` to
  `main`, so two `main`-triggered mechanisms keep their caches warm:
  1. `ios-native-shell-cache` in `ci.yml` keeps the cross-compiled
     `NativeShell.xcframework` cached in `main`'s scope under the `rustc` + iOS
     SDK versions and NSH source hashes.
  2. `cache-warm.yml` mirrors the exact job IDs (`macos-app`, `ios-app`) and
     cache keys (`rust-cache`, `ui/target`, SwiftPM `.build`, WebRTC framework)
     on every `push` to `main`. `scripts/tests/check_workflows.py` pins the
     mirror so the two files cannot drift apart.

## The hosted platform matrix (macOS and iOS)

Standard GitHub-hosted runners are free for public repositories (this repository
has been public since 2026-12-09). If the repository ever goes private again,
hosted minutes bill at $0.062/min for macOS, $0.012/min for Windows, and
$0.006/min for Linux. In December 2026, before the repository became public,
958 hosted macOS minutes and 71 hosted Linux minutes exhausted the plan
allowance ($54.92 billed) and caused GitHub to reject all Actions runs across
the account.

Even while public and free, keeping macOS and iOS opt-in via the `ci-platform`
label remains valuable: the macOS/iOS matrix takes 15–30 minutes warm and up to
90 minutes cold, so running it on every in-progress commit slows feedback down
without protecting non-platform changes.

Two rules:

- **The macOS/iOS platform matrix is opt-in.** `macos-app` and `ios-app` run
  only for pull requests that carry the `ci-platform` label, or on a manual
  dispatch. Every commit is still validated by all four hosted Linux jobs
  (`rust-core`, `ui-and-nsh-ext`, `signal-container`, `android-app`). Add the
  label when a pull request changes the Swift apps, the iOS app, the native
  extension, or the workflows/scripts that drive them:

  ```bash
  gh pr edit <number> --add-label ci-platform
  ```

  `ci-gate` enforces this: a pull request that changes platform code without the
  label fails the gate, and a pull request that carries the label must have
  `macos-app` and `ios-app` succeed (skipped fails the gate). Its path list
  covers the platform-specific trees:

  | Path | Covered by |
  | --- | --- |
  | `.github/workflows/` | the definition of the platform jobs themselves |
  | `apps/macos/`, `bridges/macos-host/` | the macOS job (`macos-app`) |
  | `apps/ios/` | the iOS job (`ios-app`) |
  | `bridges/windows-host/` | the Windows catalog job |
  | `crates/openuu-nsh-ext/`, `reference/nsh` | the native extension and the NSH runtime |
  | `third_party/`, `ui/.cargo/` | the patched crates the macOS app is built with |
  | `ui/nsh.json`, `scripts/verify-e2e.sh`, `scripts/lib/`, `scripts/start-test-postgres-macos.sh` | the CI scripts the platform jobs run |

  The shared Rust workspace and the UI sources are not in the list: the hosted
  Linux jobs compile and test them on every commit.

  While the label is present, every later commit is validated again, so keep
  `ci-platform` until the pull request merges (or no longer touches platform
  paths). `ci-gate` diffs the pull request against its base branch with
  `--no-renames`, so dropping the label while platform paths are still changed
  fails the next run. Removing the label (`gh pr edit <number> --remove-label
  ci-platform`) starts a run of its own and does not cancel an in-progress run.
- **Avoid redundant label bursts.** `concurrency` cancels superseded runs, but
  every `labeled` event on an already-labelled PR starts the matrix again. Do
  not push or toggle labels in rapid bursts on a labelled PR.

Measured macOS/iOS durations on `macos-15`:

| Job | Warm caches | Cold caches |
| --- | --- | --- |
| `macos-app` | 9.6 min | ~90 min (120 min timeout, `CARGO_BUILD_JOBS=2` / `OPENUU_SWIFT_JOBS=2`) |
| `ios-app` | 6.2 min (with cached `NativeShell.xcframework`) | ~38 min |

## Artifact storage quota

Pull request artifacts (packaged macOS app, unsigned iOS app, Android debug APK)
are retained for 3 days, not 7. Account artifact storage is a hard quota: in
December 2026 old branch artifacts filled 3.5 GB and caused all uploads to fail
with *"Artifact storage quota has been hit"*. To delete stale artifacts:

```bash
gh api -X DELETE repos/nightwhite/openuu/actions/artifacts/<id>
```

Because the Android debug APK is ~223 MB (~98 MB compressed), `android-app`
only uploads the APK when `ci-platform` is present or on `workflow_dispatch`,
even though the build and unit tests run on every push to `main` and every
non-fork pull request. When Android unit tests fail on any run, a separate
`failure()` upload saves only the small JUnit XML reports under
`apps/android/app/build/test-results/`.
