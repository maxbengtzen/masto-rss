# Instructions for coding assistants

This file is written for you, an LLM or coding assistant helping with this repository: coding,
testing, versioning, writing release notes and publishing. Read all of it before changing
anything. Commits, code comments, CHANGELOG and all runtime text (logs, notifications, status
output) are written in English (commit subjects follow Conventional Commits, see below).

If the file `AGENTS.local.md` exists in the checkout, read it too. It describes the owner's own
deployment and is not version controlled.

## What it is and where things are

`masto-rss` reads RSS, Atom, RDF and JSON feeds and posts new items to Mastodon. All feeds and
accounts run in one container. It is a small Rust service (since v1.5.0; Go from v1.1.0 to v1.4.0,
TypeScript before that).

| What | Where |
|---|---|
| Entry point | `src/main.rs`: the program and `healthcheck` |
| Main loop | `src/app.rs`: startup checks, scheduling, `import`, `post`, status page content, shutdown |
| Configuration | `src/config.rs`: environment variables, `FEED_<NAME>_<FIELD>` per feed |
| Fetching and parsing | `src/feed/`: fetching (`fetch.rs`), character encodings (`decode.rs`), an XML tree like feedsmith's (`xml.rs`, `tables.rs`), RSS/Atom/RDF and JSON Feed (`parse.rs`), HTML and links as keys (`text.rs`) |
| Database | `src/store.rs`: SQLite (`rusqlite`, compiled in) in `/data/masto-rss.db` |
| Deciding what to post | `src/poll.rs`: new items, flood and duplicate safeguards, the outbox |
| Post text | `src/format/`: the template, length by Mastodon's rules (grapheme clusters), no mentions |
| Posting | `src/deliver.rs` (the outbox, retries) and `src/mastodon.rs` (the API client) |
| Notifications and status | `src/notify.rs` (Signal via signal-cli-rest-api, and ntfy), `src/status.rs` (`/status`, for example for Homepage, and `/api/dashboard` for a dashboard) |
| JavaScript semantics | `src/js.rs` and `src/js/date.rs` (`Date.parse`, `trim()` etc.) and `src/weburl.rs` (`new URL()` on top of the `url` crate), so dates, links and keys stay the same as in the TypeScript version |
| Other | `src/log.rs` (log lines in `TZ`), `src/clock.rs` (time and time zone), `src/error.rs` (errors as in the log), `src/http.rs` (HTTP client, version and User-Agent from `VERSION`) |
| Tests | `#[cfg(test)]` modules next to the code (HTTP is faked with a local server: no network); `src/golden_tests.rs` and `src/app_tests.rs` compare with `testdata/golden/`; invented feeds in `testdata/fixtures/`; real feeds only locally in `testdata/local/` (not version controlled) |
| Image | `ghcr.io/maxbengtzen/masto-rss`, built by GitHub Actions on `vX.Y.Z` tags |
| Version | `VERSION` |
| Release scripts | `scripts/release.sh` (cuts a release) and `scripts/changelog.sh` (called by `release.sh` and by GitHub Actions) |
| CI | `.github/workflows/publish.yml` (tests and image) and `.github/workflows/deny.yml` (`cargo deny`: advisories, licenses, sources) |

## Rules

- **No real feeds in the repository.** Article texts belong to others and reveal which feeds are
  run. Fixtures and golden files are built from invented text; real feeds may only live in the
  git-ignored `testdata/local/`. The invented feed content is partly Swedish on purpose, to test
  non-ASCII text.
- **No deployment details in the repository.** Paths, host names, networks and anything else about
  a particular server belong in `AGENTS.local.md` or in the deployment's own compose file, never in
  the repository or a commit.
- **Never test-post to real accounts unless the owner has said so.** Use `DRY_RUN=1`.
- **Ask the owner before anything visible outside the repository:** pushing a version tag (which
  publishes an image and a GitHub Release) and deploying. Committing and pushing ordinary commits
  to `main` is fine when the owner asked for the change.
