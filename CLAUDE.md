# govee2mqtt

Rust project that bridges Govee smart home devices to MQTT / Home Assistant.

## Build & Test

```bash
cargo build --all
cargo test --all -- --show-output              # shipped configuration
cargo test --all --all-features -- --show-output
cargo clippy --all -- -D warnings              # shipped configuration
cargo clippy --all --all-features -- -D warnings
cargo fmt --all -- --check
python3 -m unittest scripts/test_live_2fa.py   # live-2FA harness unit tests
```

`--all-features` enables `live-2fa-test`, which gates the `undoc live2fa-login`
probe used by `scripts/live_2fa.py`. It is never enabled in a release build — see
[`docs/LIVE_2FA_TEST.md`](docs/LIVE_2FA_TEST.md).

### Toolchain

Requires **Rust ≥ 1.85**. The crate itself is `edition = "2021"`; the `uuid` dependency
sets the Rust 1.85 floor, while some packages pulled in by `clap` and `getrandom` use
edition 2024. On an older default toolchain the build fails with
`feature 'edition2024' is required` — fix it with `rustup default stable`. There is
deliberately no `rust-toolchain.toml`; CI installs `dtolnay/rust-toolchain@stable`.

The first build takes a minute or two: `mosquitto-rs` and `openssl` compile vendored
OpenSSL, which needs `cc`, `perl` and `make` on the box.

## Project Structure

- `src/` — Rust source code
- `addon/` — Home Assistant app (add-on) configuration
- `scripts/` — Build and release scripts
- `docs/` — Documentation
- `test-data/` — Test fixtures

## Running the bridge locally

`govee serve` is headless and **requires an MQTT broker** — it exits without
`--mqtt-host` (or `$GOVEE_MQTT_HOST`). For local testing, run Mosquitto with an anonymous
listener (`listener 1883 127.0.0.1` + `allow_anonymous true`), then:

```bash
RUST_LOG=govee=info cargo run -- serve \
  --mqtt-host 127.0.0.1 --mqtt-port 1883 --http-port 8056
```

No Govee credentials or hardware are needed to smoke-test this. The bridge connects to
MQTT, publishes Home Assistant discovery for its own service device, and serves the web
UI; the device list stays empty, which is expected.

With a live Govee account, build with `--release`. The debug profile turns on
`serde(deny_unknown_fields)` for the undocumented API's device-list types
(`src/undoc_api.rs`), so a debug `cargo run` fails at startup as soon as Govee adds a
field, while release builds, which are what users run, accept it. A device-list parse
error from a debug build is not evidence that the release is broken.

- **MQTT layout.** Discovery goes under the `homeassistant/` prefix (`--hass-discovery-prefix`).
  The bridge's own topics use `gv2mqtt/` — availability at `gv2mqtt/availability`, commands
  like `gv2mqtt/purge-caches`. Watch it all with `mosquitto_sub -h 127.0.0.1 -t '#' -v`.
- **HTTP.** Web UI on `http://localhost:8056/` (redirects to `/assets/index.html`), REST at
  `/api/devices`. The UI pulls `lit` and `timeago.js` from unpkg/jsdelivr, so it renders
  fully only with internet egress.
- **Credentials.** LAN-enabled devices can be discovered and controlled without Govee
  credentials when LAN Control is enabled. Configure `GOVEE_EMAIL` / `GOVEE_PASSWORD`
  and/or `GOVEE_API_KEY` for cloud-backed functionality and richer metadata — see
  [`docs/CONFIG.md`](docs/CONFIG.md). None of them are required to build, test, or
  smoke-test.

## CI

PRs must pass `cargo build`, `cargo clippy -- -D warnings`, `cargo test`, and `cargo fmt --check` (see `.github/workflows/pr.yml`), plus the public-content job in the same workflow (`scripts/check_public_content.py --all`, its unit tests, and a pinned gitleaks scan) and the editorial lint of the PR body (`.github/workflows/pr-body-lint.yml`, patterns in `scripts/lint-patterns.sh`, read from the base branch).

## Public content boundary

For direct public-content checks, install the pinned parser in an isolated environment:

```sh
python3 -m venv .venv-public-content
.venv-public-content/bin/python -m pip install --require-hashes -r scripts/requirements-public-content.txt
.venv-public-content/bin/python scripts/check_public_content.py --all
.venv-public-content/bin/python -m unittest scripts/test_check_public_content.py
```

The public-content pre-commit hook manages its own parser environment. CI installs
candidate test dependencies separately from the guard dependencies on the base branch.

