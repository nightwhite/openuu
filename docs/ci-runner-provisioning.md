# CI runner provisioning (self-hosted openuu runners)

The Linux phase-A jobs in `.github/workflows/ci.yml` run on the self-hosted
`[self-hosted, linux, x64, openuu]` runners (PVE VMs runner-1 / runner-2,
reachable at 192.168.10.24 / 192.168.10.25 as the runner user, passwordless sudo).

## What the runners must provide

| Requirement | Needed by | How provisioned |
| --- | --- | --- |
| Rust toolchain (`$HOME/.cargo/bin`) | all Rust jobs | rustup, per runner |
| Docker daemon | `signal-container` healthz probe, verify `--with-docker` | docker.io apt package |
| Android SDK at `/opt/android-sdk` | `android-app` job | manual one-time provisioning |
| JDK 17 | Android gradle build | `openjdk-17` apt package |
| **PostgreSQL with loopback TCP trust** | `rust-core` and `ui-and-nsh-ext` tests | see below |
| bindgen deps (`clang libclang-dev pkg-config`) | webrtc build in UI jobs | apt, re-verified per job |

The `openuu-android` runner label is required by CI and release Android jobs;
currently 192.168.10.25 has the SDK and JDK and carries this label. The
`openuu-container` label is required by the CI container job; currently
192.168.10.24 carries it and has more free disk space for image builds.
When provisioning additional runners, assign these labels only after verifying
those prerequisites and sufficient free disk space. Both machines continue to
run the other Linux jobs through their common `openuu` label.

## PostgreSQL provisioning (added 2026-12, PostgreSQL storage migration)

`openuu-server` stores all server state in PostgreSQL since the SQLite removal.
Each test fixture creates a scratch database
(`openuu_test_<pid>_<n>_<rand>`) and drops it on teardown; the verify script
creates `openuu_smoke_*` scratch databases for live smoke servers. The default
connection URL everywhere is:

    postgres://postgres@127.0.0.1/postgres

(overridable via `OPENUU_TEST_DATABASE_URL`). For this to work the runner needs
PostgreSQL listening on loopback with `trust` auth for `127.0.0.1/32` and
`::1/128`. This is CI-only infrastructure on an isolated VM — trust on loopback
is acceptable there and must never be copied to a shared/production host.

Provisioned once per runner with (idempotent, safe to re-run):

```bash
sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y postgresql
sudo systemctl enable --now postgresql
HBA=/etc/postgresql/16/main/pg_hba.conf   # version dir may differ
sudo sed -i -E 's/^(host\s+all\s+all\s+127\.0\.0\.1\/32\s+).*/\1trust/' "$HBA"
sudo sed -i -E 's/^(host\s+all\s+all\s+::1\/128\s+).*/\1trust/' "$HBA"
sudo sed -i -E "s/^#?listen_addresses\s*=.*/listen_addresses = 'localhost'/" /etc/postgresql/16/main/postgresql.conf
sudo systemctl restart postgresql
# verify:
pg_isready -h 127.0.0.1
psql "postgres://postgres@127.0.0.1/postgres" -tAc 'select 1'
```

Both Linux jobs check PostgreSQL before compiling or testing. If the default
local cluster is down, they start `postgresql@16-main` and then test connectivity.
The hosted macOS CI and release jobs start their own isolated temporary instance
with `scripts/start-test-postgres-macos.sh`.

## Scratch database hygiene

Databases are dropped on normal teardown, including panic unwinding. A killed
process can leave `openuu_test_%` / `openuu_smoke_%` databases behind. Before
removing one, confirm that its creating run has finished and no other run uses it:

```sql
SELECT datname FROM pg_database WHERE datname LIKE 'openuu\_test\_%' OR datname LIKE 'openuu\_smoke\_%';
-- then DROP DATABASE "<name>" WITH (FORCE); for each
```

## The hosted platform matrix

The platform matrix that runs on GitHub's hosted runners is billed per minute:
a hosted macOS minute costs $0.062, a hosted Windows minute $0.012, and the
self-hosted Linux runners above cost nothing. In December 2026 this repository
burned 958 hosted macOS minutes and 71 hosted Linux minutes. The allowance of
the plan was gone by then, so $54.57 of the macOS minutes was charged and the
Actions bill of the repository came to $54.92 — GitHub then refused to start
any run at all, for this repository and for every other repository of the
account.

The repository is public since 2026-12-09, and standard hosted runners are
free for public repositories, so those minutes cost nothing any more. The
label is still worth it: the platform matrix takes 15 to 30 minutes when its
caches are warm, and up to 90 minutes for the first run of a pull request,
where every cache is cold. Running that on every commit of a pull request
that is still in progress slows the feedback down. It also makes the
validation a gate instead of a hope.

The runs of every repository of the account start again. The hosted jobs of
this public repository run as well, and their minutes are free: standard
hosted runners are free for public repositories. A private repository of the
account pays $0.062 a minute for a macOS job, which is what the label below
is for.

Two rules:

- **The hosted matrix is opt-in.** Every job that runs on a hosted macOS
  runner (`macos-app`, `ios-app`) runs only for pull requests that carry the
  `ci-platform` label, or on a manual dispatch. Every commit is still
  validated by the self-hosted Linux jobs. Add the label when a pull request
  changes the Swift apps, the iOS app, the native extension or the workflow
  that defines them:

  ```bash
  gh pr edit <number> --add-label ci-platform
  ```

  The gate enforces it: a pull request that changes platform code without the
  label fails the gate, because the platform jobs did not run. A pull request
  that carries the label must have been validated by the matrix, so a skipped
  platform job fails the gate as well. Its list covers the platform-specific
  trees:

  | Path | Covered by |
  | --- | --- |
  | `.github/workflows/` | the definition of the platform jobs themselves |
  | `apps/macos/`, `bridges/macos-host/` | the macOS job (`macos-app`) |
  | `apps/ios/` | the iOS job (`ios-app`) |
  | `bridges/windows-host/` | the Windows catalog job |
  | `crates/openuu-nsh-ext/`, `reference/nsh` | the native extension and the NSH runtime |
  | `ui/nsh.json`, `scripts/verify-e2e.sh`, `scripts/lib/` | the CI scripts the platform jobs run |

  The shared Rust workspace and the UI sources are not in the list: the Linux
  jobs compile and test them on every commit, so a change there that breaks
  only the macOS target slips through the gate. The macOS job compiles them
  as well — it packages the host and verifies the UI — but only for a
  labelled pull request.

  While the label is there, every later commit is validated again, so keep the
  label for as long as the pull request changes platform code. The gate
  compares the pull request with its base branch, not with its last commit, so
  a pull request that drops the label while it still changes platform code
  fails its next run. Remove the label (`gh pr edit <number> --remove-label
  ci-platform`) once the pull request no longer changes platform code, or
  after it is merged. Removing the label starts a run of its own, and the gate
  then fails if the pull request still changes platform code. Removing the
  label does not stop a run that is already going — cancel that run instead —
  and adding any other label to a labelled pull request starts the platform
  matrix again.
- **One billable run per commit.** `concurrency` cancels a superseded run, but
  the minutes it already spent are billed: do not push to a labelled pull
  request in a burst, and do not add labels while it runs — every label event
  starts the platform matrix again.

If the repository ever goes private again, the minutes cost $0.062 each, and
these two rules are what keeps the bill small.

The two hosted jobs are sized so that one run stays cheap:

| Job | Warm caches | Cold caches |
| --- | --- | --- |
| `macos-app` | 9.6 min | about 90 min |
| `ios-app` | 6.2 min (the NativeShell cross build comes from the cache) | 38 min |

The warm durations are those of a full run (the log of the last successful
pull request run, 48126783969, 2026-12-08); a month's bill is lower, because
cancelled runs stop early. The cold durations are what the first run of a
pull request pays: the caches of a pull request live in its own scope, so the
next pull request starts from nothing. Measured on 2026-12-09, the first run
of a pull request spent 74 minutes in the macOS job and was still compiling
the Swift packages when the job reached its timeout — the job now has 120
minutes for that reason, and the iOS job of the same run took 38 minutes. The iOS job's cross build of the NativeShell runtime
for the device and for the simulator was 14.7 of its 20.8 minutes: it never
lands in the cargo target cache, because the NSH sources are always newer than
the restored artifacts, so cargo rebuilds the cross build from scratch on every
run. The finished xcframework is cached under the compiler and SDK versions it
was built with instead. That cache has to live on `main`, because a pull
request can only restore the cache of its base branch or of the default
branch: the `ios-native-shell-cache` job keeps the entry of `main` current on
every push to `main`, and rebuilds only when the NSH sources or the toolchain
moved. A pull request that changes the NSH sources builds the runtime itself
and caches it in the scope of the pull request, where the next commit of that
pull request reads it; the merge into `main` builds it once more, because an
entry of a pull request is invisible to the default branch.

The same scope rule applies to the other caches of the macOS and iOS jobs —
the cargo target of the workspace, the NSH UI target and the SwiftPM build
directories. Those jobs do not run on `main`, so `cache-warm.yml` re-runs
their compile stages on every push to `main` with jobs of the same ids: the
cache keys carry `github.job`, which is the job id, so the pull request
restores what the warm job saved on `main`. `check_workflows.py` pins the
mirror, so the two files cannot drift apart.

Pull request artifacts (the packaged macOS app, the unsigned iOS app and the
Android APK) are kept for three days, not seven. Artifact storage is a hard
quota on the account, and the December runs filled it with 3.5 GB of artifacts
of branches that were merged long before. Every job that uploads an artifact
then fails with *"Artifact storage quota has been hit"*, so when that happens
the artifacts of the closed branches have to go:

    gh api -X DELETE repos/nightwhite/openuu/actions/artifacts/<id>

The Android debug APK is 223 MB (98 MB compressed) on its own, so it is
uploaded only with the `ci-platform` label or on a manual dispatch. The
Android job itself still runs on every commit: it runs on a hosted ubuntu
runner, where a minute costs $0.006, a tenth of a macOS minute.

Four hosted jobs do not follow the label rule: `ci-gate` has to report every
run, `ios-native-shell-cache` keeps the cache of `main` current on every push
to `main`, and the release workflow builds the macOS and the iOS app for every
`v*` tag. The gate costs about a minute of hosted Linux time, the cache job
about 15 hosted macOS minutes when it rebuilds the runtime ($0.93) and a
couple of minutes when the cache is warm, and the two release jobs one
release each.

Moving the platform matrix to a self-hosted macOS runner would make it free,
but it needs a Mac that stays awake for every run; the runners above are
Linux.
