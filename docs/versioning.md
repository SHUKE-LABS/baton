# Release versioning

Baton releases are tagged by [release.yml](../.github/workflows/release.yml),
which uses the sourceable helpers in [release.sh](../scripts/release.sh). The
workflow calculates the next version from the commit that reached main or
master, updates both Cargo.toml and Cargo.lock, commits those files, and tags
that exact commit.

## The rule

The version encodes the cumulative number of released feature commits:

    feature bump: minor += 1; major += minor / 100; minor %= 100; patch = 0
    patch bump:   patch += 1

major * 100 + minor is the feature-count portion of the version. The 100th
feature therefore carries v0.99.x to v1.0.0; the major component is a
mechanical counter, not a declaration of semver compatibility.

Every non-feat conventional-commit type, and every non-conventional subject,
is a patch bump. A feature bump always resets patch to 0.

The classifier recognizes optional scopes and !, so feat(core): ... and feat!:
... both take the feature path. A BREAKING CHANGE: footer does not force a
major bump: it follows the commit's type, and a feat with that footer still
takes the ordinary feature path.

The latest-release lookup considers only valid release tags reachable from the
workflow's current `HEAD` on main or master. A tag outside that history affects
the release sequence only when it already holds the next version: `create-tag`
then takes the next free patch number and names each skipped tag in a warning.
It never moves or deletes the existing tag.

## Release channels

The repository variable `RELEASE_CHANNELS` decides what a merge publishes.
While it is not `true`, every merge is an official release: npm `latest` and
the latest GitHub Release move each time, and no promotion runs.

When it is `true`, there are two channels:

| Channel | npm | GitHub Release | Moves |
|---|---|---|---|
| Test build | `npm i -g @shukelabs/baton@beta` | prerelease | on every merge |
| Official | `npm i -g @shukelabs/baton` | latest | by promotion |

A promotion makes an existing test build official. It creates no tag, build or
publish. `release.yml` runs it daily at 14:00 UTC, and on demand:

```bash
gh workflow run release.yml                    # the newest complete version
gh workflow run release.yml -f version=0.23.1  # a named version
```

The daily run takes the highest version that has a published GitHub Release and
whose six packages npm serves. The workflow takes a Release out of draft as its
last step, so a run that failed earlier is never chosen. The promotion points
npm `latest` of the root package at that version and marks its GitHub Release
as the latest full release; a side that is already there is left alone. The
platform packages need no tag, because the root pins their exact versions. If
npm or GitHub gives no clear answer, the job fails and changes nothing.

A named version must be complete too, but it may be older than the current
official one. Such a hold-back lasts only until the next daily run, which again
picks the newest complete version, so merge the fix or revert before then.

`baton upgrade` follows the latest GitHub Release, so it stays on the official
channel unless `--version` names a test build.

To turn the channels on, first select "Allow npm dist-tag" for the trusted
publisher of `@shukelabs/baton` on npmjs.com, then set `RELEASE_CHANNELS` to
`true`. Without that permission merges still publish to `beta`, but promotions
fail and `latest` stops moving.

## README release pin

`README.md` names the current blessed release in its status section and pins
the install command to the same tag. Both markers must match the package
version in `Cargo.toml`, which must also match Baton's entry in `Cargo.lock`.
Run `bash scripts/release.sh verify-docs` to check that contract; CI and the
release workflow run it automatically. When `create-tag` calculates a new
release, it updates both README markers before committing the release files,
so a new tag cannot leave the primary install path on the previous artifact.

## Generated changelog

`CHANGELOG.md` is generated, not hand-maintained. `bash scripts/release.sh
generate-changelog [output-path]` rewrites it from the release tags reachable
from `HEAD`; pass `-` to print to stdout instead. Tags are walked newest-first
and consecutive tags sharing a committer date are merged into one
`## <newest> … <oldest> (<date>)` section, so a day that cut several tags reads
as one release. Commit subjects are bucketed by conventional-commit type into
`Features`, `Fixes`, `Refactors`, `Performance`, `Docs` and `Other Changes`, in
that fixed order, and empty sections are omitted. Any subject containing
`[skip ci]` is dropped, which is what keeps `chore(release):` and
`docs: regenerate changelog` commits from appearing as entries.

The release workflow regenerates the file after `create-tag` and commits the
result as its own `docs: regenerate changelog [skip ci]` commit, created only
when the file actually changed. It cannot be folded into the release commit:
`create-tag` tags `HEAD`, so amending that commit would leave the tag pointing
at an orphan. Because the changelog commit's parent carries the tag, the job
still pushes branch and tag together in its single `git push --atomic`. If main
moved after the checkout, git rejects both, and the run for the newer commit
releases the work. Generation is idempotent, so a run whose changelog is already
current produces no diff and therefore no commit.