- **Never reuse a version number.** Never move or delete a published tag. If a release went wrong:
  fix it and release the next patch version.
- **Secrets:** no tokens or phone numbers in code, tests, commits, logs or CHANGELOG. Tests use
  invented values. Never print a token, not even partially.
- **Prefer a well-known crate to hand-written code.** For parsers, protocols, formats and crypto,
  use a well-known, maintained crate rather than writing your own: pure Rust, with ring or
  RustCrypto for crypto (no aws-lc or OpenSSL), and `cargo deny check` green. Write the code
  yourself only where the output must deliberately be exact and no crate gives it (the grapheme
  clusters in `src/format/`, `Date.parse` in `src/js/date.rs`). Ask before adding a new direct
  dependency. The dependencies are in `Cargo.toml`, each with a comment on why (tokio, reqwest
  with rustls/ring, axum, rusqlite, jiff, regex, serde, url, percent-encoding, encoding_rs,
  htmlize). The binary is statically linked (musl) and runs in `scratch`, so nothing may need
  files from the system at runtime (certificates and time zones are embedded).
- **The golden files are the contract.** `testdata/golden/` holds the TypeScript version's outputs.
  Don't change them because a test fails; if a behavior changes on purpose, update the file by hand
  and describe the difference in `testdata/golden/README.md`.
- **The container runs read-only** (`read_only: true`) as 1000:1000 in a `scratch` image. The code
  only writes to `/data` (the database) and `/tmp` (the health file).
- **Measure memory** when something might affect it (new dependency, new cache, larger changes to
  parsing): `docker stats` and `RssAnon` in `/proc/<pid>/status` for the container's process,
  before and after.

## Developing and testing

Rust is pinned in the `Dockerfile` (`rust:X.Y.Z-alpine`). With Rust installed:

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Without Rust, or to run exactly what CI runs: `docker build --target test .`

Add or update tests for every behavior change.

The grapheme tables in `src/format/tables.rs` are generated from the Unicode Character Database by
`examples/gen_grapheme_tables.rs`; see the comment there. Only change the Unicode version together
with `testdata/unicode/GraphemeBreakTest.txt`. They are hand-written because `unicode-segmentation`
(1.14.0, Unicode 18.0) fails four cases of Unicode's own GraphemeBreakTest (GB9c: a virama
followed by a consonant without a consonant before it); check again before switching.

### Dry run against real feeds

Build the image and run one round in dry-run mode (`DRY_RUN=1`, `ONCE=1`). Nothing is posted, and
everything written to the database is rolled back. With a real token the account is checked too
(read-only); pass it in through the environment without printing it.

```sh
docker build -t masto-rss:dev .
mkdir -p data
docker run --rm --read-only --tmpfs /tmp -v "$PWD/data:/data" \
  -e DRY_RUN=1 -e ONCE=1 -e STATUS_PORT=0 \
  -e MASTODON_URL=https://mastodon.example \
  -e FEED_NEWS_URL=https://example.com/feed/ -e FEED_NEWS_TOKEN \
  masto-rss:dev
```

With an empty database every feed should log "new feed", and `would post:` shows the posts' text as
it would look. `data/` is ignored by git. Delete it afterwards.

## Commits

Conventional Commits with an English subject: `feat: …`, `fix: …`, `docs: …`, `chore: …`,
`test: …`, `refactor: …`. A breaking change gets `!` (`feat!: …`) and an explanation in the body.
Release commits are created by `scripts/release.sh` (`chore(release): vX.Y.Z`); don't write them by
hand.

## Versioning (semver)

What counts as what. "The user" is whoever runs the container, i.e. the compose file and the
accounts posted to.

