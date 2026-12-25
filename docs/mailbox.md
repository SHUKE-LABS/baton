# Mailbox transport: `serve`, `send`, `status`

The asynchronous, file-backed transport: a long-lived responder, the client that
posts to it and consumes the correlated reply, the liveness probe over the same
mailbox, the operator prune that bounds its dedup ledger, and the routing registry
that resolves a role name to a mailbox pair.

## Delivery surfaces: inbox in, outbox terminal

Every verb below describes one mailbox surface correctly in isolation, but the
fact that matters for reasoning about the transport as a whole is this:
**an inbox is the only surface a message can be delivered to, and an outbox is
a terminus, not a send queue.**

1. `<inbox>/pending/` is the only place a message can be delivered to. `send`
   writes there, either directly via `--inbox` or resolved by name via
   `--registry`.
2. `serve` claims a request from `pending/`, runs it through the participant
   seam, writes the reply to `<outbox>/<request message_id>.json`, and retires
   the request to `done/`.
3. **Nothing in baton reads an outbox and forwards it.** An outbox is a
   per-request archive of what this daemon answered — written and sealed.
4. The outbox has exactly two documented consumers: `send --await` (which
   atomically renames the file out to claim it) and a human or tool reading it
   for forensics. **A deployment which never calls `send --await` never reads
   its outboxes** — that is a supported configuration, not an oversight; see
   [`--retention`](#retention-pruning-from-the-daemon-baton-serve---retention)
   and [`mailbox prune --outbox`](#pruning-the-dedup-ledger-baton-mailbox-prune)
   for bounding its growth.
5. The only path by which a reply reaches a peer's inbox is an explicit send
   into that inbox — either a fresh `baton send`, or `serve`'s [routed
   reply](#routing-a-reply-into-the-senders-inbox-send---reply-to--serve---registry)
   (`send --reply-to` + `serve --registry --role`), which bypasses the outbox
   rather than copying from it.

```mermaid
flowchart LR
  subgraph A["peer A"]
    AI["inbox/pending"]
    AO["outbox<br/>(archive)"]
  end
  subgraph B["peer B"]
    BI["inbox/pending"]
    BO["outbox<br/>(archive)"]
  end
  A0(["baton send --to B"]) --> BI
  BI -->|"serve claims"| BS["serve --agent-cmd"]
  BS -->|"reply"| BO
  BS -.->|"only with send --reply-to + serve --registry --role"| AI
  BO -.->|"only baton send --await"| A0
  BO -.-x|"never forwarded"| AI
```

## Serving a mailbox (`baton serve`)

Where `exchange` is a synchronous round-trip over pipes, `baton serve` gives that
exchange an **asynchronous, addressable** home on disk: a sender drops a
`baton.message/v1` request file into an inbox, and a long-lived `serve` process
picks it up later, answers it through the same participant seam, and writes the
reply to an outbox. Everything is a file — the reach is the filesystem, not a
socket.

```
baton serve --inbox <dir> --outbox <dir> [--poll-ms <n>] [--retention <duration>] [--once]
            [--agent-cmd <program> [--agent-arg <arg>]... [--agent-cwd <dir>] [--agent-timeout-ms <n>]
             [--agent-output raw|json [--agent-result-key <key>]]
             [--agent-batch-max <n>] [--agent-input body|batch-json]]
            [--role <name>] [--registry <path>]
baton serve --stop --inbox <dir>
```

- `--inbox <dir>` — the mailbox root. `serve` manages `pending/`, `claimed/`, and
  `done/` subdirectories under it.
- `--outbox <dir>` — where response envelopes are written.
- `--poll-ms <n>` — inbox poll interval in milliseconds (default `500`).
- `--retention <duration>` — prune the `done/` ledger and this outbox between
  polls (at most once per 60 s); omitted, nothing is ever pruned automatically
  (see [Retention pruning](#retention-pruning-from-the-daemon-baton-serve---retention)).
- `--once` — drain everything currently pending, then exit (cron-friendly);
  omitted, `serve` polls the inbox until terminated.
- `--agent-cmd <program>` — host the role with an **external agent** (see
  [External-agent role](external-agent.md#external-agent-role---agent-cmd)).
  This is the only answering path a default, harness-only build has — `serve`
  refuses to start without it (an in-process provider fallback exists only in
  legacy `--features local` builds). Its `--agent-timeout-ms` bound defaults to
  `600000`; **`--agent-timeout-ms 0` is the explicit no-deadline mode** — the
  turn runs until the agent finishes (no read deadline, no synthesized timeout
  error) — while a positive value is a bounded read timeout. `serve --stop`
  remains a between-messages cooperative request: it does not interrupt an
  in-flight turn (bounded or not); `service stop` / `service teardown` are what
  terminate an in-flight turn's whole process tree (see
  [Service](service.md#lifecycle-contract)).
- `--agent-batch-max <n>` (requires `--agent-cmd`) — claim up to `n` pending
  messages into **one** `--agent-cmd` invocation, fanning its single reply
  back to every claimed member instead of running once per message; omitted
  (or `1`), behavior is unchanged. `--agent-input body|batch-json` (requires
  `--agent-cmd`) selects the child's stdin shape — `body` (default) is the
  raw message body and is only valid at batch size `1`; `batch-json` is
  `{"batch": [<envelope>, ...]}` and is required whenever
  `--agent-batch-max` is above `1`. See [Batching in the external-agent
  role](external-agent.md#batching---agent-batch-max--agent-input) for the
  full contract (stdin shape, `BATON_BATCH_SIZE`, per-member fan-out,
  all-members failure). `--stop` is observed **between** batches, never
  while one is being filled or answered — see
  [Shutdown](#shutdown-cooperative-graceful-stop).
- `--role <name>` — resolve the answering identity from the role's
  [home directory](configuration.md#role-homes-rolesname) (`roles/<name>/`), so a party is stood
  up by name instead of hand-assembled env vars. In-process mode (legacy
  `--features local` builds) feeds the role's
  layered config (model, base URL, credential, system prompt, timeouts) to the
  provider call; agent mode fills `--agent-cwd` from the role's `cwd` when the
  flag is not passed — baton stops there, since it carries no other
  agent-specific knowledge. **Explicit flags and env always override the role**
  (`flag > env > role config > defaults > default`). With `--role`, each answered
  exchange is also recorded as a per-role
  [session](configuration.md#per-role-session-recording) under
  `roles/<name>/sessions/<conversation_id>.jsonl`.
- `--registry <path>` — routing table (same format/loader as `send`/`status`;
  see [Routing registry](#routing-registry-name--mailbox)); requires `--role`,
  since a routed reply's derived id names this daemon by role. Loaded once at
  startup, fail-fast. See [Routing a reply into the sender's
  inbox](#routing-a-reply-into-the-senders-inbox-send---reply-to--serve---registry).
- `--stop` — cooperatively stop the `serve` running on `--inbox` (see
  [Shutdown](#shutdown-cooperative-graceful-stop)); takes only `--inbox`.

Without `--agent-cmd` (legacy `--features local` builds only), each side
configures the answering participant exactly as `exchange`/`ask` do
(`BATON_MODEL`, `BATON_SYSTEM_PROMPT`, the credential env, `BATON_EVENT_LOG`),
so a served message runs the identical exchange and records the same trail. A
`--role` supplies these same values from the role's home when the env leaves
them unset.

After participant setup, mailbox lock acquisition, stale-stop handling, and
stale-claim reclamation all succeed, `serve` writes and flushes the exact line
`baton serve: ready` to stdout before it begins polling. A launcher may use this
line as a readiness barrier; it is not emitted when startup fails and it does
not claim that any request has been answered yet.

### Delivery: atomic, addressable, crash-safe

A sender delivers by writing a temp file and `rename(2)`-ing it into the inbox,
so `serve` never observes a partial envelope. Each message then moves through one
atomic rename per state: `pending → claimed → done`. A crash mid-answer leaves
the message in `claimed/`; the next start **reclaims** it back to `pending/`, so
no in-flight message is lost. With `--agent-batch-max` above `1`, a crash mid-run
leaves every member of that batch in `claimed/`, and the next start reclaims and
redelivers all of them the same way — reclaim is per-request, so batching changes
nothing about how many messages a crash can strand or how they come back. A single `serve` answers pending messages in
delivery-time (FIFO) order — ascending mtime, ties broken by file name — not the
filesystem's directory-listing order. The response is written to
`<outbox>/<request message_id>.json` — keyed by the *request* id (the reply's
`in_reply_to`), so a reprocessed message overwrites its own not-yet-consumed
reply instead of leaving a second file.

### Single instance

`serve` takes an exclusive advisory lock (std `File::try_lock`, stable since Rust
1.89) on the mailbox root at startup; a second `serve` on the same root exits
non-zero rather than running concurrently. This is what makes reclaim safe —
reclaim runs only in the one live instance, so it can never move a `claimed/`
message another daemon is mid-answer on. The lock is advisory and per-host:
reliable on a local filesystem, **not** across NFS/network filesystems (a mailbox
shared between hosts reintroduces the race and is out of scope).

### At-least-once semantics

Processing is **at-least-once**, not exactly-once. An abrupt kill (SIGKILL / OOM
/ power loss) between answering and marking `done` is safe for *delivery* — the
message is reclaimed and reprocessed — but that reprocess is a repeat provider
call and may emit a **second** response envelope. Consumers must therefore
correlate/dedup on `in_reply_to` / `conversation_id`. Keyed outbox writes shrink
the common (unconsumed) case to a single file; they do not make it exactly-once.

### Mailbox I/O errors

A failed read, write or rename in the mailbox or outbox does not end a resident
`serve`:

- **Unreadable envelope** — a pending file that cannot be read stays in
  `pending/` and is tried again on every poll, with one warning per file. The
  messages behind it are answered meanwhile. Malformed JSON and invalid UTF-8
  are not read errors: they are moved to `done/` with a warning.
- **Any other mailbox operation** — the failed step alone (stop check, claim,
  reply delivery or completion) is retried after 100 ms, doubling up to 30 s.
  The computed reply is kept in memory: the agent does not run again, and a
  delivered reply is not delivered again. The first failure and the recovery are
  logged. While a step is being retried, no other message is answered.
- **Unrecoverable** — if the inbox directory, or its `pending/`, `claimed/` or
  `done/`, is gone, `serve` exits non-zero. If only the claimed file is gone,
  `serve` warns and continues.

`serve --once` does not retry. It leaves an unreadable envelope in `pending/` and
still exits `0`; any other mailbox error exits non-zero. Errors during startup
also exit non-zero.

### Shutdown (cooperative graceful stop)

A raw `SIGTERM`/`SIGKILL` mid-answer is *safe for delivery* — the message is
reclaimed and reprocessed on the next start — but that reprocess is a repeat
provider call and may emit a second response envelope. To avoid that redundant
reprocess on an *expected* stop (systemd stop, `docker stop`, deploy), stop the
daemon cooperatively instead:

```
baton serve --stop --inbox <dir>
```

`--stop` drops a stop sentinel at the mailbox root; the running daemon consumes
it **between messages** and exits `0`, so an in-flight `respond()` is never
interrupted mid-call. It detects a live daemon by probing the single-instance
lock: if no daemon holds the lock it writes nothing (so a stale sentinel can
never kill a later fresh `serve`) and reports that nothing is running — still
exiting `0`, since a cooperative stop is idempotent. Wire it as systemd
`ExecStop=baton serve --stop --inbox <dir>`.

A stop is also observed while `serve` is backing off from a
[mailbox I/O error](#mailbox-io-errors). It then exits `0` and leaves the message
in `claimed/`; the in-memory reply is lost, so the next start runs the agent for
it again. That includes a message whose reply was delivered but whose move to
`done/` was still failing.

`--stop` is the **only** graceful path: `serve` installs no signal handler and
does not react to a raw `SIGTERM` (Option A semantics — the crash-safe FSM,
without signal reaction, is the shipped default). Graceful completion is bounded
by the supervisor's stop timeout (systemd `TimeoutStopSec`): if the in-flight
message does not finish before it expires, the supervisor signals the daemon
anyway and delivery falls back to the reclaim-and-reprocess path above.

There is also no zero-downtime handover: a restart has a brief window where the
second `serve` is refused until the first exits.

The client side of this mailbox — posting a request and reading the correlated
reply — is [`baton send`](#posting-to-a-mailbox-baton-send).

### Agent stderr capture (`--agent-cmd` only)

When `serve` runs an external agent (`--agent-cmd`), the agent's stderr is
captured on every turn — success and failure alike. Where it ends up depends
on how the turn concludes:

- **Exit 0, turn succeeds** — stderr is persisted to
  `<inbox>/agent-stderr/<message-id>.stderr`.
- **Exit 0, turn fails a decode check** (empty stdout, an unextractable
  result, or an empty result) — stderr is **also** persisted to that same
  path; the delivered `BatonError::Decode` message does not inline it, so the
  file is the only place to see it.
- **Non-zero exit or timeout** — stderr is inlined into the
  `BatonError::Transport` error message instead; nothing is written to disk.

This mirrors the per-task `<control>/task-logs/<task-id>/stderr.log` convention
established by `baton task start` (see [Service § Task
lifecycle](service.md#task-lifecycle-baton-task)). The directory is created on
the first write.

Stderr is capped at **1 MiB** per turn; output beyond the cap is discarded and a
`[truncated at 1 MiB]` marker is appended. The persist is best-effort: a write
failure (disk full, permissions) does not turn a successful agent turn into an
error.

The inbox child `agent-transcript/` holds one small file per running turn, in
which the agent can [name its live
transcript](external-agent.md#live-transcript-baton_transcript_file).

Stdout is capped at **8 MiB** per turn. When output exceeds the cap, the front
of the output is discarded and the final 8 MiB are retained, with a
`[truncated at 8 MiB: output prefix dropped; retained tail begins below]`
marker prepended. Tail retention preserves a final JSON result line for
`--agent-output json` while keeping the daemon's captured reply bounded.

## Posting to a mailbox (`baton send`)

`baton send` is the producer for a mailbox: it drops a `baton.message/v1` request
into `<inbox>/pending/` over the same atomic temp-file + `rename(2)` path `serve`
consumes, and with `--await` reads back the correlated reply. It is the reference
client for `serve`'s at-least-once contract. Unlike `serve` it takes **no**
single-instance lock, so it posts to an inbox a live `serve` already owns; and it
runs no provider call, so it needs no credential.

```
baton send (--inbox <dir> | --registry <path> | --session <manifest>) ((--body <text> | --body-file <path>) [--to <role>] [--reply-to <name>] [--origin <value>] | --in <path>) [--from <id>] [--conversation <id>] [--require-live] [--await [--outbox <dir>] [--timeout-ms <n>]]
```

- `--inbox <dir>` — the mailbox root; the request is written to its `pending/`.
  Exactly one of `--inbox` / `--registry` / `--session` is required; any two
  together fail before anything is written.
- `--registry <path>` — resolve the destination by **role name** instead of a
  path (same registry format as `converse-ring`). The addressee role — the
  `--body` `--to <role>`, or the `--in` envelope's own `to` — is looked up to its
  `{inbox, outbox}` pair; an unknown role fails fast. The registry supplies the
  `--await` outbox, so `--outbox` is not passed with `--registry`.
- `--session <manifest>` — resolve the addressee role through a
  [session manifest](#session-manifest-batonsessionv1) instead: role `<name>`
  maps to `<mailbox_root>/<name>/inbox` (and `/outbox` for `--await`). Routing,
  `--to`, and `--outbox` rules are the same as `--registry`. A missing or
  malformed manifest, or a recipient it does not list, fails before enqueue.
- `--body <text>` — build a request envelope around this body. `--to`/`--from`/
  `--conversation` override its addressing (defaults `agent-b`/`agent-a` and a
  time-derived conversation id); the `message_id` is derived so no external id
  source is needed. With `--registry`, `--to <role>` is required (it is both the
  routing key and the envelope `to`).
- `--body-file <path>` — like `--body`, with the body read from a file
  (verbatim, newlines included). Mutually exclusive with `--body` and `--in`; an
  unreadable or blank file fails before enqueue.
- `--origin <value>` — with `--body`/`--body-file`, stamp the envelope's opaque
  [`origin`](protocol.md#a2a-message-envelope-batonmessagev1) field. The body is
  not modified. A receiving `serve --agent-cmd` passes it to the agent as
  `BATON_ORIGIN` (body mode) or on each envelope (`--agent-input batch-json`).
  Empty or whitespace-only values fail before enqueue; rejected with `--in`.
- `--require-live` — immediately before enqueue, probe the resolved inbox's
  `serve.lock` (the same one-shot probe as [`baton status`](#mailbox-liveness-baton-status)'s
  `daemon`). If no `baton serve` holds it, exit non-zero without writing an
  envelope. Works with every destination form. The probe is point-in-time: a
  serve that stops right after it is not atomic with the delivery.
- `--reply-to <name>` — with `--body`, stamp this on the request's `reply_to`
  field (mutually exclusive with `--in`, which carries its own envelope). It
  is intent only: `send` itself still writes to `--inbox`/`--registry`
  exactly as without the flag. A receiving `serve --registry --role` daemon
  is what resolves `name` and routes its reply accordingly — see [Routing a
  reply into the sender's
  inbox](#routing-a-reply-into-the-senders-inbox-send---reply-to--serve---registry).
- `--in <path>` — read a complete envelope from a file instead (mutually
  exclusive with `--body`; the addressing flags do not apply — the envelope
  carries its own; with `--registry` its `to` is the routing role).
- `--await` — after delivering, wait for the reply and print it to stdout. Needs
  `--outbox <dir>` unless `--registry` resolves it.
- `--outbox <dir>` — where `serve` writes replies (`<outbox>/<message_id>.json`).
- `--timeout-ms <n>` — how long `--await` waits before giving up (default
  `30000`).

Without `--await`, `send` prints the sent `message_id` to stdout — only after
the atomic enqueue has landed — and exits. With
`--await`, the `message_id` confirmation goes to stderr and **stdout carries only
the reply envelope** (one JSON line), so a consumer can pipe it straight into a
parser.

### Await: claim, correlate, and the at-least-once caveat

`--await` polls `<outbox>/<message_id>.json`; on appearance it **atomically
renames the reply out of the outbox to claim ownership**, then reads it. The
rename is the claim: it prevents a concurrent `--await` — or a reappearing
reclaim-driven second response — from double-consuming the same file. (It is not
about partial reads; the atomic write already rules those out.) The consumed
reply's `in_reply_to` must equal the sent `message_id`, or `send` errors rather
than accept an uncorrelated reply.

The await is bounded to the single invocation: on timeout `send` exits non-zero,
the request is left in the mailbox, and it does **not** re-await across runs.
Because a claimed reply is renamed away, a later reclaim-driven **second**
response (the at-least-once tail described under `serve`) reappears as a fresh
outbox file and would be handed to a *subsequent* `--await` — so consumers dedup
on `in_reply_to` / `conversation_id`, exactly as they must for `serve`.

Both the send and the consumed reply are recorded to `BATON_EVENT_LOG` (as
`message_sent` / `reply_consumed` lines on the same trail), when it is set.

`--await` is the outbox's only automatic reader (see [Delivery
surfaces](#delivery-surfaces-inbox-in-outbox-terminal)): a deployment that
never calls it never reads its outboxes, so an unbounded outbox grows
unnoticed unless bounded by
[`--retention`](#retention-pruning-from-the-daemon-baton-serve---retention) or
[`mailbox prune --outbox`](#pruning-the-dedup-ledger-baton-mailbox-prune).

## Mailbox liveness (`baton status`)

`baton status` reports whether a mailbox's worker is idle, actively running, or
crashed — the signal a team's gate-check reads before starting a cycle. The naive
test `idle = pending empty AND claimed empty` cannot tell a legitimately long run
from a crash: both leave a `claimed/` entry (this is why
[reclaim](#at-least-once-semantics) exists). `status` splits that ambiguity with
the **single-instance lock**: `serve` holds `serve.lock` for its whole lifetime
(the same lock `serve --stop` probes), so `status` probes it — `daemon: "live"`
or `"absent"` — and derives `state` from claim presence plus that verdict.
Claim age never decides `state`; there is no heartbeat protocol.

```
baton status (--mailbox <root> | --registry <path> --role <role>) [--max-runtime-ms <n>]
```

- `--mailbox <root>` — probe this mailbox root directly.
- `--registry <path> --role <role>` — resolve the mailbox by role name (same
  registry as `send`/`converse-ring`); an unknown role fails fast.
- `--max-runtime-ms <n>` — the **overdue** threshold, in milliseconds. Precedence:
  this flag > the role's `max_runtime_ms` in the registry (see below) > a built-in
  default. It never decides `state`.

It prints one JSON line and exits 0:

```json
{"state":"busy","queue_depth":2,"claim_age_ms":4200,"max_runtime_ms":900000,"daemon":"live","overdue":false}
```

- `state` — `idle-done` (no claim), `busy` (a claim while the lock is held — a
  live worker is on it), or `crashed-stale` (a claim while the lock is free —
  the claiming daemon died mid-run).
- `queue_depth` — the number of requests waiting in `pending/`.
- `claim_age_ms` — the oldest claim's age in milliseconds, or `null` when idle.
  Informational: it feeds `overdue`, never `state`.
- `max_runtime_ms` — the overdue threshold the probe reported against.
- `daemon` — `"live"` when a daemon holds `serve.lock`, `"absent"` when the
  lock is free.
- `overdue` — `true` when `claim_age_ms > max_runtime_ms`: a suspiciously long
  (but possibly live) turn worth alerting on. Advisory only.

The probe is **non-blocking**: it opens `serve.lock`, `try_lock`s it once, and
releases it immediately if acquired — acquiring it proves no daemon is live. It
never waits on a daemon's lock, so it safely inspects a mailbox a live `serve`
owns; conversely, `serve` itself retries a contended lock for a bounded window
so a probe's instant hold cannot make a starting daemon refuse itself as a
duplicate. The read is also concurrency-safe against a mutating mailbox: a
directory that does not exist yet is read as empty, and a claim file that a
concurrent `complete`/`reclaim` moves between the listing and the stat is
skipped (its `ENOENT` is not an error). A claim's age is measured from **when
it was claimed** — `claim_next` stamps the claim time onto the file — so a
request that waited in `pending/` does not inflate `claim_age_ms`.

The lock — and with it `daemon` — is advisory and **per-host**: reliable on a
local filesystem, but on an NFS/network filesystem another host's daemon is
invisible, so `status` there reports `daemon: "absent"` (hence
`crashed-stale`) for a mailbox whose daemon runs elsewhere.

**Reclaim hazard (documented boundary).** A `crashed-stale` claim is recovered by
`serve`'s [at-least-once reclaim](#at-least-once-semantics) on the next start,
which re-runs the abandoned message — possibly re-running a side-effecting agent (a
double commit / PR). Two mitigations are required: (a) `state` says
`crashed-stale` only when the lock is genuinely free, so a live worker — however
slow — is never falsely reclaimed; and (b) correctness on re-run relies on the
agent's **idempotency via durable artifacts** — on re-run it observes its own
prior branch/commit and adapts.

### Per-role overdue threshold in the registry

A registry entry may carry an optional `max_runtime_ms`, used by `status
--registry --role` when no `--max-runtime-ms` override is given. It calibrates
the `overdue` alert only — `state` never depends on it:

```json
{
  "participants": {
    "reviewer": { "inbox": "/tmp/reviewer/inbox", "outbox": "/tmp/reviewer/outbox", "max_runtime_ms": 1200000 }
  }
}
```

The field is optional and back-compatible: existing registries without it parse
unchanged and fall back to the `status` default.

## Pruning the dedup ledger (`baton mailbox prune`)

`done/` is not just an archive — it **is** the redelivery-dedup ledger
([at-least-once semantics](#at-least-once-semantics)): `claim_next` drops a
redelivered id because a file for it is sitting in `done/`. Nothing removes those
files on their own, so a long-lived `serve` daemon accumulates one permanent file
per processed message. `baton mailbox prune` is the operator's bound on that
growth.

```
baton mailbox prune --mailbox <root> --older-than <duration> [--outbox <dir>]
```

- `--mailbox <root>` — the mailbox root to prune, the same root `serve --inbox`
  and `status --mailbox` name.
- `--older-than <duration>` — the retention window. Every `done/` entry whose
  mtime is at least this old is deleted. An integer with an optional unit
  suffix — `ms`, `s`, `m`, `h`, `d` — and a bare integer is milliseconds, as
  everywhere else in the CLI: `7d`, `48h`, `900000`.
- `--outbox <dir>` — optionally extend the same window to an outbox's
  unconsumed replies. Every `*.json` reply whose mtime is at least this old is
  deleted too; the `.`-prefixed files an in-flight `send --await` claim renames
  to are never touched. Without the flag the outbox is not scanned.

It prints one JSON line and exits 0 — without `--outbox`, the two-field line:

```json
{"removed":12,"older_than_ms":604800000}
```

and with `--outbox`, the same window's outbox removals are reported too:

```json
{"removed":12,"outbox_removed":3,"older_than_ms":604800000}
```

**The trade-off: pruning shortens the dedup window.** A duplicate is suppressed
only while its `done/` entry survives. Prune with `--older-than 7d` and a message
redelivered eight days later is treated as new and reprocessed — a repeat provider
call, and for an `--agent-cmd` worker a repeat agent run. Size the window above
the longest delay after which a sender could plausibly redeliver, not merely above
the time the reply took.

This is why pruning happens **only on an explicit flag**: whoever sets the
window decides that a duplicate arriving after the cutoff may be reprocessed —
an operator typing `baton mailbox prune`, or a daemon started with
[`--retention`](#retention-pruning-from-the-daemon-baton-serve---retention).
Two consequences of the same rule:

- **The window must be strictly positive.** `--older-than 0` and
  `--retention 0` are usage errors, not a shorthand for "prune everything" —
  the cutoff is `age >= window`, so a zero window matches every entry and one
  typo would wipe the ledger. Clearing it outright stays an explicit `rm` you
  type yourself, with dedup disabled for every id you removed.
- **A future-dated entry always survives.** A clock skew that stamps an entry in
  the future clamps its age to zero, and zero never reaches a positive window.

Pruning is scoped to `done/` (and, with `--outbox`, the outbox): `pending/` and
`claimed/` are never touched, so it can neither drop an unanswered request nor
abandon an in-flight one. Like
[`status`](#mailbox-liveness-baton-status) it is **lock-free**, so it can prune a
mailbox a live `serve` daemon owns — an entry the daemon writes while the scan
runs is simply seen by the next prune.

### Retention pruning from the daemon (`baton serve --retention`)

The same window can be applied by the daemon itself, so a fire-and-forget
deployment needs no cron entry to bound its mailbox:

```
baton serve --inbox <dir> --outbox <dir> [--retention <duration>] ...
baton service start --inbox <dir> --outbox <dir> [--retention <duration>] ...
```

`--retention <duration>` uses the same duration grammar and strictly-positive
rule as `--older-than`. When set, the daemon prunes its own `done/` ledger and
its `--outbox` between polls, at most once per 60 s; a pass that removed
anything logs one stderr line (`retention prune: removed N done entries, M
outbox replies (window ...)`). The first pass runs on the first drained pass,
so even a `serve --once` invocation prunes before exiting. A failing pass is
warned about, not fatal — the daemon keeps answering messages and retries at
the same 60 s cadence. Omitted, nothing is ever pruned automatically: the
behaviour is exactly as without the flag.

## Routing registry (name → mailbox)

The registry is a **static** JSON file mapping each participant name to its
`{inbox, outbox}` mailbox **pair** — each peer is its own [`baton serve`](#serving-a-mailbox-baton-serve)
daemon with its own inbox and outbox. It is pure lookup: it holds **no**
governance (the driver remains the sole governance authority) and performs no
routing beyond name resolution. Names are validated as safe mailbox keys, so a
name cannot escape the mailbox root via path components.

```json
{
  "participants": {
    "alice": { "inbox": "/tmp/alice/inbox", "outbox": "/tmp/alice/outbox" },
    "bob":   { "inbox": "/tmp/bob/inbox",   "outbox": "/tmp/bob/outbox" },
    "carol": { "inbox": "/tmp/carol/inbox", "outbox": "/tmp/carol/outbox" }
  }
}
```

| Field                    | Meaning                                                                 |
|--------------------------|------------------------------------------------------------------------|
| `participants`           | Object mapping each participant name to its mailbox pair.               |
| `participants.<name>.inbox`  | The peer `serve`'s `--inbox`; requests land in `<inbox>/pending/`.  |
| `participants.<name>.outbox` | The peer `serve`'s `--outbox`; replies are claimed keyed by request id. |

The registry answers only *where* a name's messages go, never *who* that name
is. A party's **role-owned identity** — system prompt, model, credential, and
cwd — lives in its [role home](configuration.md#role-homes-rolesname) (`roles/<name>/`), and
each ring member is its own `baton serve --role <name>` daemon that loads it.
External-agent MCP configuration remains caller-owned and must be supplied
through the `--agent-cmd` wrapper or `--agent-arg` passthrough. So the two
surfaces stay cleanly split: the registry is pure routing, the role home stores
Baton-supported identity, and standing up a party is "add a `roles/<name>/`
directory + a registry entry", not hand-assembling per-process env.

**Non-goals (v1).** The registry is deliberately minimal:

- **No convention-derived paths** (`<root>/<name>/…`) — that layout is the
  separate [session manifest](#session-manifest-batonsessionv1)'s job.
- **No dynamic discovery** (register / heartbeat / liveness / join-leave) — the
  roster is fixed for the run.
- **No `to`-based routing** — the driver picks the next recipient by ring order;
  the registry only resolves names to mailboxes.

### Session manifest (`baton.session/v1`)

When every participant follows one layout, a session manifest names them
instead of spelling out paths. `baton send --session <manifest> --to <name>`
resolves `<name>` to `<mailbox_root>/<name>/inbox` (requests) and
`<mailbox_root>/<name>/outbox` (`--await` replies).

```json
{
  "schema": "baton.session/v1",
  "mailbox_root": "/var/lib/team/mailbox",
  "participants": ["dev", "reviewer"]
}
```

| Field          | Meaning                                                                       |
|----------------|-------------------------------------------------------------------------------|
| `schema`       | Required; must be `baton.session/v1`.                                         |
| `mailbox_root` | Required, non-empty. A relative path resolves against the manifest's directory. |
| `participants` | Required list of recipient names; each must be a safe mailbox key.            |

Unknown fields are ignored. Like the registry, the manifest is pure lookup —
liveness is `--require-live`'s job, not the manifest's.

### Routing a reply into the sender's inbox (`send --reply-to` + `serve --registry`)

By default a `serve` reply always lands in `--outbox`, whether or not anyone is
polling it — for a headless peer (itself a `serve` daemon with no `--await`
client) that file simply sits there unread. `--reply-to` closes that gap: it
turns the reply into a normal inbound turn on the peer's own mailbox instead.

| Envelope field  | Type                         | Meaning                                                                                                   |
|-----------------|------------------------------|-------------------------------------------------------------------------------------------------------------|
| `reply_to`      | string, omitted when absent | Set by `send --reply-to <name>` on a **request**: the mailbox name the answering `serve --registry --role` daemon should route its reply into, instead of leaving it in `--outbox`. Omitted (not `null`) when unset, so an envelope written before this field existed decodes unchanged. |
| `in_reply_to`   | string \| null               | Set by `serve` on a **reply**: the `message_id` of the request it answers, always present (`null` when there is none), used for outbox keying and correlation — unrelated to `reply_to`'s routing intent. |

1. The sender passes `send --body ... --reply-to <name>`, stamping `reply_to:
   "<name>"` on the request envelope (`baton.message/v1`; omitted from the
   JSON when unset, so an older envelope or an older `serve` decoding a new
   one is unaffected).
2. The answering daemon runs with `serve --registry <path> --role <name>`.
   After it answers a claimed request, if the request carries a `reply_to`
   and it resolves in the registry, the reply is delivered into that
   participant's `pending/` (via the same lock-free `deliver_to` path
   `send` uses) instead of written to this daemon's `--outbox`. Its
   `message_id` is `reply-<this-daemon's-role>-<request message_id>` —
   discriminating replies from distinct daemons that happen to answer
   requests sharing one `message_id`, and keeping the same-request reprocess
   guarantee (one entry, overwritten, not two).
3. The reply falls back to today's unchanged `--outbox` write whenever any
   precondition does not hold: the request carries no `reply_to`; this
   daemon has no `--registry`; the name does not resolve in the registry; the
   resolved target is this daemon's own inbox (a self-route, which would
   otherwise loop); or the derived id is not a
   [safe mailbox key](#routing-registry-name--mailbox). A `deliver_to`
   I/O failure at routing time also falls back, after a warning on stderr —
   it never aborts the daemon or drops the reply outright.

**AC6 — a claimed reply answers nothing.** A claimed request whose own `kind`
is `response` or `error` has, by definition, nobody expecting an answer to it:
running the exchange and writing (or routing) its output would only produce a
second unread file one hop later. `serve` instead prints one stderr line
naming the dropped message and marks it `done` without answering — with or
without `--registry`.

`--reply-to` and `--registry` are independent of the [ring
driver](#non-goals-v1) above: they compose two long-lived `serve` daemons into
a two-way conversation without a driver process in between, while
`converse-ring` remains the tool for an orchestrated N-party run.
