# `baton service`: a host-owned supervisor for `baton serve` sessions

`baton serve --agent-cmd` is already a resident, single-instance-locked mailbox
daemon (see [`src/mailbox.rs`](../src/mailbox.rs)), but nothing durable *owns*
it: launch it directly from a client or tool-runner process and the daemon
inherits that process's own tree as its parent. `setsid`/`disown` only detach
a process *group* — an external agent/tool runner that reaps its process tree
still takes the daemon down with it. `baton service run [--control <dir>]` is
the missing owner: a long-lived process, meant to be kept alive by an OS
service manager, that spawns each `baton serve` session as its own direct
child so a short-lived client can start, inspect, stop, or tear one down
without ever sharing a process tree with it.

## Ownership contract

- **Every session is a direct child of `service run`, never of the client
  that requested it.** A submitting client's own process tree can die the
  moment `service start` returns; the session keeps running.
- **Only `service run` holds the child handle.** It reaps exited children
  non-blockingly as its loop ticks, so it never accumulates zombies while it
  stays alive. If `service run` itself exits or crashes, the kernel reparents
  its still-running children to init, which reaps them on their own eventual
  exit — a restart (e.g. systemd `Restart=on-failure`) never orphans a
  zombie either.
- **Each session has an OS ownership boundary.** Unix uses a dedicated process
  group. Windows uses a non-inheritable Job Object adopted by `baton serve`
  before it can spawn an `--agent-cmd` child. Both boundaries reach the
  session's descendants without making the submitting client their owner.
- **`baton service` carries no systemd-specific assumption.** The unit under
  `packaging/systemd/` and the LaunchAgent under `packaging/launchd/` are
  external liveness wrappers only — start/stop/restart-on-death — layered on
  top of a control surface that works identically whether or not either is
  installed.
- **Linux, macOS, and Windows.** Linux liveness uses `/proc/<pid>/stat`; macOS
  uses `ps` process state plus the second-granular `lstart` value; Windows uses
  `GetProcessTimes` plus the recorded Job Object name. A probe reports `live`,
  `dead`, or `unresolved`; the last state means baton cannot prove the PID and
  ownership identity and is never treated as dead. Windows Job Objects are
  not configured with kill-on-close, and their handles are retained until
  `ActiveProcesses == 0`.

## Linux PID namespace isolation

On Linux, `service run` probes once at startup with the exact unprivileged
launcher command
`unshare --user --map-current-user --pid --fork --mount-proc --kill-child`.
The result is immutable for that supervisor lifetime. When it succeeds, each
new session is launched through the resolved absolute `unshare` path; when it
fails (or `unshare` is unavailable), sessions use the direct Unix launch path
unchanged. macOS and Windows always report `unavailable`.

`baton service status` reports the capability on the live daemon:
`daemon.pid_isolation` is `available` or `unavailable`,
`daemon.pid_isolation_launcher` is the resolved launcher path when available,
and `daemon.pid_namespace` is the numeric `/proc/self/ns/pid` identity. This
belongs in `service status`; the unrelated `baton status` command reports
mailbox liveness. Older `service.info.json` files without `pid_namespace` keep
the direct-launch compatibility behavior.

The recorded session PID is the host-side outer `unshare` PID and its existing
host start identity/process group. `--kill-child` makes a host-side
`SIGTERM`/`SIGKILL` of that boundary terminate the namespace's PID-1 `serve`
and its agent tree; `unshare` returns the `serve` status, so normal outcome and
exit-code recording remain unchanged. Namespace PID 1 is not expected to
forward ordinary signals itself: the host boundary owns escalation. A
namespace shutdown also kills every remaining process in that namespace, so
an agent-spawned detached process cannot outlive its session.

Network and the filesystem remain shared with the host. `--mount-proc` gives
the session a private process view and also implies a private mount namespace:
mounts made later on the host do not propagate into an existing session unless
the application arranges its own propagation. Setuid binaries such as `sudo`
do not retain their usual privilege behavior inside the unprivileged user
namespace. Use a host tmux pane, `systemd-run --user`, or localhost SSH when a
workflow needs host-wide process visibility, later host mounts, or host
privileges.

While the daemon is live, `service status|stop` and `task status|cancel`
invoked from inside an isolated session compare the caller's numeric PID
namespace identity with `daemon.pid_namespace` and submit a host-control
request when they differ. The host `service run` loop renders status and owns
all liveness probes, process-group signals, task cancellation, and the
`SessionStopGuard`; the response is returned to the in-session caller. The
request wait covers the complete stop/cancel grace ladder. If the host daemon
cannot answer, the command fails rather than probing a host PID locally.
`service teardown` and `upgrade` are intentionally host-only because their
multi-record and installation flows are not proxied. This is a known boundary
gap: an agent inside a session cannot invoke them and an operator must run
them outside the session. Host tmux, `systemd-run --user`, and localhost SSH
are examples of operator paths outside the boundary, not in-session agent
commands.

## Control surface

All service and task commands accept an optional `--control <dir>`. When it is
omitted, Baton uses the per-user default `<BATON_HOME>/service`, or
`$HOME/.baton/service` (and `%USERPROFILE%/.baton/service` on Windows) when
`BATON_HOME` is unset. The explicit flag remains the escape hatch for parallel
or isolated control planes. The selected control directory holds:

- `service.lock` — the exclusive single-instance advisory lock, held by
  `service run` for as long as it runs (mirrors `serve`'s own `serve.lock`).
  A second `service run` against the same `--control` dir is refused.
- `service.admission.lock` — a short-lived advisory lock shared by task
  admission and session cleanup. It is separate from `service.lock`, which
  the long-lived `service run` holds for its entire lifetime.
- `service.probe.lock` — an advisory lock serializing `service.lock`'s
  acquisition against the liveness probes behind
  `status`/`stop`/`teardown`/`start`. A probe answers "not running" by
  *taking* `service.lock`, so without this lock a probe landing on a starting
  `service run` would refuse it as a duplicate instance. During startup,
  `service run` holds the probe guard only through stale-`service.stop`
  cleanup, then releases it before writing service info or reconciling task
  admissions, so a teardown signal cannot be discarded by that cleanup. The
  probe guard never nests with `service.admission.lock`, which serializes task
  admission and session cleanup.
- `service.stop` — the cooperative-stop sentinel `service teardown` drops for
  a live `service run` to observe between polls (mirrors `serve.stop`).
- `requests/` / `processing/` / `responses/` — the atomic-rename request
  protocol `service start` uses to reach the live `run` loop: a session-spec
  request is delivered into `requests/`, claimed into `processing/` by `run`,
  and answered into `responses/` keyed by the request id. This is the only
  operation that must execute *inside* the long-lived process, since spawning
  the child there is the entire point. A response body carries either a
  `session_id` (the request was admitted) or an `error` (an admission failure
  `run` can name), never both; the `session_id`-only bodies written by older
  versions still parse.
- `control-requests/` / `control-processing/` / `control-responses/` — the
  host-control request protocol used by an isolated session for `service
  status`, `service stop`, `task status`, and `task cancel`. The live `run`
  loop claims and answers one request at a time using host-side records. A
  response whose caller disappeared is retained only for a bounded period and
  is then reclaimed.
- `sessions/<id>.json` — one durable session record per session (its
  effective spec, real PID, canonical `started_at` string, and on Windows its
  optional Job Object name). On Unix, `sessions/<id>/stderr.log` is the
  session daemon's durable stderr log; warnings from mailbox parsing and
  session recording are written there. `status`/`stop`/`teardown` read
  the record directly and act on the OS process by PID — none of them need
  `run` to be alive, so a session started by a since-crashed `run` can still
  be inspected, stopped, or torn down.
- `session-stopping/<id>.json` — the durable "a stop owns this session's
  cleanup" marker. `service stop`/`teardown` writes it under
  `service.admission.lock` before the first grace wait releases that lock, and
  holds it for the whole cleanup; the stop removes it when it finishes. It
  records the stopping process's identity (its PID and that process's recorded
  start identity), so a marker orphaned by a killed stop — or one that is
  malformed — is discarded by the next reader instead of wedging admission for
  good. While it is present and live, the session is not an admissible task
  owner even if its process still is.