| Type | When | Examples |
|---|---|---|
| **Major** (`2.0.0`) | The compose file must change for things to work as before | An environment variable is renamed or removed; a template field is renamed; the database needs a manual step; an image change that requires compose changes |
| **Minor** (`1.1.0`) | New backwards-compatible feature | New optional environment variable; images with alt text; filters; a new template field |
| **Patch** (`1.0.1`) | Fix or maintenance without visible behavior change | Bug fix; updated dependency or base image; better log text |

The image is tagged `X.Y.Z`, `X.Y` and `X`. Anyone running `:1` gets minors and patches on the next
`docker compose pull`; a major requires changing the tag in the compose file.

## Release notes (CHANGELOG.md)

Release notes are written **as you go** in `CHANGELOG.md` under `## [Unreleased]`, in the same
commit as the change. On release, `scripts/release.sh` moves them under a new version heading, and
GitHub Actions uses exactly that section as the GitHub Release text.

- Write in English, for whoever runs the service: what is different and what they need to do, not
  how the code changed.
- Use the headings `### Added`, `### Changed`, `### Fixed`, `### Removed` and `### Security`, in
  that order, only the ones needed.
- Mention new or changed environment variables by name and default value.
- A major starts with `### Required when upgrading` with exact steps (for example which line in the
  compose file to change).

`scripts/release.sh` stops if `Unreleased` is empty.

## Cutting a release

Prerequisites: the working tree is clean, `main` is pushed, and CI on `main` is green
(`gh run list --limit 3`).

1. **Check `CHANGELOG.md`.** Everything changed since the previous version should be under
   `## [Unreleased]`. Compare with `git log --oneline v$(cat VERSION)..HEAD`.
2. **Choose the version** from the table above and **ask the owner** before continuing, with the
   version number and release notes as the basis.
3. **Create the version:**
   ```sh
   scripts/release.sh patch   # or minor / major / an exact number like 1.2.0
   ```
   The script checks that the working tree is clean and that `Unreleased` isn't empty, and runs
   fmt, clippy and the tests in the Dockerfile's test target. It then writes the version to
   `VERSION`, moves `Unreleased` to the new version with today's date, commits
   (`chore(release): vX.Y.Z`) and creates an annotated tag `vX.Y.Z`. If it aborts: fix the cause
   and run it again.
4. **Publish:**
   ```sh
   git push --follow-tags
   ```
5. **Follow the build:**
   ```sh
   gh run watch "$(gh run list --branch "v$(cat VERSION)" --limit 1 --json databaseId --jq '.[0].databaseId')" --exit-status
   ```
   The `publish` job checks that the tag matches `VERSION`, builds and pushes the image with the
   tags `X.Y.Z`, `X.Y` and `X`, and creates a GitHub Release with the section from `CHANGELOG.md`.
6. **Check the release:** `gh release view vX.Y.Z`.
7. **Deploy** as described in `AGENTS.local.md`, if it exists, and ask the owner first.

### If something goes wrong

- **CI fails on the tag:** nothing has been published if it failed before the build, but the tag
  remains. Fix it on `main`, add a line about the fix under `Unreleased` and release the next patch
  version. Don't delete the tag.
- **The new version doesn't work in production:** temporarily pin the compose file to the previous
  version, for example `ghcr.io/maxbengtzen/masto-rss:1.0.3`, and release a fix. Then switch back
  to `:1`. The database is the same in all 1.x, so you can roll back without touching it.
- **`scripts/release.sh` says Unreleased is empty:** write the release notes first (see above) and
  commit.

## Maintenance

- **Dependencies:** Dependabot watches `Cargo.toml` (weekly), the Rust image in the `Dockerfile` and
  GitHub Actions (monthly). `cargo deny` runs weekly and on every push. An updated dependency is
  released as a patch version.
- **Rust:** the `Dockerfile` builds with `rust:X.Y.Z-alpine` and runs in `scratch`. A new Rust
  version is changed in the `Dockerfile` (and `rust-version` in `Cargo.toml` when needed) and
  released as a patch version.
