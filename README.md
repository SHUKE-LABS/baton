# Baton

Baton is a Rust-based agent harness focused on making AI-to-AI communication
more reliable, structured, and efficient.

Human intervention remains available, but human-first interaction is not the
center of the design.

## Status

The current blessed release is `v0.24.0`.

Baton's default build is **harness-only**: it ships the agent-to-agent
substrate — the `baton.message/v1` envelope, the file mailbox (`baton serve` /
`send` / `status`), the external-agent seam (`serve --agent-cmd`, where a
full-tooled agent CLI owns its own provider), the N-party `converse-ring`
driver, trail recording and replay (`baton log`), role identity
(`baton roles`), and the host-owned supervisor (`baton service` / `baton
task`). It carries **no provider client and needs no API key**: every reply is
produced by an external agent process of your choosing.

The in-process provider path — the Claude-compatible Messages client behind
`baton ask`, `baton session`, `baton exchange`, and provider-backed `baton
converse`/`serve` — is kept behind an opt-in `local` Cargo feature as a legacy
escape hatch and is scheduled for removal; use
[`SHUKE-LABS/leg`](https://github.com/SHUKE-LABS/leg) (a standalone CLI
carrying those verbs) or an external agent instead.

## Documentation

Everything past this page is reference. Start with the map, then read the one
page for what you are doing.

**Concepts**

- [docs/architecture.md](docs/architecture.md) — read this first: what Baton is,
  the **two participant paths** (external-agent wrapper vs. Baton-owned Messages
  client), the module layout, and the CLI-verb → A2A-model map.
- [docs/protocol.md](docs/protocol.md) — read this when you serialize against
  Baton: the `baton.message/v1` envelope, the `baton.exchange/v1` event schema and
  its nesting, the trail JSONL / replay / merge semantics, and the `baton log`
  verbs that read them.

**Using the CLI**

- [docs/configuration.md](docs/configuration.md) — read this when you configure a
  process: the environment-variable table, role homes (`roles/<name>/`), per-role
  session recording, and the provider transport those settings drive.
- [docs/conversations.md](docs/conversations.md) — read this when you drive a
  conversation: `ask`, `session` (and `--resume`), `exchange`, `converse`, and
  `converse-ring`.
- [docs/mailbox.md](docs/mailbox.md) — read this when agents talk asynchronously:
  the inbox-in/outbox-terminal delivery model, `serve`, `send`, `status`,
  `mailbox prune`, the at-least-once contract, the routing registry, and the
  session manifest.
- [docs/external-agent.md](docs/external-agent.md) — read this when a mailbox seat
  should be a full-tooled agent CLI rather than one provider call
  (`serve --agent-cmd`).
- [docs/service.md](docs/service.md) — read this when a `serve` session must
  outlive the process that launched it: `baton service` ownership, control
  surface, lifecycle, and systemd/launchd setup.
- [docs/mat-adapter.md](docs/mat-adapter.md) — read this when integrating mat:
  the optional `mat` feature's `baton mat send` contract over the generic
  `send --session`/`--require-live`/`--origin` primitives.

**Project**

- [docs/versioning.md](docs/versioning.md) — read this before cutting or pinning a
  release: the automated release calculation and the no-retagging baseline.
- [docs/development.md](docs/development.md) — read this before opening a PR: the
  CI gates to run locally.

Run `baton --help` (or `baton -h`) for the current command synopsis. Run
`baton --version` (or `baton -V`) to print the installed crate version. These
global flags need no Baton configuration or provider credentials. A third
global flag, `baton <cmd> --pretty` (accepted before or after the subcommand),
renders the JSON-facing inspection commands (`status`, `mailbox prune`,
`service status`, `task status`, and the `send`/`exchange` reply envelopes) as
multi-line indented JSON for humans; without it the output stays one minified
line for `jq` pipelines.

## Install

For a registry-native install, use the npm package. The root package contains
the command shim and selects the matching native package from npm's registry;
it never downloads a binary from GitHub at install time:

```bash
npm install --global @shukelabs/baton
baton --version
```

This installs the official release. When
[release channels](docs/versioning.md#release-channels) are on, it moves once a
day at most, unless an urgent fix is promoted, and
`npm i -g @shukelabs/baton@beta` installs the newest test build of `main`. When
they are off, every merge to `main` is an official release.

The supported npm platforms are Linux x64 and arm64, macOS x64 and arm64, and
Windows x64. Unsupported operating-system or CPU combinations fail with a
clear platform-not-supported message rather than selecting a wrong-architecture
binary.

A global install also places the native binary at `~/.local/bin/baton` (this
runs automatically as part of `npm install -g`; it is skipped for a
non-global install). Re-run it manually after an upgrade, or whenever the
lifecycle script didn't run (`--ignore-scripts`, or a package manager that
blocks install scripts by default, such as pnpm and yarn):