This is a public repository. `CONTRIBUTING.md` (section "Public content") lists what never
goes in: private network addresses, device identifiers, home-directory paths, personal
e-mail addresses, and the names, commands and stage vocabulary of internal review or
coding tools. Evidence under `proof/` records what ran and what it found, not which tool
found it.

The engineering backlog is private and lives outside the repository. `TODOS.md` at the
repository root is a gitignored symlink to it: read it through the link, edit it at the
link's target, and never force-add it. Tools that insist on committing `TODOS.md` are
wrong for this repository; the public list is `ROADMAP.md`.

The fork also runs Claude Code CI (`.github/workflows/claude.yml`).

### Add-on image builds

`.github/workflows/build.yml` builds the Home Assistant add-on with HA's composable
actions (`home-assistant/builder/actions/build-image@2026.06.0`), one job per arch on a
native runner (`ubuntu-24.04` / `ubuntu-24.04-arm`). The deprecated monolithic
`home-assistant/builder` action is not usable: no builder image was published for
`2026.06.0`, and every older one bundles a cosign too old to read the signatures HA
applied to its base images on 2026-06-16.

Two things the composable actions do **not** do, so the workflow does them itself:

- **They never read `addon/build.yaml`.** `BUILD_FROM`, the OCI labels, and the
  base-image cosign identity are passed as workflow inputs. `addon/build.yaml` still
  matters for Supervisor's local builds, so the two must be kept in sync by hand.
- **They gate base-image cosign verification on `push == true`.** The PR job
  (`test-addon`) therefore runs an explicit `cosign-verify` step; without it the check
  would silently skip on exactly the runs that are meant to catch it.

**The published add-on image tag is the `version:` in `addon/config.yaml`, not the git
tag name.** `scripts/apply-tag.sh` derives it from the HEAD commit and the release job
reads it back out of the file. Supervisor pulls
`ghcr.io/florianhorner/govee2mqtt-{arch}:<that version>`, so publishing anything else
404s every install and update.

**The add-on copies its binary out of the standalone `govee2mqtt` image, and the release
job pins which one.** `addon/Dockerfile` takes `ARG GOVEE_IMAGE`, defaulting to
`:latest`; the `addon` job overrides it with `ghcr.io/florianhorner/govee2mqtt:${{ github.ref_name }}`.
`latest` moves only with a release tag: `flavor: latest=${{ github.ref_type == 'tag' }}` in
`build.yml` is true there and false for every other build. A `main` build publishes
`govee2mqtt:main`. Any `20*` tag that passes the preflight counts as a release here, even
for a test version, so use `main` for tests. The pin still matters, because `latest` moves
on with the next release. The job passes and the image is signed whichever image it
packages, so nothing flags a mismatch.

**A manual run publishes.** It writes `main` from `main` and a tag named after the branch
from any other branch, so a branch called `latest` or like a release would overwrite that
image. Never start one on a release tag: the tags from 2026.03.28 to 2026.08.06 have no
preflight and would put old code on `latest`. Never re-run a Container Build from before
this rule, or one of a release that is not the newest. A re-run uses the workflow of its
own commit, and re-running a single job skips the preflight. Either way `latest` could go
back to old code and stay there until the next release.

The two image families take their tags from different places: the standalone
`govee2mqtt` image is tagged by `merge` with the **git tag name**, while the add-on
`govee2mqtt-{arch}` images are tagged with `addon/config.yaml`'s `version:`. They have
diverged before (git tag `2026.03.22` published `govee2mqtt-amd64:2026.03.22-ba238f5e`), so
`GOVEE_IMAGE` must use `github.ref_name` and the add-on tag must not.

`test-addon` deliberately does not pass `GOVEE_IMAGE`, so CI still exercises the Dockerfile
default, which is the path a Supervisor local build takes. That default moves only with
a release. If the add-on ever needs a new file from the image, add it to the image in one
PR, then copy it and point the default at `govee2mqtt:main` in the next. In one PR
`test-addon` stays red, and `prepare-release.sh` refuses a commit where it failed. Set
the default back to `govee2mqtt:latest` after the next release. A green `test-addon` does
not cover the publish path, which runs only on a tag.

### Preparing a release

Run release preparation from an attached, non-`main` branch whose `HEAD` matches
remote `main`. The local `main` branch may be stale. Use a full clone with all tags,
made with the address that ends in `.git`. The script refuses a shallow clone. Without all
tags or in a partial clone it can stop because the baseline tag is missing, or while it
writes the changelog. Delete `scripts/__pycache__` if an earlier test run left it.
`prepare-release.sh` accepts `origin` only at the exact addresses it lists.
`validate-release-publication.sh` runs on GitHub and accepts github.com only.