## Published binaries

The same workflow run builds and publishes a GitHub Release after the tag job
finishes. The build matrix uses a native runner for each of these targets. The
`aarch64-apple-darwin` runner is the organization's own Mac; the others are
GitHub-hosted:

    x86_64-unknown-linux-gnu
    aarch64-unknown-linux-gnu
    x86_64-apple-darwin
    aarch64-apple-darwin
    x86_64-pc-windows-msvc

Every build runs `cargo build --locked --release`. The resulting archive names
are `baton-<version>-<target>.tar.gz` for Unix targets and
`baton-<version>-<target>.zip` for Windows. Each archive contains one binary at
its root. The published `SHA256SUMS` asset covers all five archives, so a
consumer can construct the download URL from a version and target without an
API query.

The publish job depends on every matrix build and stages the release as a draft
until all archive uploads succeed; only then is the release made public. Its
notes come from `bash scripts/release.sh generate-release-notes <tag>`, which
renders commits after the previous reachable tag. This is intentional: the
workflow adds the generated `CHANGELOG.md` in a commit after the tag, so reading
the tagged tree alone would otherwise return the previous release's changelog.

`baton upgrade` consumes exactly these assets and is the supported
self-upgrade source. It follows `releases/latest` to the newest tag (or takes
`--version`) and downloads the host target's archive and `SHA256SUMS`. It
installs only after the archive digest matches. Any x86_64 Windows build
upgrades from the `x86_64-pc-windows-msvc` archive. npm and Cargo installs
stay with their own installers. The receipt and adoption rules are in the
README's [upgrade section](../README.md#upgrading-a-release-archive-install).

## Published npm packages

The same `publish` job also publishes six npm packages per release:
`@shukelabs/baton` (the install shim) and one native package per platform —
`@shukelabs/baton-linux-x64`, `-linux-arm64`, `-darwin-x64`, `-darwin-arm64`
and `-win32-x64`. Each is packed with `npm pack` into `npm-tarballs/`, checked
against `npm-SHA256SUMS` (published alongside `SHA256SUMS`), and published
with `npm publish "./npm-tarballs/<tarball>"` (plus `--tag beta` for a
[test build](#release-channels)) by
`scripts/release.sh publish-npm-packages`. The `./` prefix is required: a
bare `<dir>/<file>` path (no `./` or other unambiguous prefix) is parsed by
npm as GitHub shorthand rather than a local file, which fails the publish
before it ever reaches the registry. `tests/release_test.sh` guards this
contract directly against the script.

npm accepts a publish before it serves the version, and it makes packages
visible in any order. The step therefore publishes the five platform packages,
waits until the registry returns 200 for each of them, and only then publishes
the root. After 30 minutes it fails, names the missing packages, and leaves the
root unpublished. To finish such a release, use "Re-run failed jobs" on that
run: packages that npm already serves are skipped. On a rerun, a failed
`npm publish` can mean that npm accepted the version earlier, so the step waits
for the registry to serve it and fails at the same limit if it does not.

## Backfilling an existing tag

If a release is tagged but a later step (npm publish, the GitHub Release)
fails or is skipped, first re-run the failed jobs of that run while its build
artifacts exist. If that cannot finish it, don't start a new `release.yml` run:
it only tags whatever is currently at `HEAD` and cannot retarget a past tag.
Instead add a temporary `workflow_dispatch` workflow (`backfill-<tag>.yml`) that
reuses `release.yml`'s build/publish steps against the existing tag, dispatch
it, verify the packages and release (with [release channels](#release-channels)
on, publish it as a test build), then remove the temporary workflow in a
follow-up PR.
This was done for `v0.5.1`.

## Baseline and no-retag boundary

v0.1.0 is the historical baseline. The next feature release from it is v0.2.0;
existing tags are never rewritten. If the release workflow is re-run for a
commit already carrying a valid release tag, it returns that tag without
changing the manifest, lockfile, or commit history.

Release tests cover the baseline boundary, mid-range and carry calculations,
invalid tags and bump kinds, conventional-commit classification, the
manifest/lockfile/tag consistency contract, promotion (version selection,
failures that change nothing), and changelog generation (date
grouping, bucket order, `[skip ci]` filtering, idempotency, and single-tag
release-note rendering).
