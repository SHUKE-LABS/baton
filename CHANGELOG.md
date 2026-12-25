# Changelog

All notable changes to this project are recorded here.

Baton is installed by pinning a git tag (see [README](README.md#install)), and
stability is an explicit non-goal at 0.1.0 — breaking changes are expected
between tags. This file records what a tag bump includes, so a consumer can
decide whether to re-pin deliberately. Versions do **not** yet follow semantic
versioning.

_Generated from release tags with `bash scripts/release.sh generate-changelog`._

## v0.25.0 … v0.23.0 (2026-12-25)

### Features
- feat(release): publish each merge under the npm beta tag and promote one stable release a day (#459)
- feat(pick): show the live transcript of a running agent turn (#475) (#479)
- feat(service): remove records of long-dead sessions (#476) (#480)

### Fixes
- fix(service): keep a task timeout across a supervisor crash (#460)
- fix(npm): replace the native binary by rename on install (#466)
- fix(service): keep sessions alive when the packaged unit loses one process (#467)
- fix(pick): keep pasted lines and unsent text in the message prompt (#468)
- fix(converse): write the trail turn by turn (#465) (#469)
- fix(service): fail service start when the session dies at startup (#470)
- fix(service): report a startup exit that precedes the identity read (#472)
- fix(service): admit a task that exits before its identity is read (#473) (#474)
- fix(service): stop only the session a record describes (#477) (#478)

## v0.22.7 … v0.21.10 (2026-12-24)

### Features
- feat(pick): label, tail and message sessions that have no role (#431) (#447)

### Fixes
- fix(serve): end an agent turn on process exit, not pipe EOF (#426) (#432)
- fix(serve): retry mailbox I/O errors instead of losing the message or exiting (#427) (#434)
- fix(release): build the arm64 macOS binary on the organization's own runner (#435) (#436)
- fix(serve): an agent timeout ends the agent's whole process tree (#438)
- fix(ci): run macOS jobs on the organization's own Macs (#443) (#444)
- fix(pick): draw each line at column 0 within the terminal width (#429) (#441)
- fix(pick): refresh every 5 s so a dead session shows as failed (#430) (#446)
- fix(service): ignore other groups' process states in the macOS group scan (#451) (#452)
- fix(service/windows): end a task whose PID was reused after it exited (#439) (#453)
- fix(release): publish the root npm package only after npm serves every platform package (#440) (#457)
- fix(release): push branch and tag atomically and skip orphan tags (#445) (#458)

### Other Changes
- test(service): wait for process state in four racy tests (#433) (#449)
- test(participant): allow slow process start before two timeouts (#437) (#450)
- test(mailbox): serialize lock-release tests with forks (#454) (#456)

## v0.21.9 … v0.21.7 (2026-12-20)

### Other Changes
- test: wait for task-start ack reconciliation (#418) (#423)
- test(service): reap macOS grace-wait leader before probe (#424)
- test(service): avoid executable copy race in integration tests (#425)

## v0.21.6 … v0.21.2 (2026-12-19)

### Fixes
- fix(release): extract npm zip without unzip (#411)

### Other Changes
- feature/issue 413 adhoc breaker counter verb (#414)
- test: bound task admission loss integration cleanup (#415)
- test(service): gate macOS restart fixture identity probe (#419)
- test: diagnose service stop cleanup flake (#417) (#420)

## v0.21.1 (2026-12-18)

### Other Changes
- ci(release): log npm publish OIDC exchange (#409)

## v0.21.0 … v0.20.1 (2026-12-10)

### Features
- feat: send messages from baton pick (#407)

### Other Changes
- Add read-only baton session picker (#406)

## v0.20.0 … v0.19.3 (2026-12-07)

### Features
- feat: isolate service sessions in pid namespaces (#402)

### Fixes
- fix(release): add npm repository metadata for OIDC (#399)

### Other Changes
- test: resolve timeout helper from cargo artifact (#401)

## v0.19.2 (2026-11-11)

### Other Changes
- ci(release): prepare npm trusted publishing (OIDC) (#397)

## v0.19.1 … v0.19.0 (2026-10-13)

### Features
- feat(serve): per-serve worker outcome summary exposed via service outcome (#393)

### Other Changes
- test(windows): deflake windows_service_task via bounded-retry helpers (#394) (#395)

## v0.18.1 … v0.18.0 (2026-10-12)

### Features
- feat(cli): add `baton upgrade` coordinated self-upgrade (#337) (#390)

### Other Changes
- ci(release): ship the mat adapter in published binaries (#388) (#392)

## v0.17.2 … v0.17.1 (2026-10-11)

### Fixes
- fix(service): forced cleanup never signals an unproved PID (#382) (#387)
- fix(service): task env never persists credential values (#386) (#389)

## v0.17.0 (2026-10-10)

### Features
- feat(send): native send by session manifest with liveness and structured origin (#383) (#385)

## v0.16.0 (2026-09-21)

### Features
- feat(service): forward --agent-batch-max/--agent-input through service start (#380) (#381)

## v0.15.0 … v0.14.1 (2026-09-19)

### Features
- feat(serve): opt-in batching for --agent-cmd via --agent-batch-max/--agent-input (#379)

### Docs
- docs(mailbox): state the inbox/outbox delivery model once (#377)

### Other Changes
- ci: pin linux release runners to ubuntu-22.04 for a lower glibc floor (#378)

## v0.14.0 … v0.13.0 (2026-09-16)

### Features
- feat(cli): add global --pretty flag for human-friendly JSON output (#370) (#371)
- feat(serve): route a request's reply into the sender's inbox when --registry resolves it (#373)

## v0.12.0 … v0.9.4 (2026-09-15)

### Features
- feat(serve): hand --agent-cmd child the envelope metadata via BATON_* env (#367)
- feat(status): derive daemon liveness from serve.lock, drop claim-age crash heuristic (#368)
- feat(mailbox): prune unconsumed outbox replies and add serve --retention (#369)

### Fixes
- fix(mailbox): claim_next in delivery order, not read_dir order (#366)

## v0.9.3 (2026-09-13)

### Other Changes
- ci: document known flake class in workflow header (#357) (#359)

## v0.9.2 (2026-09-12)

### Fixes
- fix(serve): make external-agent turn timeout explicitly unbounded (#355) (#356)

## v0.9.1 … v0.7.0 (2026-09-11)

### Features
- feat!: slim baton to a harness-only default build (#339) (#348)
- feat: grouped per-command help and bare-invocation help (#347) (#349)
- feat(service status): publish live daemon's exe and version (#351)

### Fixes
- fix(tests): widen service-stop reap wait budget to cover documented worst case (#354)

## v0.6.2 (2026-09-10)

### Docs
- docs: add reciprocal pointer to leg CLI client (#344)

## v0.6.1 (2026-09-06)

### Fixes
- fix(release): use unambiguous local path for npm publish (#346)

## v0.6.0 … v0.5.0 (2026-09-05)

### Features
- feat: publish npm packages per platform (#340)
- feat(npm): add baton install verb with auto-run on npm -g and one-time hint (#343)

### Fixes
- fix(test): wait for response-failure marker consumption before asserting (#341)

## v0.4.25 … v0.4.22 (2026-09-02)

### Fixes
- fix(service/windows): finalize tasks whose whole tree exited during downtime (#332)
- fix(service/windows): keep transient open_job errors fail-closed as Unresolved (#334)
- fix(service): recover baton service start after the running binary is replaced (#336)

### Refactors
- refactor(service): extract client control-plane layer into src/service/control.rs (#331)

## v0.4.21 … v0.3.51 (2026-09-01)

### Features
- feat(cli): default service control directory (#295)

### Fixes
- fix: bound reconciliation wait in prepared-rollback dedup test (#306)
- fix(test): gate macOS record-grace leader until its identity is recorded (#308)
- fix(service/windows): release the admission lock across stop/teardown grace waits (#307)
- fix(service/windows): serialize finalize_task's terminal write with the admission lock (#311)
- fix(service): rate-limit the non-Linux owned-drain and Windows liveness probes (#312)
- fix(service): reap terminal task records after a retention window (#317)
- fix(service): skip malformed durable records instead of bricking startup/status (#320)
- fix(service): reclaim task and session log dirs with their records (#321)
- fix(service): skip invalid UTF-8 durable records (#322) (#323)
- fix(service/windows): port unix session-stop-marker admission protocol (#324)
- fix(service): make linux liveness fixtures deterministic (#328)
- fix(mailbox): retry atomic_write's temp-file create past transient NotFound (#329)

### Refactors
- refactor(service): share session and task control plumbing (#285)
- refactor(cli): share session spec flag parsing (#286)
- refactor(log): share session outcome pairing (#287)
- refactor(service): share record and channel helpers (#299)
- refactor(service): share task tick liveness (#303)
- refactor(service): extract shared task_liveness_for_tick freshness predicate (#316)
- refactor(service): migrate task-admission transactional core to shared admission module (#326)

### Performance
- perf(service): cache task records across stop/teardown to avoid double listing (#325)

### Docs
- docs(mailbox): correct agent stderr persistence dichotomy (#304)
- docs(service): match systemd snippet to the shipped unit (#305)

### Other Changes
- design(service): add platform process seam (#297)
- test(service): cover rescan_owned_tasks' force=true branch on both platforms (#310)
- test(service): wait for forced task termination (#314)

## v0.3.50 … v0.3.45 (2026-08-31)

### Fixes
- fix(service): rate-limit grace-wait liveness scans (#269)
- fix(log): warn on uncorrelated session pairing loss (#274)
- fix(transport): preserve Claude stop reason (#276)
- fix(log): preserve session pairing across message paths (#277)
- fix(service): signal groups without PATH dependency (#280)
- fix(service): bound teardown control release wait (#281)

## v0.3.44 … v0.3.36 (2026-08-30)

### Fixes
- fix(task): reject unordered milestones (#248)
- fix(mailbox): clean malformed reply claims (#251)
- fix(task): validate milestone order at service admission (#252)
- fix(quickstart): wait for serve readiness (#255)
- fix(service): cache Linux rehydrated group scans (#258)
- fix(service): probe task record existence without parsing (#260)
- fix(service): cache owned Linux group scans (#262)
- fix(participant): retain stderr on child timeout (#263)
- fix(participant): cap child stdout retention (#267)

## v0.3.35 … v0.3.20 (2026-08-29)

### Fixes
- fix(service): persist Unix session daemon stderr (#227)
- fix(service): gate task test seams from releases (#228)
- fix(session): announce fresh REPL banner (#231)
- fix(service): release the admission lock across stop/teardown grace waits (#221)
- fix(log): pair exchanges by correlation in parse_jsonl (#203) (#232)
- fix(participant): make synthesized reply message_ids unique per emission (#234)
- fix: preserve invalid child output (#238)
- fix(service): skip vanished /proc entries in the group scan (#242)
- fix(service): bounded backoff for milestone delivery, decoupled from supervision (#240)
- fix(windows): escape cmd metacharacters in agent args (#245)

### Docs
- docs(service): add service.probe.lock and undocumented task directories to inventory (#229)
- docs(service): name the session-stopping/ stop-ownership marker (#244)

### Other Changes
- test(log): cover `log merge` trail discovery and warning glue (#208) (#235)
- fix/issue 204 rehydrated probe rate (#233)
- test(serve): cover the `serve --role` composition end-to-end (#239)
- test: make integration deadlines configurable (#241)

## v0.3.19 … v0.3.9 (2026-08-28)

### Fixes
- fix(service/windows): keep direct child's exit outcome across descendant drain (#210) (#211)
- fix(service/windows): recover tasks after supervisor restart (#212)
- fix(service): answer unadmittable start requests with the real reason (#213)
- fix(cli): scope --index to log replay in the help synopsis (#216)
- fix(service): back off stuck terminal callback delivery (#218)
- fix(mailbox): bound the done/ dedup ledger with an operator prune (#217)
- fix(service): drain Unix task process groups (#214)
- fix(windows): preserve backslashes in agent args (#223)

### Docs
- docs(service): clarify start flag scope (#225)
- docs(protocol): complete exchange event table (#226)

### Other Changes
- test(service/windows): cover task admission recovery (#220)

## v0.3.8 (2026-08-27)

### Fixes
- fix(participant): keep quoted program paths intact through cmd /D /S /C on Windows (#197)

## v0.3.7 … v0.3.5 (2026-08-25)

### Fixes
- fix: raise exec-replace poll deadline from 2s to 10s in four service tests (#184)
- fix: retry control-lock acquisition in lock-inheritance test to cover fork-to-exec window (#185)
- fix(serve): capture and persist agent stderr on every turn, not only on failure (#186)

## v0.3.4 … v0.3.3 (2026-08-23)

### Fixes
- fix: use supported Intel macOS runner for releases (#179)

### Other Changes
- ci: migrate actions to Node 24 (#180)

## v0.3.2 … v0.3.1 (2026-08-22)

### Features
- feat(release): generate CHANGELOG.md from release tags (#174)

### Docs
- docs: split README into a landing page plus docs/ topic pages (#177)

### Other Changes
- feat/issue 175 checksummed releases (#178)

## v0.3.0 (2026-08-10)

### Features
- feat(service): implement Windows service and task ownership (#172)

## v0.2.12 … v0.2.11 (2026-08-09)

### Docs
- docs: document notify message kind (#169)

### Other Changes
- Persist macOS start epoch for legacy records (#171)

## v0.2.10 (2026-08-04)

### Fixes
- fix: synchronize README with released version (#167)

## v0.2.9 … v0.2.1 (2026-08-03)

### Fixes
- fix: make task admission restart-safe (#150)
- fix: stabilize macOS service liveness keys (#153)
- fix: ignore unreachable release tags (#155)
- fix: keep task rollback markers durable through cleanup (#156)
- fix: make task start response consumption restart-safe (#157)
- fix: retain unresolved prepared task admissions (#162)
- fix: avoid signalling terminal task records (#163)
- fix: retain unresolved tasks without grace wait (#165)

### Other Changes
- fix/issue 158 liveness unresolved (#159)

## v0.2.0 (2026-08-02)

### Features
- feat(session): session-scoped JSONL trail (session_id + turn markers) (#79)
- feat(session): resume a prior session from its JSONL trail (--resume) (#81)
- feat(roles): per-role home directory + layered env>config identity resolution (#80) (#83)
- feat(session): per-role session recording into roles/<name>/sessions/ (#82) (#85)
- feat(cli): add global help and version flags (#104)
- feat(task): add service-owned asynchronous jobs for mailbox callbacks (#121)
- feat(release): automate feature-count versioning (#148)

### Fixes
- fix(participant): resolve Windows agent cmd shims (#105)
- fix: make baton a pure backend-agnostic transport (#115)
- fix: allow role-less external serve without home (#124)
- fix: record participant failures in role sessions (#126)
- fix: correlate session outcomes in shared trails (#127)
- fix: terminate process groups without signal broadcast
- fix: reconcile tasks after service restart (#138)
- fix: resolve task paths from submitting client (#135) (#140)
- fix: fail task start after service loss (#141)
- fix: preserve timeout after service restart (#142)

### Docs
- docs(readme): record provider-config decision (inlined-by-reference stays) (#87)
- docs: add CHANGELOG.md with Unreleased + v0.1.0 baseline (#92)
- docs: add docs/ hub + architecture/onboarding overview (#88) (#94)
- docs: extract wire-protocol reference into docs/protocol.md (#89) (#95)
- docs: clarify caller-owned MCP configuration (#128)

### Other Changes
- chore: add LICENSE + Cargo.toml license metadata (#91) (#93)
- ci: add msrv job pinned to rustc 1.89.0 (#97)
- ci: run the `ci` job on macOS and Windows too
- test: serialize converse-ring registry fixtures (#106)
- test: drain mock HTTP request bodies (#107)
- feat/issue 109 host owned service supervisor (#118)
- test: cover external agent argument forwarding (#129)
- fix service start relative session paths (#130)
- fix service teardown admission race (#131)
- fix/issue 123 task owner admission (#133)
- Expose task command and log paths in status (#134)
- test: make task timeout coverage deterministic (#144)
- feat/issue 111 macos launchd (#146)

## v0.1.0 (2026-07-18)

### Docs
- docs(readme): add pinnable binary Install section (v0.1.0 tag) (#75)