```bash
./scripts/prepare-release.sh --check
./scripts/prepare-release.sh --prepare --expected-head "$(git rev-parse HEAD)"
```

`--prepare` runs the Rust and Python gates, then creates one local commit containing only
`addon/config.yaml` and `addon/CHANGELOG.md`. It creates no tag and makes no external write.
The release tests need `jq`. The current `addon/config.yaml` version selects the changelog
baseline. A `20*` tag after it belongs to a version `main` never offered or has taken back.
The script skips that version and keeps its changes in the next changelog. It stops if such
a tag exists and an open PR of this repository changes both metadata files, because that
release is not over.

On days 10 to 31 of October, November and December Home Assistant may not offer a second
version with the same date. After `main` offered a version dated on one of these days, the
script requires a later date. The date is that of the last merge into `main`, so waiting
alone does not help: merge the repair on a later day. If it is already merged, the release
needs one more merge that starts a Container Build run. Take a bad version back at once;
only the repair waits.

1. Open the metadata PR and wait for CI to pass. Keep it unmerged so the add-on does not
   advertise a version before its images exist.
2. After explicit publication approval, confirm that the PR contains exactly the
   two metadata files, `origin/main` is still the candidate, the tag is absent, and every
   push URL is owned.
3. Create and push only the printed tag. Do not use `git push --tags`.
4. Wait for both tag-only architecture jobs to pass and confirm that both versioned images
   exist. Confirm that `docker buildx imagetools inspect <image>` lists `linux/amd64` and
   `linux/arm64` for `ghcr.io/florianhorner/govee2mqtt:<tag>`, and that with
   `--format '{{.Manifest.Digest}}'` it prints the same digest for that tag and for
   `ghcr.io/florianhorner/govee2mqtt:latest`. Then merge the metadata PR and publish the
   curated GitHub Release.

If step 4 fails, do not merge the metadata PR. Once the `merge` job has pushed, `latest` is
on this tag, even if the job fails after that, and stays there until the next release tag.

- **A job failed, the digests differ, or an image is missing:** within a few hours of the
  tag push, use "Re-run failed jobs". If no job failed, re-run the `merge` job, or the
  `addon` job of a missing add-on image. Then repeat step 4. The image digests are deleted
  after a day; without both of them, a re-run could publish `latest` for one architecture
  only. The add-on jobs do not need them and can be re-run later.
- **The metadata PR is already merged and an add-on image is missing:** Home Assistant
  offers a version that cannot be installed. If a re-run does not fix it, revert that PR at
  once.
- **A re-run does not help, or the version is bad:** leave the tag where it is; GitHub
  blocks moving and deleting `20*` tags. After explicit approval, close the metadata PR
  without merging it. If it is already merged, merge a PR that reverts it. That takes back
  the version, not its code, and the script does not check for a repair: repair the code on
  `main` before the next release. Also wait until the Container Build run of the failed tag
  has ended or was cancelled, because it could still move `latest` to that version. The
  script does not check that either. If the metadata PR was never merged, the next release
  needs a new commit on `main` with a successful Container Build run. Without a new commit
  the script stops because the tag already exists.

On a tag event, `build.yml` runs `scripts/validate-release-publication.sh` before any
registry-writing job. It requires the remote tag to resolve to the checked-out commit and
that commit to remain at the head of remote `main`. The workflow pins `actions/checkout` to
v6.0.3's commit and leaves its `ref` input unset so the action verifies the fetched tag ref
against the immutable event SHA. The add-on job binds `TAG_NAME` to `github.ref_name` before
rewriting `addon/config.yaml`. Keep these checks before registry writes.

## Pre-commit Hooks

The repo includes `.pre-commit-config.yaml` with local hooks for `cargo fmt`, `cargo clippy`, a docs-only warning, and the public-content check on staged files. To enable:

```bash
pip install pre-commit
pre-commit install
```

<!-- BEGIN: commit-message-standards (managed by bootstrap-repo.sh — do not hand-edit) -->
## Commit message standards

Use Conventional Commits: `type(scope): subject`, with a subject of at most
72 characters and no trailing period. The title of a pull request opened by a
dependency bot may be longer.
For `feat` commits with >50 lines changed, add a `Why:` line to the body; this
is a convention and CI does not fail without it. The trusted CI workflow runs
`.config/commit-lint/validate-trusted.py` and `.config/commit-lint/validate-pr.sh` from
the default branch. PR history is data; PR files are never executed. Policy
changes take effect after merge. Check a message before pushing with
`bash .config/commit-lint/commit-msg <message-file>`.

<!-- END: commit-message-standards -->