## Lifecycle contract

```
baton service run [--control <dir>] [--task-retention <duration>]
                  [--session-retention <duration>]
baton service start [--control <dir>] --inbox <dir> --outbox <dir> [--poll-ms <n>]
                    [--agent-cmd <program> [--agent-arg <arg>]... [--agent-cwd <dir>]
                     [--agent-timeout-ms <n>] [--agent-output raw|json [--agent-result-key <key>]]
                     [--agent-batch-max <n>] [--agent-input body|batch-json]]
                    [--role <name>] [--registry <path>]
baton service status [--control <dir>] [--session <id>]
baton pick [--control <dir>]
baton service outcome [--control <dir>] --session <id>
baton service stop [--control <dir>] --session <id> [--force]
baton service teardown [--control <dir>] [--force]
```

- **`service run`** acquires the control lock and blocks, spawning and
  reaping sessions until it observes a cooperative stop. It exits cleanly on
  `teardown`; an admission failure it can name is answered as an `error`
  response to the waiting client, and any remaining failure — a malformed
  spec, an unexpected fault, a response it could not deliver — logs a warning
  and never crashes the loop for the sessions it already owns.
  **`--task-retention <duration>`** overrides how long a terminal task record
  is kept after its callback is delivered before `run` reaps it; see
  "Terminal record retention" below. It accepts the same duration syntax as
  `mailbox prune --older-than` (e.g. `30m`, `6h`, `2d`) and is rejected as a
  usage error if given as `0` — the window must be strictly positive. Omitted,
  it defaults to 24 hours.
  **`--session-retention <duration>`** sets how long the record of a dead
  session is kept, with the same syntax and the same rejection of `0`.
  Omitted, it defaults to 7 days; see "Dead session retention" below.