```bash
baton install               # installs to ~/.local/bin
baton install --prefix /usr/local/bin
```

On Unix, a global npm upgrade is safe while `baton service run` is live. The
running service keeps the old version until it is restarted; see
[Upgrading the `baton` binary under a live service](docs/service.md#upgrading-the-baton-binary-under-a-live-service-unix).

Running the shim without a native binary in place prints a one-time hint to
re-run `baton install`. Supervised or service deployments (systemd, launchd,
or a process manager like `mat`) should point at the installed native binary
directly rather than the shim — it avoids the extra shim process and its
orphaned-child risk on shutdown.

The primary install path is a prebuilt, checksummed archive from the current
blessed release. Release assets use this constructible pattern:

```text
https://github.com/shukebeta/baton/releases/download/v<version>/baton-<version>-<target>.<archive>
```

Supported targets are `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`x86_64-apple-darwin`, `aarch64-apple-darwin`, and
`x86_64-pc-windows-msvc`. Set `<version>` to the release shown in the Status
section and choose `.tar.gz` for Unix targets or `.zip` for Windows. Each
archive contains only `baton` (or `baton.exe`) at its root.

For example, from a shell with `curl`, `sha256sum`, and the appropriate archive
tool available:

```bash
version="<version>"
target="<target>"
archive="baton-${version}-${target}.tar.gz" # use .zip for Windows
base_url="https://github.com/shukebeta/baton/releases/download/v${version}"

curl --fail --location --remote-name "${base_url}/${archive}"
curl --fail --location --remote-name "${base_url}/SHA256SUMS"
grep -F "  ${archive}" SHA256SUMS | sha256sum --check -
tar -xzf "${archive}" # use unzip for the Windows .zip
```

Put the extracted executable on your `PATH`. On macOS, use
`shasum -a 256` in place of `sha256sum` when checking the selected checksum.

If a Rust toolchain (≥ 1.89) is available, the from-source alternative is:

```bash
cargo install --git https://github.com/shukebeta/baton --tag v0.24.0 --locked
```

This puts `baton` on your PATH. The `--locked` flag is **required**: without it
`cargo install --git` ignores the tracked `Cargo.lock` and resolves fresh
dependency versions, losing the reproducibility the lockfile exists to
guarantee. `--tag <tag>` pins the build to a blessed commit;
`cargo install --git … --rev <sha> --locked` pins just as immutably if you prefer
a raw SHA — the tag is the human-memorable name and GitHub releases anchor over
it.

Consumers stay frozen by pinning a tag, and upgrade by re-pinning a newer tag
deliberately. Pinning is the churn-control mechanism. [`CHANGELOG.md`](CHANGELOG.md)
records what each tag bump includes — read it before re-pinning.

Re-pinning and reinstalling over an installed `baton` while `baton service run`
is still live is safe on Unix — see
[Upgrading the `baton` binary under a live service](docs/service.md#upgrading-the-baton-binary-under-a-live-service-unix)
in `docs/service.md`.

### Upgrading a release-archive install

`baton upgrade` replaces a standalone release-archive install with another
GitHub Release. It downloads only the selected archive and its `SHA256SUMS`
with the system `curl` and `tar`, and verifies the checksum before it touches
the installed binary.

```bash
baton upgrade --check              # report only (JSON); never asks, changes nothing
baton upgrade --adopt              # once: verify this binary, record its receipt
baton upgrade                      # upgrade to the latest release
baton upgrade --version <version>  # or to a given release, older ones included
```

- **Adoption.** Only an adopted binary is ever replaced. `--adopt` requires the
  installed file to be byte-identical to the binary in its own version's
  checksummed archive. It writes a receipt to
  `<baton home>/upgrade/receipt-<key>.json` that binds the canonical path,
  version, archive digest, and executable digest. If any of them stops
  matching (another installer replaced the file, say), upgrades stop until you
  re-adopt.
- **Managed installs.** Cargo (`~/.cargo/bin`, `$CARGO_HOME/bin`), npm
  (`node_modules`), and OS-package-manager paths (Homebrew, Nix, snap,
  `/usr/bin`, Scoop, Chocolatey, WinGet) are never adopted or overwritten.
  Upgrade them with their owner:
  `cargo install --git https://github.com/shukebeta/baton --tag v<version> --locked`,
  `npm update -g @shukelabs/baton` (then `baton install` on Unix), or the
  package manager.
- **Confirmation.** `--adopt` and upgrades ask first; pass `--yes` when stdin
  is not a terminal.
- **Recovery.** A failed download, checksum, replacement, or post-install
  `--version` check restores the previous binary and receipt and says so. If
  the restore itself fails, the error prints the exact `mv` to run. After a
  successful upgrade, `baton upgrade --version <previous> --yes` goes back.
- **Live services.** Unix keeps a live `service run` and its sessions running;
  Windows defers. See
  [`baton upgrade` and a live service](docs/service.md#baton-upgrade-and-a-live-service).

The automated release calculation and its no-retagging baseline are documented
in [docs/versioning.md](docs/versioning.md).

**Historical v0.1.0 baseline.** At the initial release, neither the Rust
library API nor the CLI flag surface was promised stable; the CLI was only the
*intended* integration surface, and pinning a tag was how a consumer insulated
itself from change. That baseline shipped no crates.io publish, no prebuilt or
cross-platform binaries (no homebrew / apt), and no supported library-
dependency recipe — baton compiled as lib+bin, but crate consumption was
unsupported at v0.1.0 because the module layout was intentionally thin and
would be reworked.

## Quickstart

To see the whole A2A loop end-to-end — with no API key, no network, and no
provider at all — run:

```bash
./scripts/quickstart.sh
```

Every participant is a tiny shell "agent" wired in over `--agent-cmd`, exactly
like a real external agent CLI (`claude -p`, `codex exec`, `leg exchange`, ...)
would be. The script drives both A2A surfaces:

1. **`baton converse-ring`** — a governed two-party conversation between two
   independent `serve --agent-cmd` peers (the mailbox/external-agent
   equivalent of `baton converse`), driven to the turn-cap.
2. **`baton serve --agent-cmd` + `baton send --await`** — an asynchronous
   mailbox round-trip: the script waits for `serve` to report readiness, then
   `serve` answers a request dropped into an inbox and `send` consumes the
   correlated reply.

The resulting JSONL trails are written under `target/quickstart/`
(`converse-trail.jsonl` and `serve-send-reply.jsonl`); the script prints each
path and exits 0. It needs only a Rust toolchain — nothing leaves your machine
and no credential is read.

### Swap in a real agent

The stub agents prove **plumbing and reproducibility**: that the commands wire
together and terminate deterministically. To make it a real demonstration,
point `--agent-cmd` at your own agent CLI and give each peer its own identity
(see [docs/external-agent.md](docs/external-agent.md)):

```bash
# In one shell: a long-lived responder backed by a real agent.
baton serve --inbox /tmp/mbox/inbox --outbox /tmp/mbox/outbox \
  --agent-cmd claude \
  --agent-arg -p --agent-arg --dangerously-skip-permissions
# In another: post a request and read the correlated reply.
baton send --inbox /tmp/mbox/inbox --outbox /tmp/mbox/outbox \
  --await --body "Ping over the mailbox."
```

The agent owns its own model, credentials, and MCP config; baton owns only the
mailbox plumbing, which is identical either way. For the provider-backed chat
verbs (`ask`, `session`, `exchange`), use
[`SHUKE-LABS/leg`](https://github.com/SHUKE-LABS/leg) or build baton from
source with `--features local` (legacy; scheduled for removal).

### Pick managed service sessions

When several `baton service` sessions are running, open the native picker from
the host:

```bash
baton pick
baton pick --control /path/to/service-control
```

The default control directory is the same per-user service directory used by
`baton service` (`$BATON_HOME/service`, or `$HOME/.baton/service`). Use
`↑`/`↓` or `j`/`k` to select a session, `Enter` to view its bounded log tail,
`m` to compose an operator message, `Enter` to send it, and `Esc` to cancel
composition or return to the list. `q` quits outside composition, `Ctrl-C` or
`Ctrl-Q` always quits, and inside composition `q` is ordinary message text.
Pasted lines stay together as one message, which only `Enter` sends (not on
Windows, where each pasted line end still counts as `Enter`). After a failed
send, the text stays in the prompt with the error: `Enter` tries again and
`Esc` discards it.
`busy` means the live service has a live mailbox worker processing a claim;
`idle` means it is live with no claim; `failed` covers dead or unverified
service processes, stale claims, missing mailbox daemons, and a non-zero worker
error streak.

A dead session leaves the list 7 days after it was last seen alive;
`baton service run --session-retention <duration>` (e.g. `12h`, `30d`) changes
that limit. See
[Dead session retention](docs/service.md#dead-session-retention).

A session without a role is listed by its inbox path, and its tail shows the
newest messages in its mailbox.

While an external agent runs a turn, the tail also shows its live transcript, if
the agent writes that file's absolute path to the file named by
`$BATON_TRANSCRIPT_FILE`. See
[Live transcript](docs/external-agent.md#live-transcript-baton_transcript_file).

The picker reads service records, mailbox state, role JSONL trails, saved agent
diagnostics, and (on Unix) service stderr. It watches those paths with the
platform's native filesystem watcher and also refreshes every 5 s, so a dead
session shows as `failed` without a key press; composing a
message is the explicit exception and enqueues it through the selected session's
live mailbox. Missing or torn log tails are shown as available, and Windows
simply omits the Unix-only service-stderr source. Running it from inside a
Linux PID-isolated session is refused because that namespace cannot reliably
probe host session PIDs.