- **`service start`** accepts the session-shaping subset of `baton serve`'s
  flags shown in the synopsis above (`--poll-ms`, `--agent-*`, `--role`, and
  `--registry`), alongside its required `--inbox` and `--outbox` options. The
  optional `--control` selects an explicit control directory; when omitted,
  the shared per-user default described above is used. The
  session-shaping flags become the session's `SessionSpec`, reconstructed into
  an equivalent `baton serve` argv by `run` — including
  `--agent-timeout-ms 0`, the explicit no-deadline external-agent mode (the
  turn runs until the agent finishes; `service stop` / `service teardown`
  still terminate the in-flight turn's whole process tree).
  **`--agent-batch-max <n>`** and **`--agent-input body|batch-json`** are
  forwarded the same way, so a service-managed session gets direct-serve
  batching (see [Batching in the external-agent
  role](external-agent.md#batching---agent-batch-max--agent-input)):
  `--agent-batch-max <n>` claims up to `n` pending
  messages into one `--agent-cmd` invocation and fans its single reply back
  to every claimed member; `--agent-input` selects the child's stdin shape —
  `body` (the default) is the raw message body, `batch-json` is
  `{"batch": [<envelope>, ...]}` — and any batch size above `1` requires
  `batch-json`, since a raw body has nowhere to put the extra members. Both
  options require `--agent-cmd` and are validated at submission time, before
  the session is admitted.
  `--registry`
  (see [Mailbox § Routing a reply into the sender's
  inbox](mailbox.md#routing-a-reply-into-the-senders-inbox-send---reply-to--serve---registry))
  requires `--role`, exactly as for direct `baton serve`. Direct
  `baton serve` lifecycle flags such as `--once` and `--stop` are not accepted;
  service-managed lifecycle is handled by `service run`, `service stop`, and
  `service teardown`.
  It submits the spec, and `run` spawns the child, persists its record, and
  then watches its startup for at most 2 seconds. `service start` returns a
  session id as soon as the child holds its inbox lock, so `baton status`
  already reports `"daemon":"live"`. It also returns the id if the 2 seconds
  pass while the child is still starting. It never waits on a served turn.
  Two startup failures exit non-zero and leave no session record or logs:
  - another live `baton serve` already holds the inbox: the error names the
    inbox, and that `serve` is not affected;
  - the child exits during the startup check, e.g. because its `--registry`
    file is missing: the error holds the exit status and, on Unix, the last
    line the child wrote to stderr.

  `service start` fails fast, with a clear error, if no `service run`
  is currently live on `--control`, rather than hanging on a request no one
  will ever answer. Relative `--inbox`, `--outbox`, `--agent-cwd`, and
  `--registry` values are resolved against the submitting client's current
  working directory and persisted as absolute paths before the request is
  sent; resolution is lexical and does not canonicalize or require the target
  to exist at submission time. Absolute values are preserved unchanged. An admission
  failure `run` can name once it has claimed the request — the `baton serve`
  child could not be spawned or corroborated, or its session record could not
  be written — comes back as an `error` response, so the client exits non-zero
  with that reason instead of waiting out the ten-second await bound. Only a
  failure to deliver a response at all leaves the request unanswered; `run`
  warns and keeps polling, and the client falls back to the await timeout.
- **`service status`** reports the service's own liveness plus every session's
  (or just `--session <id>`'s). While a daemon is live, it also reports its
  self-recorded identity as `daemon.exe` (its absolute, OS-native, unnormalized
  executable path) and `daemon.version` (`"baton X.Y.Z"`), letting a client
  detect "the service owns this endpoint but is not my binary" without
  attempting `service start`. `daemon` is omitted entirely — not `null` —
  when `service_running` is `false`, and also when a live daemon's identity
  file is missing or unreadable (e.g. a crash between acquiring the control
  lock and finishing that write); either way `service status` still succeeds.
  From an isolated session, this report is rendered by the host daemon over
  the host-control channel, so its session liveness is the host-side truth.
  A session record that fails to parse as JSON
  (e.g. truncated by a crash mid-write) is skipped with a `warning: skipping
  malformed session record ...` line on stderr; the remaining healthy records
  are still reported. Each record retains the compatibility boolean
  `live` (`true` only for `liveness: "live"`) and exposes the full
  `liveness` state plus `stderr_path`, the path to the Unix session daemon's
  captured stderr log (`sessions/<id>/stderr.log`). Per-session liveness
  checks the recorded PID against
  `/proc/<pid>` on Linux — alive, not a zombie, and its start time still
  matches the record — so a PID recycled after a restart is `dead`. On macOS,
  records with `start_epoch_secs` compare that canonical epoch directly and
  do not invoke a corroborator; older records use
  `ps -ww -p <pid> -o state=,lstart=,command=` and fall through from an absent
  or mismatched `started_at` to the argv/instant corroborators below. Each
  macOS probe fixes `LC_ALL` and `LC_TIME` to `C` and `TZ` to `UTC` before
  invoking `ps`, so `lstart` remains comparable when the supervisor and
  client inherit different locale or time-zone settings. `lstart` is
  second-granular and is a BSD/procps extension rather than a POSIX interface.
- **`baton pick`** opens a native terminal picker for the same durable session
  records. It uses the default control directory described above unless
  `--control` is supplied. `↑`/`↓` and `j`/`k` move the selection; `Enter` opens
  a bounded tail, `m` opens an operator message prompt, `Enter` sends,
  and `Esc` cancels composition or returns to the list. `q` exits outside
  composition, `Ctrl-C` or `Ctrl-Q` always exits, and inside composition `q` is
  message text. The list shows the session label, id, queue depth, and best-effort
  last activity. The label is the session's role. A session without a role is
  labelled with its inbox path, without the trailing `inbox` component; a path
  that does not fit is cut on the left, because paths differ at the end. The
  `busy` state means a live service process and live mailbox daemon have a
  claim; `idle` means both are live with no claim. `failed` is explicit and
  fail-closed: it covers dead or unresolved service liveness, a stale claim,
  an absent mailbox daemon, a mailbox probe error, or a non-zero serve worker
  error streak.

  The prompt accepts a multi-line paste: the lines become part of the text, and
  only `Enter` sends it, as one message. This needs a terminal with bracketed
  paste. Without it, and always on Windows, each pasted line end counts as
  `Enter`. A paste outside the prompt is ignored. A text longer than the screen
  shows its end. The text is cleared only by a successful send or `Esc`: after a
  failed send, or when the session's record disappears, it stays in the prompt,
  and `Enter` tries the same session again.

  The tail reads the newest per-role JSONL trail, persisted external-agent
  stderr, and the service session's captured stderr on Unix. A session without a
  role has no trail, so its conversation comes from its mailbox: the newest
  requests in `claimed/` and `done/`, each with its reply while that is still in
  the outbox. Replies are read in place, never claimed. The height of the
  terminal sets how many messages are read, and an unreadable or malformed one
  is left out. While a turn runs, the transcript that the agent has
  [named](external-agent.md#live-transcript-baton_transcript_file) follows these
  lines, read from its end like the other logs and updated on each append. Older
  lines above it are dropped to keep its newest line on the screen. A missing source
  is skipped and a torn final JSONL line is tolerated; on Windows the
  Unix-only service-stderr source is simply unavailable. `notify`'s native
  filesystem watcher refreshes the picker as soon as a watched path changes. A
  5 s liveness refresh covers what raises no filesystem event: a dead process,
  a missing mailbox daemon, and the age of the last activity. It redraws only
  when the visible text changed. A refresh that fails shows its error above
  the last good rows and is tried again; a malformed session record is skipped
  and named in the same place. The picker does not create mailbox lockfiles:
  status probes an existing `serve.lock` only, so inspecting an absent mailbox
  remains side-effect free. A confirmed message is the explicit mutation: it uses the
  existing mailbox send path and requires the selected session's live daemon;
  dead or unknown destinations show an inline error and leave the prompt
  open. The envelope's `from` and `origin` are `operator`. Its `to` is the
  session's role, or the `baton send` default for a session without one.

  Process liveness is the host-side service truth. Because a Linux PID
  namespace cannot safely inspect the host PIDs in the records, `baton pick`
  refuses to run from inside an isolated service session; use a host terminal.
- **`service outcome --session <id>`** prints the session's serve outcome
  summary as one JSON document (`"schema": "baton.serve-outcome/v1"`), so a
  client learns worker health without re-parsing the outbox archive. The
  serve child — direct or service-managed alike — rewrites
  `<inbox>/serve-outcome.json` atomically as each invocation finishes and
  resets it to the zeroed state on startup, so a restart starts a fresh
  streak. The **invocation is the unit**: one `respond_batch` call is one
  record, so a `--agent-batch-max` batch of N replies counts once, and the
  invocation failed iff every member came back an error. When one invocation
  yields multiple error bodies (a batch fan-out failure synthesizes one per
  member), the **first** member's body supplies `last_error_hash` and
  `last_error_diagnostic` (capped at 2048 bytes), and the invocation counts
  as one error occurrence: `identical_error_count` is the number of
  consecutive failed invocations whose error body hashes to the current
  `last_error_hash` — the "same failure persists" signal for a client
  deciding whether to stop submitting automatic wakes; a different body or a
  success (which also clears every error field) restarts it. Reading the
  summary is a fixed one-file read — the outbox is never scanned, so the cost
  is the same with a 1-entry and a 1 000-entry archive, and a malformed old
  outbox file cannot poison the answer. An unknown session and a known
  session whose serve has not recorded any outcome yet are distinct errors;
  both exit non-zero.
- **`service stop --session <id>`** tries `serve`'s own cooperative stop
  against the session's inbox first, but only while the recorded `serve`
  process is proved live. Another session may serve the same inbox by now, so
  a dead record is removed without a request to that inbox. Unix then
  escalates with bounded `SIGTERM`/`SIGKILL` process-group signals; Windows
  escalates with `TerminateJobObject`. Without `--force`, an unresolved session or owned task
  remains durable and the command exits non-zero after printing its id, PID,
  liveness, and recorded argv to stderr. For an unresolved session, the error
  also says that the holder of its inbox could not be determined. `--force`
  removes such records instead, but it is not an identity assertion: it signals a record only on a
  positive target proof (see [Liveness resolution and safe
  cleanup](#liveness-resolution-and-safe-cleanup)). A record without one is
  removed unsignalled and reported with its id, PID, and `not signalled;
  record dropped`. When a Windows Job Object cannot be resolved, a
  key-matched recorded PID is terminated alone with a warning that
  descendants may survive; it never claims tree reach in that case.
  It serializes that cleanup with task admission, so a task is either
  admitted before the stop began and reaped with the session, or rejected —
  once the stop owns the session's cleanup, and thereafter because the
  session is no longer a live owner. The admission lock covers the record
  reads, signals, and record mutations only: each grace wait releases it and
  re-acquires it afterwards, re-probing liveness, so a stop never freezes the
  supervisor's request admission or a task-start client for the length of its
  grace windows. A task admitted while the lock was released is caught by a
  final rescan taken under the same uninterrupted lock hold that decides
  whether the session record may be removed — it is reaped, or reported as
  residue with the session record retained, never silently dropped. A
  session whose cleanup a live stop owns is not an admissible task owner even
  while its process is still live, so a start racing a released grace window
  fails fast with the owner rejection instead of being handed a task id for a
  process the stop is about to kill. That state is
  `session-stopping/<id>.json`, a durable marker held for the whole cleanup,
  not the cooperative `serve.stop` sentinel — the daemon consumes that
  sentinel as soon as it observes it, long before the process exits. The marker
  records the stopping process's identity, so one orphaned by a killed
  `service stop` is discarded by the next reader rather than wedging
  admission.
  Idempotent — stopping an already-gone session is a no-op success.
- **`service teardown`** first requests `run`'s cooperative stop, then waits
  up to ten seconds for `run` to release the control lock before taking its
  session snapshot and applying `stop` to every record. If the supervisor
  does not release `service.lock` by then, teardown warns with the control
  directory and lock path and continues through the durable-record cleanup;
  the operator should identify and terminate the still-running supervisor
  before reusing that control directory. The released lock is the admission barrier:
  a concurrent `service start` either was handled before the barrier and is in
  the snapshot, or fails because no live service remains (an already-written
  request may remain unprocessed); it cannot spawn a session outside the
  snapshot. Teardown also takes the short-lived admission lock while it
  drains the snapshot, covering task cleanup as well, under the same
  release-during-grace discipline `stop` uses. Without `--force`, it
  keeps unresolved records, prints their identity details to stderr, and exits
  non-zero; an initially unresolved task is retained immediately without a
  per-task grace delay. `--force` removes them, including task admission
  files, under the same positive-proof rule as `stop --force`: a record whose
  target cannot be proved is dropped unsignalled and reported.
  Idempotent, and safe to call whether or not `run` is currently alive (e.g.
  to reap stale records left by a `run` that already crashed).

In an isolated session, `service teardown` and `upgrade` are host-only and
fail with a host-only diagnostic; they do not probe or signal host PIDs from
the namespace-local process table. This is a known boundary gap for an
in-session agent; an operator may use a host tmux pane, `systemd-run --user`,
or localhost SSH to act outside the boundary.

### Liveness resolution and safe cleanup

For a session record, and for the directly recorded PID portion of a task,
status exposes three identity outcomes:

- `live` means the process is present and its PID identity is corroborated.
- `dead` means the PID is absent, a zombie, or positively belongs to a
  different process. Dead records may be removed.
- `unresolved` means the PID exists but the available identity evidence is
  unreadable or insufficient. It is fail-closed: no signal, removal, or failed
  terminal state is inferred from it.

On Windows, once the recorded process is gone, whether its PID is absent or
belongs to a different process, the recorded Job Object decides. A job with
active processes makes the record `live`, because descendants still run; an
empty or destroyed job makes it `dead`; a job that cannot be queried leaves it
`unresolved`. With no recorded job, an absent PID is `dead` and a PID that
belongs to a different process is `unresolved`.

Unix tasks add process-group execution liveness on top of that direct-PID
identity. A task remains `live` while its corroborated direct PID or a
non-zombie member of its recorded process group is live. Therefore a task
whose direct PID is gone or zombie can still report `live` while a same-group
descendant remains. An incomplete `/proc` or `ps` group scan reports
`unresolved`; only a complete scan showing no live member, or a confirming
group-absence probe, reports the task as drained/dead. A `/proc` entry that
disappears between the directory listing and its `stat` read does not make the
scan incomplete: a pid that no longer exists cannot be a live member, so it is
skipped, and unrelated host process churn therefore cannot force every scan to
`unresolved`. An entry that is present but unreadable or unparseable still
reports `unresolved`. In a `ps` scan, the state of a process in another group
does not matter; an unknown state of a group member, or a malformed line, still
reports `unresolved`. A PID-reuse or missing zombie identity never authorizes
a process-group probe.

The resolution ladder is platform-specific:

- On Linux, a present but unreadable `/proc/<pid>/stat` is `unresolved`; a
  missing PID or zombie is `dead`; a matching start-time tick is `live`; and a
  mismatched recorded tick is `dead`. A legacy session with no start key may
  use the exact NUL-separated `/proc/<pid>/cmdline` argv as a corroborator. A
  legacy task may use matching argv to confirm `live`, but a mismatch is only
  `unresolved`, because a task such as `bash -c ...` can exec-replace its argv
  while retaining the same PID. Linux has no epoch instant leg: `/proc` start
  ticks are relative to boot, and `/proc/<pid>` directory mtime is not a safe
  substitute because procfs can restamp it on lookup.
- On macOS, a record with `start_epoch_secs` compares the probe's parsed
  canonical UTC epoch: equal is `live`, unequal is `dead`, and an unparseable
  probe is `unresolved`. A legacy record with no `start_epoch_secs` uses a
  mismatched or absent `started_at` key as the trigger for a session argv
  suffix match or a task start-instant comparison. The probe is pinned to
  `LC_ALL=C LC_TIME=C TZ=UTC` and parses `lstart` as a proleptic Gregorian UTC
  epoch. For a task, `Δ = started_ms - lstart_epoch_seconds * 1000`: a negative
  delta is `dead`, `0 <= Δ < 6000` ms is `live`, and a larger delta is
  `unresolved`. The 6000 ms bound allows one second of `lstart` truncation plus
  5000 ms of spawn-to-record latency; overestimating it can only preserve an
  unresolved record, never condemn a genuine task. Task argv can confirm only
  when the durable instant is unavailable and never condemns a mismatch.

- On Windows, `GetProcessTimes` supplies the creation-time start key. A live
  PID with a matching key is `live` regardless of whether its recorded Job
  Object name resolves; a missing or inaccessible key is `unresolved`. A
  mismatched key proves that the recorded process exited and Windows reused
  its PID, so the recorded Job Object decides as described above. While the
  recorded process lives, the Job Object is a signaling and
  descendant-reachability preference, not part of process identity. Task Job Object handles are inherited by the task process so the
  named object normally remains available for startup re-adoption while the
  task tree drains. If a name still cannot be opened after a restart, normal
  cancellation, timeout, stop, and cleanup terminate only the recorded PID,
  and only when its creation-time key matches on the termination handle
  itself, warning that descendants may survive. A PID whose identity cannot
  be corroborated, or whose key does not match, is never signalled.

New macOS records retain `started_at` as the operator-readable UTC string and
also persist `start_epoch_secs`; the field's presence is the format-version
marker. A legacy record without the marker is never rewritten: the fallback
ladder above classifies it on every probe, and no path persists a start key
sampled after spawn, because such a key would describe whatever process
holds the PID at that moment rather than the one baton spawned.

`service stop` and `service teardown` write the cooperative `serve.stop`
request only when the recorded `serve` process is proved live, because the
request reaches whichever `serve` holds the inbox. On Windows this check
ignores surviving descendants in the Job Object. An unresolved session gets no
request. Both commands then signal only `live` records. On Windows, a live
record uses `TerminateJobObject` when its name resolves and otherwise falls
back to the key-checked recorded PID with a descendants-may-survive warning.
Dead records are
removed, terminal task records are removed without probing or signalling their
recorded PID, and initially unresolved records are retained immediately
without a per-task grace delay. A retained record's id, PID, liveness, and
recorded argv are printed to stderr and the command exits non-zero.

`--force` removes retained records too, but signals a session or running task
only on a positive target proof:

- On Unix, a persisted start key that matches the recorded leader, re-checked
  immediately before `SIGTERM` and again before `SIGKILL`. A matching zombie
  leader still counts, since it pins the process-group id. A legacy record
  with no key, a mismatched or unreadable probe, or a leader that is already
  gone never does — so a session or task whose leader exited while
  descendants still run is dropped without signalling its group. A session
  whose leader probes dead still goes through this check while its process
  group exists, so that case is reported rather than silently removed.
- On Windows, a resolvable recorded Job Object, or else a recorded PID whose
  creation-time key matches on the termination handle.

A record without proof is removed unsignalled and reported as
`baton cleanup dropped <kind>: id=<id> pid=<pid> ... -- not signalled; record
dropped`; that alone does not fail the command. A Unix record that received
`SIGTERM` but could not be re-proved before `SIGKILL` is also removed (a retry
could not prove it either), reported as `baton cleanup incomplete <kind>`, and
fails the command with `forced cleanup incomplete`, because descendants may
survive.
`task cancel` has no force flag; it leaves its cooperative cancel sentinel for
the supervisor, signals a corroborated live PID even when its Job Object name
is gone, and never escalates an unresolved identity. If that controlled PID
has exited, the supervisor can finalize the cancellation even when an
unresolvable descendant might still exist.

`TaskRecord.started_ms` and `Clock::now_ms()` are Unix epoch milliseconds.
`TaskRecord.start_epoch_secs`, when present on macOS, is the canonical
second-granular process-start epoch parsed from `ps lstart` and is the task's
version marker and fast-path identity key.
`FakeClock::at` initializes that same unit for deterministic instant-leg tests.

Standalone `baton serve` (run directly, without `baton service`) is
unaffected by any of this — `service` only ever spawns the same `serve`
binary as a subprocess with the same flags a caller would pass by hand.

## Task lifecycle (`baton task`)

`baton task` extends the same control plane with a generic, service-owned
asynchronous job: a command that keeps running (and reports back) after the
submitting turn/process has already exited. It exists because a headless
`baton serve --agent-cmd` turn runs one cold agent invocation per mailbox
message and has no resident place to wait on a slow command; a task is that
missing place, owned by the same `service run` process that owns sessions.

```
baton task start [--control <dir>] --session <id> --command <program>
                 [--arg <arg>]... [--cwd <dir>] [--env KEY=VALUE]...
                 [--milestone-ms <n>]... --max-duration-ms <n>
                 --callback-inbox <dir> [--callback-role <name>]
baton task status [--control <dir>] [--task <id>]
baton task cancel [--control <dir>] --task <id>
```

- **`task start`** submits a `TaskSpec` (schema `baton.task-spec/v1`) and
  returns a stable task id as soon as `run` has spawned the command and
  persisted its durable record in `tasks/<id>.json` — like `service start`,
  it never waits on the command
  to finish, and fails fast if no `service run` is live on `--control`. The
  `--session` value must name a managed session whose durable record exists
  and whose recorded process is currently live. A missing record or a stale
  record whose process is no longer live is rejected with a non-zero owner
  error before any task process, log directory, or `TaskRecord` is created.
  Every later admission failure `run` can name — the log directory could not
  be created, the command could not be spawned or corroborated, the
  `TaskRecord` could not be written — is answered the same way, as a
  task-start response carrying `error` instead of a task id, so a command that
  cannot spawn fails immediately with its real reason rather than as a
  ten-second await timeout. No durable task record survives such a failure,
  and a refused start leaves no log directory behind either.
  A command that exits at once is not such a failure, even when it is gone
  before `run` can read its start identity: the client gets a task id, and the
  terminal record and callback carry the real exit code. Its record then holds
  `started_at: "exited-before-probe"` and `start_epoch_secs: 0`, which match no
  process, so a restarted `run` never signals whatever holds that PID later.
  Only a command that is still alive with no readable identity is killed and
  refused.
  While waiting for the response, the submitting client probes the control
  lock. If `run` releases that lock before answering, the client takes the
  short-lived admission lock, re-checks for a response, writes a durable
  rollback marker into `task-start-rollback/`, then removes the still-pending
  request from both
  `task-requests/` and `task-processing/` and exits non-zero with a `task start
  request was not admitted` error. Startup reconciliation or the request loop
  clears the marker only after it has removed any associated task record and
  process, so a supervisor crash during cleanup leaves the request suppressed
  on the next restart. A response
  already written before the lock is released wins this race and remains a
  successful task start.
- **`--session <id>` is the ownership tag, not a routing target.** A task is
  owned and reaped by whichever `baton service` session names it here,
  independent of where its events are delivered — see "Ownership vs. callback"
  below.
- **`--cwd <dir>`** sets the task command's working directory. A relative path
  is resolved lexically against the submitting `task start` client's current
  directory; an absolute path is preserved unchanged. The resolved path is
  persisted in the task record before the service spawns the command. If the
  flag is omitted, the command inherits the service's working directory.
- **`--env KEY=VALUE`** overrides one variable in the task's environment;
  every other variable is inherited from `service run`. A credential-named
  pair with a non-empty value is never forwarded or persisted: the client
  drops it before writing the request and names it on stderr, and the task
  inherits that variable from the service environment instead. A name is a
  credential when any `_`-delimited segment, case-insensitively, is `TOKEN`,
  `KEY`, `SECRET`, `PASSWORD`, `PASSWD`, `PASS`, `APIKEY`, `ACCESSKEY`,
  `SECRETKEY`, `CREDENTIAL`, or `CREDENTIALS` (so `GH_TOKEN_2` and
  `SEQ_API_KEY_READONLY` match, `KEYBOARD_LAYOUT` does not). An empty value
  (`--env GH_TOKEN=`) is kept, so a caller can still keep the service's value
  out of the task. `service run` scrubs the same pairs again at admission, for
  requests written by an older client.
- **`--milestone-ms <n>` is opaque to baton except for ordering validation.**
  Supplied durations (elapsed ms since spawn) must be strictly ascending; zero
  or more values are allowed, but duplicates and decreases are rejected as a
  usage error. The core carries no default duration set and no cadence
  semantics; a caller supplies whichever durations it wants an event at, or
  none. The same timer that enforces `--max-duration-ms` also fires milestones,
  so there is no separate scheduler subsystem and no consumer-side polling
  requirement.
- **`--callback-inbox <dir>` / `--callback-role <name>`** address a mailbox
  root exactly like every other `baton` surface (`SessionSpec.inbox`,
  `send --to`, …): `inbox` is where events land, `role` is an optional
  identity tag carried on the delivered envelope for the recipient's own
  framing. A relative inbox path is resolved lexically against the submitting
  `task start` client's current directory and persisted as an absolute path;
  an absolute path is preserved unchanged. Neither the inbox nor role is used
  to resolve delivery beyond that.
- **`task status`** reports one task (`--task <id>`) or every known task:
  `running`/`completed`/`failed`/`timeout`/`cancelled` state, exit code,
  elapsed milliseconds, `live` plus the distinct `liveness` identity state,
  and the following task identity/output fields:
  `command` is the effective executable identity, while `stdout_path` and
  `stderr_path` are the paths to the captured stdout and stderr logs
  under `task-logs/<task-id>/`.
  These fields are present for both running and terminal tasks. Reads the
  durable `TaskRecord` directly by PID, so it works whether or not `run` is
  currently alive. Listing every task skips, rather than fails on, a task
  record that fails to parse as JSON — the same skip-and-warn posture as
  `service status`.
- **`task cancel`** is idempotent: after dropping a cooperative cancel sentinel
  into `task-cancel/`, it terminates the task's Job Object on Windows or
  process group on Unix, so the
  resulting terminal event reads `cancelled` rather than `failed`. It is a
  no-op success if the task is already gone.
- **Unix task draining** treats the task's process group as the ownership and
  reaping boundary. If the direct command exits while a same-group descendant
  remains, the durable task record stays `running`; status, cancellation, and
  max-duration enforcement continue to track and signal that group. The task
  becomes terminal only after the group drains, matching Windows' Job Object
  active-process-count behavior. A descendant that detaches into another
  process group is outside this boundary.

### Supervisor restart reconciliation

`service run` scans durable task records before it accepts new requests.
Startup first drops credential env values (see `--env` above) from every task
record and pending task request written before that rule existed, so nothing
on disk carries them and a re-claimed request inherits them from the current
service environment. A restart does not respawn live sessions or tasks. Tasks
are supervised again. Sessions keep running, but on Unix the new supervisor
does not track them: `service status`, `stop` and `teardown` act on them by the
PID in their durable records. On Windows the new supervisor also reopens their
Job Objects. A live process keeps the environment it started with: rotating or revoking a credential for those takes stopping and
relaunching the session from a clean environment (`mat baton restart
<session>` in my-ai-team). A
record that fails to parse as JSON — e.g. truncated by a crash mid-write — is
skipped with a stderr warning naming the file rather than aborting startup; the
remaining tasks are rehydrated and supervised normally. Each
new running record stores the task's spawn time as Unix epoch milliseconds, so
milestone and max-duration decisions continue from the original task start
after a restart. Linux requires a recorded `/proc/<pid>/stat` start key to
match the current process; a missing key uses the fail-closed argv fallback,
while a mismatched key is `dead` and is never adopted or signalled. On macOS,
an absent or mismatched `lstart` key uses the task instant corroborator
described above, so a live exec-replaced task remains tracked instead of being
finalized as failed.

The restarted supervisor cannot recover a `std::process::Child` handle for a
task reparented to init. It therefore tracks a corroborated PID directly and,
on Unix, the recorded process group as well: milestones and timeout signals
continue while either the direct PID or a same-group descendant is live. A
rehydrated Unix task whose direct PID is gone but whose group still has a
member remains `running`; an unresolved group probe is retained and never
treated as drained. Once the group is drained, no exit status can be
recovered through this path, so the task is recorded as `failed` with
`exit_code: null`; a timeout or cancellation remains `timeout` or `cancelled`
when the supervisor initiated that outcome. A timeout is kept across a restart:
the supervisor saves `timeout_at_ms` in the task record before it sends the
first timeout signal. A restarted supervisor therefore records a task it finds
dead as `timeout`, and kills one still live when the original two-second grace
period ends. If the record cannot be saved, the supervisor warns on stderr and
signals the task anyway; only a crash before a later save can then lose the
timeout. On Windows, the equivalent Job
Object active-process count continues to define the drain boundary while the
recorded PID is still live. A missing Job Object no longer changes a matching
*live* PID to `unresolved`; it only changes termination from tree-wide to
PID-only, with a descendants-may-survive warning. Once the recorded process
is itself gone, whether its PID is absent or reused by another process, a Job
Object confirmed destroyed — its name no longer resolves because the object
itself is gone, not because the probe failed — means the whole tracked tree,
including the last handle that kept the object alive, has already exited; that is recorded as `failed` with `exit_code: null`, the
same as the Unix drained-group case, rather than left `unresolved`. A
transient probe failure (e.g. access denied) does not imply the tree
exited: it stays `unresolved` and retries under the same fail-closed ladder.
State is persisted
before the deterministic terminal callback is
delivered, and a delivery failure leaves the tracker in place to retry the
same event id under the bounded backoff described in "Event delivery and
dedup contract" below. A terminal record whose delivery has not yet
succeeded (`terminal_delivered_at_ms: null`) is replayed on the next startup
for the same reason; the mailbox's done ledger drops it if delivery already
completed elsewhere. Once delivery succeeds, `run` persists
`terminal_delivered_at_ms` before continuing, so a record that survives a
restart with that field already set is never redelivered — rehydration reads
it back and goes straight to the retention check described in "Terminal
record retention" below.

Milestone delivery is decoupled from supervision: a milestone whose callback
inbox is unavailable is retried on the same bounded backoff, but its failure
never aborts the tick. The child-exit reap, the `max_duration_ms`
`SIGTERM`/`SIGKILL` escalation, and the cancel-sentinel consumption all still
run on a tick whose milestone delivery is failing or backed off, so an
unreachable inbox can neither keep a task un-reapable nor re-fire the same
milestone at the loop rate.

Prepared admissions are not active tasks: startup reconciliation owns their
cleanup, and `rehydrate_tasks` excludes them from the in-memory tracker. If a
prepared task's PID identity is unresolved, its durable record and rollback
marker remain in place while pending request locations are discarded. The
service does not finalize the task or deliver a terminal callback. A later
startup removes the record and its admission files after the PID is positively
dead. `service teardown --force` is the explicit operator path for removing
that residue; it drops a record whose identity remains unresolved without
signalling its PID.

Task admission is a durable transaction keyed by the task-start request id.
After spawning and persisting a `TaskRecord`, `run` records the `prepared`
phase, then durably changes it to `committed` before publishing the success
response into `task-responses/`, and finally records `responded` while holding
the admission lock. The task-start client takes that same lock, atomically
renames the response to a private claim, parses it, writes
`task-start-ack/<request-id>.json`, and removes the claim only after the
acknowledgement is durable. A claim without an acknowledgement is restored to
`task-responses/` on the next startup.

Startup reconciliation removes a prepared task only after its process is
positively dead (or its record is already terminal), including its process and
task record. An unresolved prepared task remains durable and is excluded from
rehydration until a later probe resolves its identity. For rollback, the
marker is cleared only after the task record, response/claim files, and both
pending request locations have been removed; repeated startup passes are
therefore safe if the supervisor crashes during cleanup. A committed task with
an acknowledgement is finalized as `responded` without recreating its
response. A committed task with an existing response or recoverable claim is
also finalized as `responded`; one with neither gets one response before the
phase is finalized. Response publication and phase persistence failures leave
the record `committed` for a later retry, while the task remains tracked and
is never spawned again. A responded task is retained without recreating a
response already consumed by the client. This ordering makes the task record
and its response boundary recoverable without replaying a spawned command.

### Event delivery and dedup contract

Each configured milestone and the eventual terminal outcome produces exactly
one event, delivered via the same atomic mailbox write every other `baton`
surface uses (`mailbox::deliver_to`, see
[`src/mailbox.rs`](../src/mailbox.rs)) into the callback inbox's `pending/` as
a `baton.message/v1` envelope with `kind: "notify"` (see
[`src/message.rs`](../src/message.rs)) and a JSON `TaskEventBody` (`task_id`,
`kind: "milestone"|"terminal"`, and — depending on kind — `milestone_index`,
or `state`/`exit_code`/`elapsed_ms`) as its `body`.

Every event's id is **deterministic and content-addressable**: composed only
from the task id, the event kind, and — for a milestone — that milestone's
configured index (e.g. `<task-id>-milestone-0`, `<task-id>-terminal`; see
`task_event_id` in [`src/task.rs`](../src/task.rs)). No wall-clock or
fire-time input feeds the id, so a crash-restart replay or any other
redelivery regenerates the exact same id every time. Delivery is
at-least-once, matching every other `baton` mailbox path; a consumer dedups a
redelivered event for free via the mailbox's own `done/`-membership check
(`Mailbox::claim_next` drops an id it has already claimed-and-completed) — no
resident store or polling loop needed between turns.

When a callback inbox is unavailable, both milestone and terminal delivery
follow the same **bounded exponential backoff**: the first failure waits one
second, each subsequent failure doubles the delay up to a one-minute cap, and
after ten failed attempts the event is dropped with a single summary warning
rather than retried forever. Between attempts the delivery is simply skipped —
there is no per-tick write or warning, so a persistently stuck inbox cannot
flood the log at the loop rate. The backoff clock is the injectable `Clock`,
so the schedule is deterministic in tests. The two event kinds differ only in
what a drop means: dropping a terminal event drops the task from the in-memory
tracker, while dropping a milestone advances past it (persisted, so a restart
does not re-enter it) and leaves the task supervised. A milestone that
succeeds on retry is still delivered exactly once — `delivered_milestones`
only advances on a delivered or dropped index, never regressing, so an earlier
delivered milestone is never redelivered when a later one recovers.

### Terminal record retention

A task's durable record is not removed the moment its terminal callback is
delivered. `run` stamps `terminal_delivered_at_ms` on the `TaskRecord` when
delivery succeeds and keeps the record — so `task status` can still report a
finished task's exit code, elapsed time, and log paths — until
`--task-retention <duration>` (default 24 hours, see `DEFAULT_TASK_RETENTION_MS`
in [`src/service/task_tick.rs`](../src/service/task_tick.rs)) has elapsed
since that stamp. Once the window elapses, the next tick reaps the record —
removing `tasks/<id>.json`, its task-start transaction files, and its cancel
sentinel — the same way a task with no configured retention grace was reaped
before this contract existed. The reap also removes the task's captured
`stdout`/`stderr` logs under `task-logs/<task-id>/`: the record is the only
pointer to that tree, so the two are reclaimed together and `--task-retention`
is the single knob bounding both. Until the window elapses the logs stay in
place, so a finished task's `stdout_path`/`stderr_path` from `task status`
still resolve to readable files. Afterwards, `task status` reports an empty
result for a reaped id exactly as it does for one that never existed. Windows
reclaims task logs through the same shared reap helper, so the behavior is
identical on both platforms. This retention window applies only to the
tick-driven reap on delivery; `service stop`/`service teardown` still remove a
task's terminal record immediately as part of reaping its owning session,
described next.

### Dead session retention

A session that dies without `service stop` or `service teardown`, for example
in a crash or a restart of the service, leaves its record behind. `run` removes
that record, and on Unix the session's captured `stderr.log`, once the session
has been dead for `--session-retention <duration>` (default 7 days). It checks
at startup and then once a minute.

The modification time of `sessions/<id>.json` is when the session was last
seen alive: each check renews it for every session that is not proved dead.
Mailbox activity does not count, because another session may serve the same
inbox by now.

- A live session is never removed, whatever its age. Neither is one whose
  process cannot be identified (`"liveness": "unresolved"`).
- A dead session is kept while a task record still names it. Removing the
  session first would leave the task out of reach of `service stop`.
- Only the service's own files are removed. The inbox and outbox are not
  touched, no `serve.stop` is written, and no process is signalled.

### Ownership vs. callback

A task's ownership and reaping are scoped strictly to the `--session <id>` it
names, never to its callback target. `service stop --session <id>` and
`service teardown` reap every task owned by that session: tasks with a
corroborated live identity have their process group stopped on Unix or Job
Object terminated on Windows and their records removed, initially unresolved
tasks are retained for a later cleanup attempt, and terminal task records are
removed without signalling their recorded PID. Every task record removed on
these paths takes its `task-logs/<task-id>/` tree with it, and a session that
is reaped cleanly — dead, with no residue left behind — also has its own
`sessions/<id>/` log directory removed along with `sessions/<id>.json`. A
session or task left as residue keeps both its record and its logs, so the
operator can still read why. Windows `serve` sessions write no session log
directory at all, so only the record is removed there; Windows *task* logs are
reclaimed exactly as on Unix.
This applies even if a task's `--callback-inbox` points somewhere entirely
outside the owning session's own mailbox. Task admission and those cleanup
paths share the short-lived `service.admission.lock`, so cleanup cannot leave a
task admitted after its owner record has been removed. Cleanup releases that
lock while it waits out a grace window and re-acquires it before mutating
anything further; the boundary still holds, because admission is gated on a
*live* owner and the whole request runs inside one hold of the lock, and
because the session's escalation ladder runs before task reaping — so once
cleanup has observed the session dead under the lock, nothing further can be
admitted for it. The final rescan and the session-record removal share one
uninterrupted hold. The callback is a delivery target only.

### Injectable clock

The task loop's milestone/max-duration timing decisions are driven by an
injectable `Clock` trait (`SystemClock` in the real `run_service` loop, a
manually-advanced `FakeClock` in tests; see [`src/task.rs`](../src/task.rs)),
so a contract test can submit
a task and drive it through milestone and terminal delivery without any real
`sleep` — see `service::imp::tests::tick_one_task_delivers_milestone_via_fake_clock_no_real_sleep`
in [`src/service.rs`](../src/service.rs). A separate live-subprocess
regression, `service_task_survives_submitting_client_and_is_owned_by_run` in
[`tests/integration_test.rs`](../tests/integration_test.rs), proves the
ownership/survival contract against a real `baton service run`, with trivial
real thresholds and no `sleep()` of its own beyond bounded polling for
delivery.

### `bg-run` integration boundary

`baton task` is generic and provider-neutral: it owns process and mailbox
lifecycle only, never an agent's context or model conversation, and carries
no `bg-run`-specific naming or default cadence. The my-ai-team `bg-run`
command is the product-facing adapter: it translates its own options into a
`baton task start` call, supplies its own milestone-duration defaults (baton
core has none), maps delivered task events onto its existing `[relay]`
wake/result-file contract, and returns the task id immediately. `bg-run` is
not, and will not become, a `baton` command name — Baton core exposes only
the generic `task` namespace.

## systemd setup

`packaging/systemd/baton.service` is an example per-user unit:

```bash
mkdir -p ~/.config/systemd/user
cp packaging/systemd/baton.service ~/.config/systemd/user/
# set BATON_HOME in the unit only when the default home is not suitable
systemctl --user daemon-reload
systemctl --user enable --now baton.service
```

Neither `ExecStart` nor `ExecStop` passes `--control`, so the copied unit
needs no path editing on a default host: both use the per-user default
`<BATON_HOME>/service`. Set `BATON_HOME` in the unit when the default home is
not suitable, or add the same explicit `--control <dir>` to both `ExecStart`
and `ExecStop` for an isolated control plane.

Both lines run `~/.local/bin/baton`, where `npm install --global` and
`baton install` put the binary. For a `cargo install` binary, change
`.local/bin` to `.cargo/bin` in the `ExecStart` and `ExecStop` lines.

What survives each event:

- **Supervisor crash.** Sessions keep running with the same PIDs, because
  `KillMode=process` limits systemd's own kill to the main process.
  `Restart=on-failure` starts a new `service run`. The new `run` does not
  regain the sessions' child handles, but `service status`, `stop` and
  `teardown` still find them through their durable records. The process that
  inherited them reaps them when they exit.
- **OOM kill.** `OOMPolicy=continue` keeps the unit up when the kernel kills
  one process in it, such as an agent, so the other sessions keep running. If
  the kernel kills `service run` itself, that is a supervisor crash.
- **Normal stop.** `systemctl --user stop` and `restart` run `ExecStop`
  (`service teardown`), which ends every session. `restart` does not start
  them again.

Because of `KillMode=process`, systemd does not clean up sessions that a
failed `teardown` leaves running. `systemctl --user stop` still exits 0 in that
case; `systemctl --user status baton.service` shows the unit as `failed`. Run
`baton service teardown` to end those sessions.

An installed unit is a copy, so it does not change when baton is upgraded. To
update it, copy the unit again, reapply your own edits, and reload:

```bash
cp packaging/systemd/baton.service ~/.config/systemd/user/
grep '^Exec' ~/.config/systemd/user/baton.service   # must name your installed binary
systemctl --user daemon-reload
```

The reload applies the new settings to a running unit without a restart. If
the `Exec` lines name a missing binary, the next `stop` fails this way.

Run `loginctl enable-linger <user>` if the service should also survive the
user's last session logging out.

## macOS launchd setup

`packaging/launchd/baton.plist` is an example per-user LaunchAgent. It uses
`KeepAlive` with `SuccessfulExit=false`, so a crash restarts `service run` but
the clean exit caused by `baton service teardown` does not fight the stop path.
The example contains `/Users/YOUR_USER` placeholders because LaunchAgent
`ProgramArguments` entries do not expand `~` or `$HOME`. It runs
`.local/bin/baton`; for a `cargo install` binary, change that to
`.cargo/bin/baton` in the first `ProgramArguments` string.

Install it for the current login session:

```bash
AGENT_LABEL=com.shukebeta.baton.service
AGENT_PATH="$HOME/Library/LaunchAgents/${AGENT_LABEL}.plist"
mkdir -p "$HOME/Library/LaunchAgents" "$HOME/.baton"
cp packaging/launchd/baton.plist "$AGENT_PATH"
# Replace every /Users/YOUR_USER placeholder in "$AGENT_PATH" first.
plutil -lint "$AGENT_PATH"
launchctl bootstrap "gui/$(id -u)" "$AGENT_PATH"
launchctl print "gui/$(id -u)/$AGENT_LABEL"
```

Check the loaded job with `launchctl print`. For a clean stop, tear down
managed sessions before unloading the LaunchAgent:

```bash
AGENT_LABEL=com.shukebeta.baton.service
baton service teardown --control "$HOME/.baton/service"
launchctl bootout "gui/$(id -u)/$AGENT_LABEL"
```

`launchctl bootout` alone is not the clean-stop operation: managed sessions
are separate process-group leaders and can outlive the LaunchAgent. The
explicit `service teardown` first stops those sessions and the supervisor;
`bootout` then removes the stopped job. To uninstall the integration after the
clean stop, remove the per-user plist:

```bash
rm -f "$HOME/Library/LaunchAgents/com.shukebeta.baton.service.plist"
```

This LaunchAgent is login-scoped and is intentionally not a root-owned
LaunchDaemon; it does not promise survival across logout.

## Upgrading the `baton` binary under a live service (Unix)

Replacing the `baton` executable on disk in place — a `cargo install` rerun,
a package manager upgrade, a systemd-managed redeploy — while `service run`
is still live does not require restarting it first. `service start` keeps
working: a managed service definition that launches `run` by absolute path
(the systemd unit above) recovers through that same absolute path once it
points at the new file; a `run` launched by bare name (found on `PATH` at
launch, e.g. an interactive `baton service run`) recovers through a fresh
`PATH` lookup at spawn time. `service status`, already-running sessions, and
`service teardown` are unaffected either way.

If neither resolution succeeds — the replaced file is removed outright
rather than replaced, or a bare-launched service's `PATH` no longer contains
`baton` — `service start` fails with a diagnostic naming the stale
executable path. Recover with:

```bash
baton service teardown --control <dir>   # then relaunch `service run`
# or, for the packaged systemd unit:
systemctl --user restart baton.service
```

This recovery path is Unix-specific; the fallback does not run on Windows.

## `baton upgrade` and a live service

`baton upgrade` (see the README's
[upgrade section](../README.md#upgrading-a-release-archive-install)) checks the
selected control plane — `--control <dir>`, default `<baton home>/service` —
before it replaces the binary.

**Unix.** The upgrade renames the verified binary over the installed one,
exactly as above. It never restarts `service run` or its OS supervisor:
running sessions, their records, and their mailboxes are untouched, and the
next `service start` launches the new binary. The command reports the service
it found and re-probes it after the swap.

**Windows.** A running image cannot be replaced, and Baton selects no Windows
service manager, so the upgrade changes nothing and reports it as deferred
when the control plane has a live `service run` (even with no sessions) or any
live managed session. To upgrade:

1. stop the service with the supervisor that runs `baton service run` (or
   `baton service teardown --control <dir>`);
2. rerun `baton upgrade`;
3. start the service again with its supervisor.

With neither running, the updater stages the verified binary beside the
install as `<exe>.baton-upgrade-new` and exits. A detached helper (a copy of
the current binary at `<baton home>/upgrade/helper-<key>.exe`) waits for it to
exit, swaps the new binary in, checks its `--version`, and writes the receipt.
Any failure restores the previous binary. The helper records its outcome and
recovery steps in `<baton home>/upgrade/helper-<key>.json`, which
`baton upgrade --check` reports along with any leftover
`*.baton-upgrade-new`/`*.baton-upgrade-old` files. `--check` never deletes
them; the next confirmed `--adopt` or upgrade does, once no helper is still
running. A `.baton-upgrade-old` that may be the only copy of the previous
binary (the install no longer matches its receipt) blocks both until the
operator restores or deletes it.
