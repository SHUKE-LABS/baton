//! End-to-end integration tests for the first-reply path.
//!
//! These exercise `ClaudeClient::from_config` against a real `UreqHttpClient`
//! speaking to an in-process mock HTTP server. The mock server is a plain
//! `std::net::TcpListener` bound to `127.0.0.1:0` (kernel-assigned port) and
//! handles a single request/response cycle per test — enough to cover the
//! transport boundary without pulling in a third-party HTTP mock crate.
//!
//! The unit tests in `src/transport/claude.rs` already cover the request
//! building and status mapping via a fake `HttpClient`; these tests add
//! confidence that the same logic survives a real `ureq` round-trip.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(feature = "local")]
use std::io::{Read, Write};
#[cfg(feature = "local")]
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, ExitStatus, Output};
use std::process::{Command, Stdio};
// Every `thread` user is either a Unix process-parentage test or a local-mode
// fake, so a Windows default-feature build has no use for the import.
#[cfg(any(unix, feature = "local"))]
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(feature = "local")]
use baton::config::{BatonConfig, Credential, DEFAULT_MAX_TOKENS};
#[cfg(feature = "local")]
use baton::error::BatonError;
use baton::message::{MessageEnvelope, MessageKind};
#[cfg(feature = "local")]
use baton::model::Prompt;
#[cfg(feature = "local")]
use baton::transport::Transport;
#[cfg(feature = "local")]
use baton::transport::claude::ANTHROPIC_VERSION;

/// The response body returned by a successful Claude Messages request.
#[cfg(feature = "local")]
const SUCCESS_BODY: &str = r#"{
    "id": "msg_int_1",
    "type": "message",
    "role": "assistant",
    "content": [{"type": "text", "text": "hello from the mock server"}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 9, "output_tokens": 3}
}"#;

#[cfg(unix)]
const INTEGRATION_TEST_DEADLINE_SCALE_ENV: &str = "BATON_INTEGRATION_TEST_DEADLINE_SCALE";
const INTEGRATION_TEST_DEADLINE_BASE_SECS: u64 = 5;
const INTEGRATION_TEST_DEADLINE_DEFAULT_SCALE: u64 = 1;
const INTEGRATION_TEST_DEADLINE_MAX_SCALE: u64 = 60;

/// Returns a deadline using a five-second base multiplied by the optional
/// `BATON_INTEGRATION_TEST_DEADLINE_SCALE` integer. Values from 1 through 60
/// are accepted; unset, malformed, non-positive, and out-of-range values all
/// fall back to 1.
#[cfg(unix)]
fn integration_test_deadline() -> std::time::Instant {
    let raw_scale = std::env::var(INTEGRATION_TEST_DEADLINE_SCALE_ENV).ok();
    std::time::Instant::now() + integration_test_deadline_duration(raw_scale.as_deref())
}

fn integration_test_deadline_duration(raw_scale: Option<&str>) -> Duration {
    Duration::from_secs(
        INTEGRATION_TEST_DEADLINE_BASE_SECS * integration_test_deadline_scale(raw_scale),
    )
}

fn integration_test_deadline_scale(raw_scale: Option<&str>) -> u64 {
    raw_scale
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|scale| {
            (INTEGRATION_TEST_DEADLINE_DEFAULT_SCALE..=INTEGRATION_TEST_DEADLINE_MAX_SCALE)
                .contains(scale)
        })
        .unwrap_or(INTEGRATION_TEST_DEADLINE_DEFAULT_SCALE)
}

#[cfg(target_os = "linux")]
fn copy_executable_in_child(source: &Path, destination: &Path) {
    let output = Command::new("cp")
        .args([source.as_os_str(), destination.as_os_str()])
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "copy executable from {} to {}: failed to run cp: {error}",
                source.display(),
                destination.display()
            )
        });
    assert!(
        output.status.success(),
        "copy executable from {} to {} exited with {:?}; stderr: {}",
        source.display(),
        destination.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn integration_test_deadline_scale_uses_documented_base_and_domain() {
    assert_eq!(
        integration_test_deadline_duration(None),
        Duration::from_secs(5)
    );
    assert_eq!(
        integration_test_deadline_duration(Some("3")),
        Duration::from_secs(15)
    );

    for invalid in [
        "",
        "0",
        "-1",
        "0.5",
        "61",
        "NaN",
        "inf",
        "18446744073709551616",
    ] {
        assert_eq!(
            integration_test_deadline_scale(Some(invalid)),
            1,
            "invalid scale should use the default: {invalid:?}"
        );
    }
}

/// Reads a complete HTTP request before the mock writes a response. Closing a
/// socket with unread request body bytes can cause Windows to reset the
/// connection instead of delivering that response.
#[cfg(feature = "local")]
fn drain_request(stream: &mut TcpStream) -> Vec<u8> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];

    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return request,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }

    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("request headers were read")
        + 4;
    let content_length = std::str::from_utf8(&request[..header_end])
        .ok()
        .and_then(|headers| {
            headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
        });

    let Some(content_length) = content_length else {
        return request;
    };
    let body_end = header_end + content_length;
    while request.len() < body_end {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    request
}

#[test]
fn global_help_and_version_flags_succeed_without_configuration() {
    for (flag, expected) in [
        ("--help", "Global options:"),
        ("-h", "Global options:"),
        ("--version", env!("CARGO_PKG_VERSION")),
        ("-V", env!("CARGO_PKG_VERSION")),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_baton"))
            .arg(flag)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .output()
            .expect("run baton global flag");
        assert!(
            out.status.success(),
            "{flag} should succeed; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty(), "{flag} stderr must be empty");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(expected), "{flag} stdout: {stdout}");
    }
}

#[test]
fn bare_invocation_prints_help_and_succeeds() {
    let bare = Command::new(env!("CARGO_BIN_EXE_baton"))
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .output()
        .expect("run bare baton");
    assert!(
        bare.status.success(),
        "bare invocation should succeed; stderr: {}",
        String::from_utf8_lossy(&bare.stderr)
    );
    assert!(
        bare.stderr.is_empty(),
        "bare invocation stderr must be empty"
    );

    let help = Command::new(env!("CARGO_BIN_EXE_baton"))
        .arg("--help")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .output()
        .expect("run baton --help");
    assert_eq!(
        bare.stdout, help.stdout,
        "bare invocation must match --help"
    );
}

#[test]
fn usage_errors_are_terse_with_a_help_pointer() {
    for args in [vec!["badcmd"], vec!["ask", "-p"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(&args)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .output()
            .expect("run baton with bad args");
        assert!(!out.status.success(), "{args:?} should fail");
        assert!(out.stdout.is_empty(), "{args:?} stdout must be empty");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("run 'baton --help' for usage."),
            "{args:?} stderr should point to --help: {stderr}"
        );
        assert!(
            !stderr.contains("Global options:"),
            "{args:?} stderr must not dump the full help: {stderr}"
        );
        assert!(
            !stderr.contains("Send a single prompt"),
            "{args:?} stderr must not include the grouped command reference: {stderr}"
        );
    }
}

/// A single-shot mock HTTP server bound to a kernel-assigned port on
/// `127.0.0.1`. The first request receives `status` + `body` and the
/// connection is closed. `hold_open` controls whether the connection is
/// accepted but never written to — used by the timeout test to make ureq
/// block on read until its own global timeout fires.
#[cfg(feature = "local")]
struct MockServer {
    base_url: String,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(feature = "local")]
impl MockServer {
    fn spawn(status: u16, body: &'static str) -> Self {
        Self::spawn_with(status, body, false)
    }

    /// Spawn a server that accepts the connection and never writes a
    /// response, so the client must rely on its own timeout.
    #[cfg(feature = "local")]
    fn spawn_silent() -> Self {
        Self::spawn_with(0, "", true)
    }

    /// Spawn a server that answers every incoming connection with the same
    /// `status` + `body`, looping until the process exits. A `baton session`
    /// run opens one connection per turn (the response sets `connection:
    /// close`), so a multi-turn session needs a server that serves more than
    /// once.
    fn spawn_repeating(status: u16, body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("read local_addr");
        let base_url = format!("http://{addr}");

        let handle = thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { break };
                // Drain the request before replying. One request/response per
                // connection.
                let _ = drain_request(&mut stream);

                let response = format!(
                    "HTTP/1.1 {status} {}\r\n\
                     content-type: application/json\r\n\
                     content-length: {}\r\n\
                     connection: close\r\n\
                     \r\n\
                     {body}",
                    status_text(status),
                    body.len(),
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            base_url,
            handle: Some(handle),
        }
    }

    fn spawn_with(status: u16, body: &'static str, hold_open: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("read local_addr");
        let base_url = format!("http://{addr}");

        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                if hold_open {
                    // Drain the request so the client's `send` finishes
                    // writing, then sleep past any reasonable timeout to
                    // keep the connection open. The client must time out on
                    // its own — we never write a response.
                    let _ = drain_request(&mut stream);
                    thread::sleep(Duration::from_secs(30));
                    return;
                }

                // Drain the request. We don't care about its contents for the
                // status-mapping tests, but we must read it so the client's
                // `send` returns; otherwise the OS buffer fills and the
                // server-side write blocks.
                let _ = drain_request(&mut stream);

                let response = format!(
                    "HTTP/1.1 {status} {}\r\n\
                     content-type: application/json\r\n\
                     content-length: {}\r\n\
                     connection: close\r\n\
                     \r\n\
                     {body}",
                    status_text(status),
                    body.len(),
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            base_url,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }
}

#[cfg(feature = "local")]
impl Drop for MockServer {
    fn drop(&mut self) {
        // Take the handle so its lifetime is bounded by the test, but we
        // don't block on `join` here — the spawned thread is fine to be
        // torn down when the test process exits.
        let _ = self.handle.take();
    }
}

/// Maps a status code to the standard reason phrase used by the mock
/// response. We only need a handful, so a match keeps the surface small.
#[cfg(feature = "local")]
fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

#[cfg(feature = "local")]
fn config_for(base_url: &str, timeout_secs: u64) -> BatonConfig {
    config_for_credential(
        base_url,
        timeout_secs,
        Credential::ApiKey("test-key".to_string()),
    )
}

#[cfg(feature = "local")]
fn config_for_credential(base_url: &str, timeout_secs: u64, credential: Credential) -> BatonConfig {
    BatonConfig {
        credential,
        base_url: base_url.to_string(),
        model: "claude-test-model".to_string(),
        timeout: Duration::from_secs(timeout_secs),
        max_tokens: DEFAULT_MAX_TOKENS,
        system_prompt: None,
    }
}

#[cfg(feature = "local")]
#[test]
fn happy_path_round_trip() {
    let server = MockServer::spawn(200, SUCCESS_BODY);
    let client =
        baton::transport::claude::ClaudeClient::from_config(config_for(server.base_url(), 5));

    let reply = client
        .send(&Prompt::new("hi"))
        .expect("happy path should succeed");
    assert_eq!(reply.text, "hello from the mock server");
}

#[cfg(feature = "local")]
#[test]
fn auth_failure_maps_to_auth_error() {
    let body =
        r#"{"type":"error","error":{"type":"authentication_error","message":"bad api key"}}"#;
    let server = MockServer::spawn(401, body);
    let client =
        baton::transport::claude::ClaudeClient::from_config(config_for(server.base_url(), 5));

    match client.send(&Prompt::new("hi")).unwrap_err() {
        BatonError::Auth(msg) => assert_eq!(msg, "bad api key"),
        other => panic!("expected Auth, got {other:?}"),
    }
}

#[cfg(feature = "local")]
#[test]
fn rate_limit_maps_to_rate_limited() {
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
    let server = MockServer::spawn(429, body);
    let client =
        baton::transport::claude::ClaudeClient::from_config(config_for(server.base_url(), 5));

    match client.send(&Prompt::new("hi")).unwrap_err() {
        BatonError::RateLimited(msg) => assert_eq!(msg, "slow down"),
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[cfg(feature = "local")]
#[test]
fn malformed_response_maps_to_decode_error() {
    // 200 OK, but the body is not the JSON shape we expect. The client
    // should surface this as `Decode` rather than a silent empty reply.
    let server = MockServer::spawn(200, "<<<not json at all>>>");
    let client =
        baton::transport::claude::ClaudeClient::from_config(config_for(server.base_url(), 5));

    assert!(matches!(
        client.send(&Prompt::new("hi")).unwrap_err(),
        BatonError::Decode(_)
    ));
}

#[cfg(feature = "local")]
#[test]
fn timeout_maps_to_transport_error() {
    // Server accepts the connection and never writes a response — ureq's
    // global timeout should fire and the call should surface as
    // `Transport`, not `Decode` (which would mean the server returned an
    // empty 200 and we tried to parse it as JSON).
    let server = MockServer::spawn_silent();
    let client =
        baton::transport::claude::ClaudeClient::from_config(config_for(server.base_url(), 1));

    match client.send(&Prompt::new("hi")).unwrap_err() {
        BatonError::Transport(msg) => {
            // We don't pin the exact ureq phrasing, but the variant should
            // be `Transport` and the message should be non-empty.
            assert!(
                !msg.is_empty(),
                "transport message should describe the failure"
            );
        }
        other => panic!("expected Transport, got {other:?}"),
    }
}

/// Sanity check that the wire-level request carries the headers we expect.
/// The body bytes are already covered by the unit tests'
/// `request_uses_configured_endpoint_model_key_and_version` (which captures
/// the serialized body via the fake `HttpClient`); this integration test
/// adds confidence that the same headers survive a real `ureq` round-trip.
#[cfg(feature = "local")]
#[test]
fn request_carries_expected_headers() {
    use std::sync::{Arc, Mutex};

    let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured_for_thread = Arc::clone(&captured);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base_url = format!("http://{addr}");

    let _server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let buf = drain_request(&mut stream);
            *captured_for_thread.lock().unwrap() = Some(String::from_utf8_lossy(&buf).into_owned());

            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 content-type: application/json\r\n\
                 content-length: {}\r\n\
                 connection: close\r\n\
                 \r\n\
                 {SUCCESS_BODY}",
                SUCCESS_BODY.len(),
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    let client = baton::transport::claude::ClaudeClient::from_config(config_for(&base_url, 5));
    let _ = client.send(&Prompt::new("verify me"));

    let request = captured
        .lock()
        .unwrap()
        .clone()
        .expect("server should have captured the request");
    let lower = request.to_lowercase();
    assert!(
        lower.contains("post /v1/messages"),
        "request path: {request}"
    );
    assert!(
        lower.contains("x-api-key: test-key"),
        "api key header: {request}"
    );
    assert!(
        lower.contains(&format!(
            "anthropic-version: {}",
            ANTHROPIC_VERSION.to_lowercase()
        )),
        "anthropic version header: {request}"
    );
    assert!(lower.contains("content-type: application/json"));
}

/// Companion to `request_carries_expected_headers`: an OAuth-credentialed
/// client must emit `Authorization: Bearer <token>` on the wire, and must
/// not emit an `x-api-key` header. The captured raw request gives us the
/// same view of the wire the server actually saw.
#[cfg(feature = "local")]
#[test]
fn request_carries_bearer_auth_header_for_oauth_credential() {
    use std::sync::{Arc, Mutex};

    let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured_for_thread = Arc::clone(&captured);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base_url = format!("http://{addr}");

    let _server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let buf = drain_request(&mut stream);
            *captured_for_thread.lock().unwrap() = Some(String::from_utf8_lossy(&buf).into_owned());

            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 content-type: application/json\r\n\
                 content-length: {}\r\n\
                 connection: close\r\n\
                 \r\n\
                 {SUCCESS_BODY}",
                SUCCESS_BODY.len(),
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    let client = baton::transport::claude::ClaudeClient::from_config(config_for_credential(
        &base_url,
        5,
        Credential::OAuth("oauth-test-token".to_string()),
    ));
    let _ = client.send(&Prompt::new("verify me"));

    let request = captured
        .lock()
        .unwrap()
        .clone()
        .expect("server should have captured the request");
    let lower = request.to_lowercase();
    assert!(
        lower.contains("authorization: bearer oauth-test-token"),
        "bearer header missing: {request}"
    );
    assert!(
        !lower
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("x-api-key")),
        "OAuth credential must not emit an x-api-key header: {request}"
    );
    // The other pinned headers still ride along.
    assert!(lower.contains(&format!(
        "anthropic-version: {}",
        ANTHROPIC_VERSION.to_lowercase()
    )));
    assert!(lower.contains("content-type: application/json"));
}

// ---------------------------------------------------------------------------
// `BATON_EVENT_LOG` end-to-end file I/O.
//
// The unit tests in `src/cli.rs` / `src/events.rs` stub the `EventSink` trait,
// so they never exercise `open_event_sink()` reading the env var, the
// `.create(true).append(true)` open, or the two-line emission landing in a real
// file. The library `send()` path used by the tests above emits no events at
// all — the sink wiring lives only in the private `execute_ask`/`open_event_sink`
// of `src/cli.rs`. The honest way to cover the documented end-to-end behaviour
// (and the path the README shows) is to run the compiled binary as a
// subprocess, pointed at the same in-process mock server, with `BATON_EVENT_LOG`
// set — then parse the resulting JSONL. `serde_json` is already a crate
// dependency, so no new dependency is pulled in.
// ---------------------------------------------------------------------------

/// A unique temp directory plus the `events.jsonl` path inside it. The
/// directory is removed on drop so a panicking assertion still cleans up. Keyed
/// by pid + a per-test tag so concurrently-running tests never collide.
struct TempEventLog {
    dir: PathBuf,
    file: PathBuf,
}

impl TempEventLog {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("baton-evt-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp event-log dir");
        let file = dir.join("events.jsonl");
        Self { dir, file }
    }
}

impl Drop for TempEventLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs the real `baton ask -p <prompt>` binary against `base_url`, returning
/// the captured process output.
///
/// The environment is set explicitly (and the OAuth credential vars removed) so
/// a developer's real shell environment cannot leak into the run. `event_log`
/// controls whether `BATON_EVENT_LOG` is set at all — `None` exercises the
/// recording-disabled path.
#[cfg(feature = "local")]
fn run_baton_ask(base_url: &str, prompt: &str, event_log: Option<&Path>) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
    cmd.arg("ask").arg("-p").arg(prompt);
    cmd.env("ANTHROPIC_API_KEY", "test-key");
    cmd.env("ANTHROPIC_BASE_URL", base_url);
    cmd.env("BATON_MODEL", "claude-test-model");
    cmd.env("BATON_TIMEOUT_SECS", "5");
    // Keep credential resolution deterministic regardless of the host env.
    cmd.env_remove("ANTHROPIC_AUTH_TOKEN");
    cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    match event_log {
        Some(path) => {
            cmd.env("BATON_EVENT_LOG", path);
        }
        None => {
            cmd.env_remove("BATON_EVENT_LOG");
        }
    }
    cmd.output().expect("run baton binary")
}

/// Reads a JSONL event file into one parsed `Value` per non-blank line.
#[cfg(feature = "local")]
fn read_jsonl(path: &Path) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(path).expect("read event log");
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each event line is valid JSON"))
        .collect()
}

#[cfg(feature = "local")]
#[test]
fn event_log_records_request_then_response_ok_to_file() {
    let server = MockServer::spawn(200, SUCCESS_BODY);
    let temp = TempEventLog::new("ok");

    let out = run_baton_ask(server.base_url(), "hello", Some(&temp.file));
    assert!(
        out.status.success(),
        "ask should succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // stdout stays "assistant text and nothing else".
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "hello from the mock server"
    );

    let lines = read_jsonl(&temp.file);
    assert_eq!(
        lines.len(),
        2,
        "exactly request + response_ok, got {lines:?}"
    );

    let request = &lines[0];
    assert_eq!(request["event"], "request");
    assert_eq!(request["schema"], "baton.exchange/v1");
    assert_eq!(request["model"], "claude-test-model");
    assert_eq!(request["base_url"], server.base_url());
    assert_eq!(request["prompt"], "hello");

    let response = &lines[1];
    assert_eq!(response["event"], "response_ok");
    assert_eq!(response["schema"], "baton.exchange/v1");
    assert_eq!(response["reply"], "hello from the mock server");
    // The timing field is present but its value is non-deterministic.
    assert!(
        response["duration_ms"].is_u64(),
        "response_ok carries a numeric duration_ms"
    );
    // The provider's token usage is recorded end-to-end.
    assert_eq!(response["input_tokens"], 9);
    assert_eq!(response["output_tokens"], 3);
    assert!(
        response.get("session_id").is_none() && response.get("turn_index").is_none(),
        "ask outcomes remain sessionless: {response:?}"
    );
}

#[cfg(feature = "local")]
#[test]
fn event_log_records_response_error_with_kind_auth_on_401() {
    let body =
        r#"{"type":"error","error":{"type":"authentication_error","message":"bad api key"}}"#;
    let server = MockServer::spawn(401, body);
    let temp = TempEventLog::new("err");

    let out = run_baton_ask(server.base_url(), "hello", Some(&temp.file));
    assert!(
        !out.status.success(),
        "an auth failure should exit non-zero"
    );

    // The error outcome is recorded even though the command failed.
    let lines = read_jsonl(&temp.file);
    assert_eq!(
        lines.len(),
        2,
        "request + response_error even on failure, got {lines:?}"
    );
    assert_eq!(lines[0]["event"], "request");

    let error = &lines[1];
    assert_eq!(error["event"], "response_error");
    assert_eq!(error["schema"], "baton.exchange/v1");
    assert_eq!(
        error["kind"], "auth",
        "401 maps to the documented `auth` kind"
    );
    assert!(
        error["message"]
            .as_str()
            .expect("message is a string")
            .contains("bad api key"),
        "the provider message is preserved: {error:?}"
    );
}

#[cfg(feature = "local")]
#[test]
fn no_event_file_created_when_env_unset() {
    let server = MockServer::spawn(200, SUCCESS_BODY);
    // The directory exists; the file path inside it must remain absent because
    // BATON_EVENT_LOG is never set for this run.
    let temp = TempEventLog::new("disabled");

    let out = run_baton_ask(server.base_url(), "hello", None);
    assert!(
        out.status.success(),
        "ask should succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !temp.file.exists(),
        "no event file should be created when BATON_EVENT_LOG is unset"
    );
}

#[cfg(feature = "local")]
#[test]
fn successive_runs_append_to_event_file() {
    let temp = TempEventLog::new("append");

    // Two independent runs to the same log path. Each run gets its own
    // single-shot mock server (the mock handles one request per spawn).
    for _ in 0..2 {
        let server = MockServer::spawn(200, SUCCESS_BODY);
        let out = run_baton_ask(server.base_url(), "hello", Some(&temp.file));
        assert!(
            out.status.success(),
            "ask should succeed; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Append (not truncate): two runs accumulate two lines each. A regression
    // to `.write(true)` in `open_event_sink()` would leave only the last run's
    // two lines.
    let lines = read_jsonl(&temp.file);
    assert_eq!(
        lines.len(),
        4,
        "successive runs accumulate one trail, got {lines:?}"
    );
    assert_eq!(lines[0]["event"], "request");
    assert_eq!(lines[1]["event"], "response_ok");
    assert_eq!(lines[2]["event"], "request");
    assert_eq!(lines[3]["event"], "response_ok");
}

// ---------------------------------------------------------------------------
// `baton session` end-to-end.
//
// The unit tests in `src/cli.rs` drive `execute_session` with in-memory buffers
// and a fake transport. This subprocess test adds confidence that the compiled
// binary parses the `session` command, reads turns from stdin until EOF, sends
// each turn over a real `ureq` round-trip, and records a `request` +
// `response_ok` pair per turn to `BATON_EVENT_LOG`.
// ---------------------------------------------------------------------------

/// Runs the real `baton session` binary against `base_url`, piping `input` to
/// its stdin (closed after writing, which the REPL sees as EOF). Mirrors the
/// deterministic environment of [`run_baton_ask`].
#[cfg(feature = "local")]
fn run_baton_session(
    base_url: &str,
    input: &str,
    event_log: Option<&Path>,
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
    cmd.arg("session");
    cmd.env("ANTHROPIC_API_KEY", "test-key");
    cmd.env("ANTHROPIC_BASE_URL", base_url);
    cmd.env("BATON_MODEL", "claude-test-model");
    cmd.env("BATON_TIMEOUT_SECS", "5");
    cmd.env_remove("ANTHROPIC_AUTH_TOKEN");
    cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    match event_log {
        Some(path) => {
            cmd.env("BATON_EVENT_LOG", path);
        }
        None => {
            cmd.env_remove("BATON_EVENT_LOG");
        }
    }
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn baton session");
    child
        .stdin
        .take()
        .expect("session stdin is piped")
        .write_all(input.as_bytes())
        .expect("write session input");
    // Dropping the taken stdin (end of the statement above) closes the pipe,
    // so the REPL reads EOF and exits.
    child.wait_with_output().expect("wait for baton session")
}

#[cfg(feature = "local")]
#[test]
fn session_runs_multi_turn_and_records_a_pair_per_turn() {
    let server = MockServer::spawn_repeating(200, SUCCESS_BODY);
    let temp = TempEventLog::new("session");

    let out = run_baton_session(
        server.base_url(),
        "first turn\nsecond turn\n",
        Some(&temp.file),
    );
    assert!(
        out.status.success(),
        "session should exit 0 on EOF; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The assistant reply is printed once per turn.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let reply_count = stdout.matches("hello from the mock server").count();
    assert_eq!(
        reply_count, 2,
        "one reply printed per turn; stdout: {stdout}"
    );

    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "baton session — type a message and press enter; Ctrl-D or /exit to quit\n",
        "fresh sessions announce the REPL on stderr"
    );

    // The session is self-delimiting: a session_start marker, then two turns ×
    // (request + response_ok), then a session_end marker reporting the turn count.
    let lines = read_jsonl(&temp.file);
    assert_eq!(
        lines.len(),
        6,
        "session_start + two turns × (request + response_ok) + session_end, got {lines:?}"
    );
    assert_eq!(lines[0]["event"], "session_start");
    let session_id = lines[0]["session_id"]
        .as_str()
        .expect("session_start carries a session_id")
        .to_string();

    assert_eq!(lines[1]["event"], "request");
    assert_eq!(lines[1]["prompt"], "first turn");
    assert_eq!(lines[1]["session_id"], session_id);
    assert_eq!(lines[1]["turn_index"], 0);
    assert_eq!(lines[2]["event"], "response_ok");
    assert_eq!(lines[2]["session_id"], session_id);
    assert_eq!(lines[2]["turn_index"], 0);

    assert_eq!(lines[3]["event"], "request");
    assert_eq!(lines[3]["prompt"], "second turn");
    assert_eq!(lines[3]["session_id"], session_id);
    assert_eq!(lines[3]["turn_index"], 1);
    assert_eq!(lines[4]["event"], "response_ok");
    assert_eq!(lines[4]["session_id"], session_id);
    assert_eq!(lines[4]["turn_index"], 1);

    assert_eq!(lines[5]["event"], "session_end");
    assert_eq!(lines[5]["session_id"], session_id);
    assert_eq!(lines[5]["turns"], 2);

    // Every turn's request carries the one session_id stamped by session_start —
    // the key that partitions a shared trail back into whole sessions.
    let turn_ids: Vec<&str> = lines
        .iter()
        .filter(|l| l["event"] == "request")
        .map(|l| l["session_id"].as_str().expect("session turn carries id"))
        .collect();
    assert_eq!(turn_ids, vec![session_id.as_str(), session_id.as_str()]);
}

// ---------------------------------------------------------------------------
// `baton log show` / `baton log replay` end-to-end.
//
// The unit tests in `src/log.rs` / `src/cli.rs` cover `parse_jsonl`, exchange
// selection, and rendering with in-memory buffers. These subprocess tests add
// confidence that the compiled binary reads a real JSONL file from `--file`,
// renders it, and — for replay — re-sends the recorded exchange over a real
// `ureq` round-trip and appends a fresh exchange to `BATON_EVENT_LOG`.
// ---------------------------------------------------------------------------

/// Runs `baton log <args...>` with the deterministic credential environment.
/// `event_log` controls `BATON_EVENT_LOG` (the replay sink); the source log is
/// passed via `--file` in `args`.
fn run_baton_log(args: &[&str], event_log: Option<&Path>) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
    cmd.arg("log").args(args);
    cmd.env("ANTHROPIC_API_KEY", "test-key");
    cmd.env("BATON_MODEL", "claude-test-model");
    cmd.env("BATON_TIMEOUT_SECS", "5");
    cmd.env_remove("ANTHROPIC_AUTH_TOKEN");
    cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    match event_log {
        Some(path) => {
            cmd.env("BATON_EVENT_LOG", path);
        }
        None => {
            cmd.env_remove("BATON_EVENT_LOG");
        }
    }
    cmd.output().expect("run baton log")
}

#[test]
fn log_show_renders_recorded_exchanges_from_file() {
    let temp = TempEventLog::new("show");
    let trail = concat!(
        r#"{"event":"request","schema":"baton.exchange/v1","ts_ms":1700000000000,"model":"claude-sonnet-4-6","base_url":"https://api.anthropic.com","prompt":"who won the 1998 world cup?"}"#,
        "\n",
        r#"{"event":"response_ok","schema":"baton.exchange/v1","ts_ms":1700000000420,"duration_ms":418,"reply":"France."}"#,
        "\n",
    );
    std::fs::write(&temp.file, trail).expect("write trail");

    let out = run_baton_log(&["show", "--file", temp.file.to_str().unwrap()], None);
    assert!(
        out.status.success(),
        "show should succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("2023-11-14T22:13:20Z"),
        "timestamp: {stdout}"
    );
    assert!(stdout.contains("claude-sonnet-4-6"), "model: {stdout}");
    assert!(
        stdout.contains("who won the 1998 world cup?"),
        "prompt: {stdout}"
    );
    assert!(stdout.contains("France."), "reply: {stdout}");
}

#[test]
fn log_show_without_source_is_usage_error() {
    // No --file and no BATON_EVENT_LOG ⇒ nothing to read ⇒ non-zero exit.
    let out = run_baton_log(&["show"], None);
    assert!(!out.status.success(), "missing source should exit non-zero");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("BATON_EVENT_LOG") || stderr.contains("--file"),
        "stderr should name the missing source: {stderr}"
    );
}

#[cfg(feature = "local")]
#[test]
fn log_replay_resends_last_exchange_and_appends_fresh_events() {
    let server = MockServer::spawn(200, SUCCESS_BODY);
    let source = TempEventLog::new("replay-src");
    let sink = TempEventLog::new("replay-sink");

    // The recorded request points at the mock server, so replay re-sends there.
    let trail = format!(
        concat!(
            r#"{{"event":"request","schema":"baton.exchange/v1","ts_ms":1700000000000,"model":"claude-test-model","base_url":"{base}","prompt":"replay me"}}"#,
            "\n",
            r#"{{"event":"response_ok","schema":"baton.exchange/v1","ts_ms":1700000000420,"duration_ms":418,"reply":"old reply"}}"#,
            "\n",
        ),
        base = server.base_url(),
    );
    std::fs::write(&source.file, trail).expect("write source trail");

    let out = run_baton_log(
        &["replay", "--file", source.file.to_str().unwrap()],
        Some(&sink.file),
    );
    assert!(
        out.status.success(),
        "replay should succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // stdout is the fresh reply and nothing else — same contract as `ask`.
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "hello from the mock server"
    );

    // A fresh request/response_ok pair is appended to BATON_EVENT_LOG, carrying
    // the replayed prompt.
    let lines = read_jsonl(&sink.file);
    assert_eq!(
        lines.len(),
        2,
        "replay appends one fresh exchange: {lines:?}"
    );
    assert_eq!(lines[0]["event"], "request");
    assert_eq!(lines[0]["prompt"], "replay me");
    assert_eq!(lines[1]["event"], "response_ok");
    assert_eq!(lines[1]["reply"], "hello from the mock server");
}

#[cfg(feature = "local")]
#[test]
fn log_replay_out_of_range_index_is_error() {
    let source = TempEventLog::new("replay-range");
    let trail = concat!(
        r#"{"event":"request","ts_ms":1,"model":"claude-test-model","base_url":"https://api.anthropic.com","prompt":"only"}"#,
        "\n",
        r#"{"event":"response_ok","ts_ms":2,"duration_ms":1,"reply":"r"}"#,
        "\n",
    );
    std::fs::write(&source.file, trail).expect("write trail");

    let out = run_baton_log(
        &[
            "replay",
            "--index",
            "5",
            "--file",
            source.file.to_str().unwrap(),
        ],
        None,
    );
    assert!(
        !out.status.success(),
        "out-of-range index should exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1..=1"),
        "stderr names the valid range: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// `baton exchange` end-to-end.
//
// The unit tests in `src/cli.rs` drive `execute_exchange` with a fake transport
// and in-memory buffers. These subprocess tests add confidence that the
// compiled binary parses the `exchange` command, reads one `baton.message/v1`
// request envelope from stdin, runs a real `ureq` round-trip, and writes one
// response envelope to stdout — including the delivered-error exit-0 contract.
// ---------------------------------------------------------------------------

/// Runs the real `baton exchange` binary against `base_url`, piping `request`
/// (a JSON envelope) to its stdin. Mirrors the deterministic environment of
/// [`run_baton_ask`].
#[cfg(feature = "local")]
fn run_baton_exchange(base_url: &str, request: &str) -> std::process::Output {
    run_baton_exchange_args(base_url, request, &[])
}

/// [`run_baton_exchange`] with extra CLI arguments, so a variant can pass
/// global flags such as `--pretty`.
#[cfg(feature = "local")]
fn run_baton_exchange_args(
    base_url: &str,
    request: &str,
    extra_args: &[&str],
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
    cmd.arg("exchange");
    cmd.args(extra_args);
    cmd.env("ANTHROPIC_API_KEY", "test-key");
    cmd.env("ANTHROPIC_BASE_URL", base_url);
    cmd.env("BATON_MODEL", "claude-test-model");
    cmd.env("BATON_TIMEOUT_SECS", "5");
    cmd.env_remove("ANTHROPIC_AUTH_TOKEN");
    cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    cmd.env_remove("BATON_EVENT_LOG");
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn baton exchange");
    child
        .stdin
        .take()
        .expect("exchange stdin is piped")
        .write_all(request.as_bytes())
        .expect("write exchange request");
    child.wait_with_output().expect("wait for baton exchange")
}

/// A well-formed `request` envelope, addressed a→b, on conversation `conv-1`.
#[cfg(feature = "local")]
const REQUEST_ENVELOPE: &str = r#"{
    "schema": "baton.message/v1",
    "message_id": "m-1",
    "conversation_id": "conv-1",
    "from": "agent-a",
    "to": "agent-b",
    "in_reply_to": null,
    "kind": "request",
    "body": "hi",
    "ts_ms": 1700000000000,
    "exchange": null
}"#;

#[cfg(feature = "local")]
#[test]
fn exchange_round_trips_a_response_envelope() {
    let server = MockServer::spawn(200, SUCCESS_BODY);
    let out = run_baton_exchange(server.base_url(), REQUEST_ENVELOPE);

    assert!(
        out.status.success(),
        "a successful exchange should exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1, "exactly one envelope: {stdout}");

    let resp: serde_json::Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(resp["schema"], "baton.message/v1");
    assert_eq!(resp["kind"], "response");
    assert_eq!(resp["conversation_id"], "conv-1");
    assert_eq!(resp["in_reply_to"], "m-1");
    // Addressing swaps.
    assert_eq!(resp["from"], "agent-b");
    assert_eq!(resp["to"], "agent-a");
    assert_eq!(resp["body"], "hello from the mock server");
    // Fresh message id, distinct from the request.
    assert_ne!(resp["message_id"], "m-1");
    // The provider call is wrapped in-band, carrying #37 token usage.
    assert_eq!(resp["exchange"]["schema"], "baton.exchange/v1");
    assert_eq!(
        resp["exchange"]["exchange"]["outcome"]["event"],
        "response_ok"
    );
    assert_eq!(resp["exchange"]["exchange"]["outcome"]["input_tokens"], 9);
    assert_eq!(resp["exchange"]["exchange"]["outcome"]["output_tokens"], 3);
}

#[cfg(feature = "local")]
#[test]
fn exchange_delivers_provider_error_as_envelope_and_exits_zero() {
    let body =
        r#"{"type":"error","error":{"type":"authentication_error","message":"bad api key"}}"#;
    let server = MockServer::spawn(401, body);
    let out = run_baton_exchange(server.base_url(), REQUEST_ENVELOPE);

    // Delivered-error contract: a provider failure is a *delivered response*,
    // so the process still exits 0 with the error envelope on stdout.
    assert!(
        out.status.success(),
        "a delivered provider error still exits 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let resp: serde_json::Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(resp["kind"], "error");
    assert_eq!(resp["in_reply_to"], "m-1");
    assert_eq!(
        resp["exchange"]["exchange"]["outcome"]["event"],
        "response_error"
    );
    assert_eq!(resp["exchange"]["exchange"]["outcome"]["kind"], "auth");
}

#[cfg(feature = "local")]
#[test]
fn exchange_malformed_request_exits_non_zero_with_empty_stdout() {
    // No provider call is made, so no server is needed. A malformed request
    // envelope is a usage error: non-zero exit, a stderr diagnostic, and
    // *nothing* on stdout (the response is emitted only after a completed
    // exchange).
    let out = run_baton_exchange("http://127.0.0.1:1", "this is not an envelope");

    assert!(
        !out.status.success(),
        "a malformed request must exit non-zero"
    );
    assert!(
        out.stdout.is_empty(),
        "malformed request writes nothing to stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("request envelope"),
        "stderr diagnoses the malformed request: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// `SubprocessParticipant` driving the real compiled `baton exchange` binary.
//
// The unit tests in `src/participant.rs` drive the impl against `sh -c` stubs.
// This test adds confidence that the real spawn / stdin-write / stdout-read
// plumbing correlates a response envelope end-to-end, using the same
// in-process mock server the other exchange tests use. Credentials/base_url are
// passed as env overrides (API-key precedence pins the mock), so the spawned
// child talks only to the mock.
#[cfg(feature = "local")]
#[test]
fn subprocess_participant_round_trips_via_real_binary() {
    use baton::message::{MessageEnvelope, MessageKind};
    use baton::participant::{Participant, SubprocessParticipant};

    let server = MockServer::spawn(200, SUCCESS_BODY);
    let participant = SubprocessParticipant::new(
        env!("CARGO_BIN_EXE_baton"),
        ["exchange"],
        [
            ("ANTHROPIC_API_KEY", "test-key"),
            ("ANTHROPIC_BASE_URL", server.base_url()),
            ("BATON_MODEL", "claude-test-model"),
            ("BATON_TIMEOUT_SECS", "5"),
        ],
        Duration::from_secs(10),
    );

    let request = MessageEnvelope::new(
        "m-1",
        "conv-1",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hi",
        1_700_000_000_000,
    );
    let response = participant.respond(&request);

    assert_eq!(response.kind, MessageKind::Response);
    assert_eq!(response.conversation_id, "conv-1");
    assert_eq!(response.in_reply_to.as_deref(), Some("m-1"));
    // Addressing swaps, and the body is the mock's reply.
    assert_eq!(response.from, "agent-b");
    assert_eq!(response.to, "agent-a");
    assert_eq!(response.body, "hello from the mock server");
    assert_ne!(response.message_id, "m-1");
    // The child's provider call rides along in-band.
    assert!(
        response.exchange.is_some(),
        "child nests its provider call record"
    );
}

// ---------------------------------------------------------------------------
// Vertical proof: `baton::converse` driving two *independent OS processes*.
//
// The M3c headline. The driver is handed two `SubprocessParticipant`s, each of
// which spawns a real `baton exchange` child per turn. The two children are
// pointed at two separate loopback mock servers (`127.0.0.1`, dummy API key),
// so a bounded conversation runs to a terminal condition with no external
// network and no in-process trait double — two genuinely independent agents
// driven over the envelope boundary.
#[cfg(feature = "local")]
#[test]
fn converse_drives_two_independent_processes_to_turn_cap() {
    use baton::converse::{Governance, TerminalReason, converse};
    use baton::message::{MessageEnvelope, MessageKind};
    use baton::participant::SubprocessParticipant;

    // One mock per side; each child talks only to its own mock.
    let server_a = MockServer::spawn_repeating(200, SUCCESS_BODY);
    let server_b = MockServer::spawn_repeating(200, SUCCESS_BODY);

    let make = |base_url: &str, model: &'static str| {
        SubprocessParticipant::new(
            env!("CARGO_BIN_EXE_baton"),
            ["exchange"],
            [
                ("ANTHROPIC_API_KEY", "test-key"),
                ("ANTHROPIC_BASE_URL", base_url),
                ("BATON_MODEL", model),
                ("BATON_TIMEOUT_SECS", "5"),
            ],
            Duration::from_secs(10),
        )
    };
    let participant_a = make(server_a.base_url(), "model-a");
    let participant_b = make(server_b.base_url(), "model-b");

    let seed = MessageEnvelope::new(
        "conv-1-m0",
        "conv-1",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "kick off",
        1_700_000_000_000,
    );

    // The mock always returns 200, so neither child ever emits done/error; only
    // the turn-cap can stop the run — the termination guarantee proven across
    // real process boundaries.
    let governance = Governance {
        max_turns: 3,
        token_budget: None,
    };
    let transcript = converse(
        &participant_a,
        &participant_b,
        seed,
        &governance,
        &mut |_| Ok(()),
    )
    .expect("conversation runs");

    assert_eq!(transcript.reason, TerminalReason::TurnCap);
    // Seed + exactly 3 replies.
    assert_eq!(transcript.trail.len(), 4);

    // Per-turn addressing coherence pinned end-to-end: each reply's `from` names
    // its actual speaker, alternating B, A, B (a double swap would mislabel it).
    assert_eq!(transcript.trail[0].from, "agent-a"); // the seed: A asks B
    assert_eq!(transcript.trail[0].to, "agent-b");
    assert_eq!(transcript.trail[1].from, "agent-b");
    assert_eq!(transcript.trail[1].to, "agent-a");
    assert_eq!(transcript.trail[2].from, "agent-a");
    assert_eq!(transcript.trail[2].to, "agent-b");
    assert_eq!(transcript.trail[3].from, "agent-b");
    assert_eq!(transcript.trail[3].to, "agent-a");

    // Every reply is a well-formed response carrying its child's provider call
    // in-band, and links to the request it answered.
    for reply in &transcript.trail[1..] {
        assert_eq!(reply.kind, MessageKind::Response);
        assert!(
            reply.exchange.is_some(),
            "each reply nests its child's call"
        );
        assert!(reply.in_reply_to.is_some(), "each reply links its request");
        assert_eq!(reply.conversation_id, "conv-1");
    }
}

// ---------------------------------------------------------------------------
// `baton converse` end-to-end.
//
// The driver logic is unit-tested in `src/converse.rs` and the two-process
// proof above; this test drives the compiled binary itself — it parses the
// `converse` command, builds two in-process participants from the environment,
// runs the governed loop against a repeating loopback mock, and writes the
// JSONL trail to stdout, ending on the turn-cap.
// ---------------------------------------------------------------------------
#[cfg(feature = "local")]
#[test]
fn converse_command_writes_jsonl_trail_and_ends_on_turn_cap() {
    let server = MockServer::spawn_repeating(200, SUCCESS_BODY);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
    cmd.args(["converse", "--seed", "kick off"]);
    cmd.env("ANTHROPIC_API_KEY", "test-key");
    cmd.env("ANTHROPIC_BASE_URL", server.base_url());
    cmd.env("BATON_MODEL", "claude-test-model");
    cmd.env("BATON_TIMEOUT_SECS", "5");
    cmd.env("BATON_MAX_TURNS", "2");
    cmd.env_remove("ANTHROPIC_AUTH_TOKEN");
    cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    cmd.env_remove("BATON_TOKEN_BUDGET");
    cmd.env_remove("BATON_EVENT_LOG");
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let out = cmd.output().expect("spawn baton converse");
    assert!(
        out.status.success(),
        "converse should exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    // Seed + 2 replies (BATON_MAX_TURNS=2).
    assert_eq!(lines.len(), 3, "seed + 2 reply turns: {stdout}");

    let seed: serde_json::Value = serde_json::from_str(lines[0]).expect("seed is JSON");
    assert_eq!(seed["kind"], "request");
    assert_eq!(seed["from"], "agent-a");
    assert_eq!(seed["to"], "agent-b");
    assert_eq!(seed["body"], "kick off");

    // Replies alternate speaker B, A and carry the mock's reply body in-band.
    let reply1: serde_json::Value = serde_json::from_str(lines[1]).expect("reply is JSON");
    assert_eq!(reply1["kind"], "response");
    assert_eq!(reply1["from"], "agent-b");
    assert_eq!(reply1["to"], "agent-a");
    assert_eq!(reply1["body"], "hello from the mock server");
    assert_eq!(reply1["exchange"]["schema"], "baton.exchange/v1");

    let reply2: serde_json::Value = serde_json::from_str(lines[2]).expect("reply is JSON");
    assert_eq!(reply2["from"], "agent-a");
    assert_eq!(reply2["to"], "agent-b");

    // The terminal reason is reported on stderr.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TurnCap"),
        "stderr names the terminal reason: {stderr}"
    );
}

/// A truncated trailing line (no terminating newline — what a killed
/// `baton ask`/`session` leaves behind) does not brick `baton log show`: every
/// complete exchange before it is rendered, exit is 0, and a stderr warning
/// names the skipped partial line.
#[test]
fn log_show_tolerates_trailing_partial_line() {
    let temp = TempEventLog::new("show-partial");
    let trail = concat!(
        r#"{"event":"request","schema":"baton.exchange/v1","ts_ms":1700000000000,"model":"claude-sonnet-4-6","base_url":"https://api.anthropic.com","prompt":"first exchange"}"#,
        "\n",
        r#"{"event":"response_ok","schema":"baton.exchange/v1","ts_ms":1700000000420,"duration_ms":418,"reply":"first reply"}"#,
        "\n",
        r#"{"event":"request","schema":"baton.exchange/v1","ts_ms":1700000001000,"model":"claude-sonnet-4-6","base_url":"https://api.anthropic.com","prompt":"second exchange"}"#,
        "\n",
        r#"{"event":"response_ok","schema":"baton.exchange/v1","ts_ms":1700000001420,"duration_ms":418,"reply":"second reply"}"#,
        "\n",
        // Truncated trailing `request` with no terminating newline — an unclean
        // shutdown artefact. Without tolerance this hard-errors the whole file.
        r#"{"event":"request","schema":"baton.exchange/v1","ts_ms":1700000002000,"model":"m","base_url":"u","prom"#,
    );
    std::fs::write(&temp.file, trail).expect("write trail");

    let out = run_baton_log(&["show", "--file", temp.file.to_str().unwrap()], None);
    assert!(
        out.status.success(),
        "show should succeed despite the trailing partial; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("first exchange"),
        "first exchange rendered: {stdout}"
    );
    assert!(
        stdout.contains("first reply"),
        "first reply rendered: {stdout}"
    );
    assert!(
        stdout.contains("second exchange"),
        "second exchange rendered: {stdout}"
    );
    assert!(
        stdout.contains("second reply"),
        "second reply rendered: {stdout}"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning") && stderr.contains("line 5"),
        "stderr warns about the skipped partial line: {stderr}"
    );
}

/// `baton log replay` also tolerates a truncated trailing line and replays the
/// complete exchange that precedes it.
#[cfg(feature = "local")]
#[test]
fn log_replay_tolerates_trailing_partial_line() {
    let server = MockServer::spawn(200, SUCCESS_BODY);
    let source = TempEventLog::new("replay-partial-src");
    let sink = TempEventLog::new("replay-partial-sink");

    // The recorded request points at the mock server, so replay re-sends there.
    let trail = format!(
        concat!(
            r#"{{"event":"request","schema":"baton.exchange/v1","ts_ms":1700000000000,"model":"claude-test-model","base_url":"{base}","prompt":"replay me"}}"#,
            "\n",
            r#"{{"event":"response_ok","schema":"baton.exchange/v1","ts_ms":1700000000420,"duration_ms":418,"reply":"old reply"}}"#,
            "\n",
            // Truncated trailing line with no terminating newline.
            r#"{{"event":"request","schema":"baton.exchange/v1","ts_ms":1700000001000,"trunc"#,
        ),
        base = server.base_url(),
    );
    std::fs::write(&source.file, trail).expect("write source trail");

    let out = run_baton_log(
        &[
            "replay",
            "--index",
            "1",
            "--file",
            source.file.to_str().unwrap(),
        ],
        Some(&sink.file),
    );
    assert!(
        out.status.success(),
        "replay should succeed despite the trailing partial; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // stdout is the fresh reply and nothing else — same contract as `ask`.
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "hello from the mock server"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning") && stderr.contains("line 3"),
        "stderr warns about the skipped partial line: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Async `baton converse` over a mailbox.
//
// The C1 headline: `baton converse --b-mailbox` drives a governed multi-turn
// conversation whose side B is a *live, independent* `baton serve` daemon,
// reached over the file-mailbox rather than in-process. A single repeating
// loopback mock stands in for the provider both sides call (it is
// content-agnostic, so one mock serves the converse process's side A and the
// serve process's side B). No external network; two genuinely independent
// processes coordinating only through `pending/` + the outbox.
// ---------------------------------------------------------------------------

/// A unique self-cleaning temp directory for a mailbox root, keyed by pid + tag.
struct TempMailbox {
    path: PathBuf,
}

impl TempMailbox {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("baton-cvmb-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp mailbox dir");
        Self { path }
    }
}

impl Drop for TempMailbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn read_process_capture(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| {
        panic!("could not read process capture {}: {error}", path.display())
    })
}

#[cfg(unix)]
fn process_capture_diagnostic(captures: Option<(&Path, &Path)>) -> (String, String) {
    let Some((stdout, stderr)) = captures else {
        return (
            "<stdout not captured>".to_string(),
            "<stderr not captured>".to_string(),
        );
    };
    let read = |path: &Path| match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) => format!("<capture unavailable: {error}>"),
    };
    (read(stdout), read(stderr))
}

#[cfg(unix)]
fn terminate_child(child: &mut Child) -> Option<ExitStatus> {
    let _ = child.kill();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                return None;
            }
        }
    }
}

#[cfg(unix)]
fn wait_child_bounded(
    child: &mut Child,
    phase: &str,
    timeout: Duration,
    captures: Option<(&Path, &Path)>,
) -> ExitStatus {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    let status = terminate_child(child);
                    let (stdout, stderr) = process_capture_diagnostic(captures);
                    panic!(
                        "phase {phase}: child timed out after {timeout:?}; status={status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
                    );
                }
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(error) => {
                let status = terminate_child(child);
                let (stdout, stderr) = process_capture_diagnostic(captures);
                panic!(
                    "phase {phase}: could not poll child: {error}; status={status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
                );
            }
        }
    }
}

#[cfg(unix)]
fn captured_output(status: ExitStatus, stdout_path: &Path, stderr_path: &Path) -> Output {
    let stdout = read_process_capture(stdout_path);
    let stderr = read_process_capture(stderr_path);
    let _ = std::fs::remove_file(stdout_path);
    let _ = std::fs::remove_file(stderr_path);
    Output {
        status,
        stdout,
        stderr,
    }
}

#[cfg(unix)]
fn run_command_bounded(
    mut command: Command,
    root: &Path,
    phase: &str,
    timeout: Duration,
) -> Output {
    let stdout_path = root.join(format!(".{phase}.stdout"));
    let stderr_path = root.join(format!(".{phase}.stderr"));
    command.stdout(Stdio::from(File::create(&stdout_path).unwrap_or_else(
        |error| {
            panic!(
                "phase {phase}: could not create stdout capture {}: {error}",
                stdout_path.display()
            )
        },
    )));
    command.stderr(Stdio::from(File::create(&stderr_path).unwrap_or_else(
        |error| {
            panic!(
                "phase {phase}: could not create stderr capture {}: {error}",
                stderr_path.display()
            )
        },
    )));
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("phase {phase}: could not spawn command: {error}"));
    let status = wait_child_bounded(
        &mut child,
        phase,
        timeout,
        Some((&stdout_path, &stderr_path)),
    );
    captured_output(status, &stdout_path, &stderr_path)
}

#[cfg(unix)]
fn run_baton_bounded(
    root: &Path,
    phase: &str,
    timeout: Duration,
    configure: impl FnOnce(&mut Command),
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_baton"));
    configure(&mut command);
    run_command_bounded(command, root, phase, timeout)
}

#[cfg(unix)]
fn best_effort_service_teardown(control: &Path) {
    let Some(control) = control.to_str() else {
        return;
    };
    let mut command = Command::new(env!("CARGO_BIN_EXE_baton"));
    command.args(["service", "teardown", "--control", control, "--force"]);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = terminate_child(&mut child);
                return;
            }
        }
    }
}

#[cfg(unix)]
struct IntegrationProcessGuard {
    control: PathBuf,
    children: Vec<Option<Child>>,
    stopped_client: Option<u32>,
}

#[cfg(unix)]
impl IntegrationProcessGuard {
    fn new(control: PathBuf) -> Self {
        Self {
            control,
            children: Vec::new(),
            stopped_client: None,
        }
    }

    fn track(&mut self, child: Child) -> usize {
        self.children.push(Some(child));
        self.children.len() - 1
    }

    fn child_mut(&mut self, slot: usize) -> &mut Child {
        self.children[slot]
            .as_mut()
            .expect("tracked child has already been reaped")
    }

    fn reap(
        &mut self,
        slot: usize,
        phase: &str,
        timeout: Duration,
        captures: Option<(&Path, &Path)>,
    ) -> ExitStatus {
        let status = wait_child_bounded(self.child_mut(slot), phase, timeout, captures);
        self.children[slot] = None;
        status
    }

    fn mark_stopped_client(&mut self, pid: u32) {
        self.stopped_client = Some(pid);
    }

    fn resume_stopped_client(&mut self) -> bool {
        let Some(pid) = self.stopped_client.take() else {
            return true;
        };
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) == 0 }
    }
}

#[cfg(unix)]
impl Drop for IntegrationProcessGuard {
    fn drop(&mut self) {
        let _ = self.resume_stopped_client();
        best_effort_service_teardown(&self.control);
        for child in self.children.iter_mut().flatten() {
            let _ = terminate_child(child);
        }
    }
}

#[test]
fn roleless_external_agent_serve_does_not_require_home() {
    let root = TempMailbox::new("no-role-home");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--once",
        "--agent-cmd",
        "baton-test-agent-stub",
    ]);
    // This is the regression boundary: a role-less external agent does not
    // need any Baton home or provider environment, even on an empty mailbox.
    serve.env_clear();

    let out = serve.output().expect("run role-less external-agent serve");
    assert!(
        out.status.success(),
        "serve should succeed without a home; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    for directory in [
        inbox.join("pending"),
        inbox.join("claimed"),
        inbox.join("done"),
    ] {
        assert!(
            directory.is_dir(),
            "serve should create mailbox directory {}",
            directory.display()
        );
    }
}

/// A `serve --once` daemon with `--retention` prunes its own aged `done/`
/// ledger entries and aged unconsumed outbox replies on its first (and only)
/// pass, keeps fresh ones, and never touches `pending/`/`claimed/` — the
/// automatic-retention half of the mailbox prune contract.
#[test]
fn serve_once_retention_prunes_aged_done_and_outbox_keeps_fresh() {
    let root = TempMailbox::new("retention");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");

    let age = |path: &std::path::Path, secs: u64| {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open for backdate");
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
            .expect("backdate");
    };

    // Aged entries the retention window must remove; fresh ones it must keep.
    std::fs::create_dir_all(inbox.join("done")).expect("seed done");
    std::fs::create_dir_all(&outbox).expect("seed outbox");
    for name in ["m-aged.json", "m-fresh.json"] {
        std::fs::write(inbox.join("done").join(name), "{}").expect("seed done entry");
        std::fs::write(outbox.join(name), "{}").expect("seed outbox reply");
    }
    age(&inbox.join("done").join("m-aged.json"), 3_600);
    age(&outbox.join("m-aged.json"), 3_600);
    // An in-flight claim file (renamed by a concurrent `send --await`) must
    // survive even aged — the prune only ever considers `<key>.json`.
    let claim = outbox.join(".m-inflight.4242.0.claimed");
    std::fs::write(&claim, "{}").expect("seed claim file");
    age(&claim, 3_600);
    // `pending/` and `claimed/` are never prune targets; serve creates them on
    // startup and, with an empty mailbox, both must end the run still empty
    // (the non-empty count pinning lives in the mailbox unit tests).

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--once",
        "--retention",
        "10m",
        "--agent-cmd",
        "baton-test-agent-stub",
    ]);
    serve
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let out = serve.output().expect("run serve --once --retention");
    assert!(
        out.status.success(),
        "serve --retention should succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("retention prune"),
        "a pass that removed anything logs one stderr line; got: {stderr}"
    );

    assert!(
        !inbox.join("done").join("m-aged.json").exists(),
        "aged done entry must be pruned"
    );
    assert!(
        !outbox.join("m-aged.json").exists(),
        "aged outbox reply must be pruned"
    );
    assert!(inbox.join("done").join("m-fresh.json").exists());
    assert!(outbox.join("m-fresh.json").exists());
    assert!(claim.exists(), "in-flight claim file must survive");
    assert_eq!(count_dir(&inbox.join("pending")), 0, "pending untouched");
    assert_eq!(count_dir(&inbox.join("claimed")), 0, "claimed untouched");
    assert_eq!(count_dir(&inbox.join("done")), 1, "fresh done kept");
    assert_eq!(count_dir(&outbox), 2, "fresh reply + claim file kept");
}

fn count_dir(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .count()
}

#[cfg(unix)]
#[test]
fn external_agent_serve_forwards_raw_args_and_mailbox_body() {
    let root = TempMailbox::new("external-agent-args");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    let captured_args = root.path.join("agent-args.txt");
    let captured_stdin = root.path.join("agent-stdin.txt");
    let captured_batch_size = root.path.join("agent-batch-size.txt");

    // The stub is the actual `--agent-cmd` executable. Its positional arguments
    // are recorded before it returns a deterministic free-text response.
    std::fs::write(
        &stub,
        r#"#!/bin/sh
set -eu
cat > "$BATON_TEST_STDIN"
printf '%s\n' "$@" > "$BATON_TEST_ARGS"
printf '%s' "$BATON_BATCH_SIZE" > "$BATON_TEST_BATCH_SIZE"
printf 'stub response'
"#,
    )
    .expect("write external-agent stub");
    let mut permissions = std::fs::metadata(&stub)
        .expect("stat external-agent stub")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&stub, permissions).expect("make external-agent stub executable");

    let expected_args = [
        "--append-system-prompt",
        "caller-owned identity",
        "--dangerously-skip-permissions",
        "--mcp-config=/tmp/caller-mcp.json",
    ];
    let request_body = "request reaches the external agent";

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "10",
        "--agent-cmd",
        stub.to_str().unwrap(),
        "--agent-arg",
        expected_args[0],
        "--agent-arg",
        expected_args[1],
        "--agent-arg",
        expected_args[2],
        "--agent-arg",
        expected_args[3],
    ]);
    // External-agent mode must not depend on Baton provider configuration or a
    // host event-log setting; only the stub's capture paths are inherited.
    serve
        .env_clear()
        .env("BATON_TEST_ARGS", &captured_args)
        .env("BATON_TEST_STDIN", &captured_stdin)
        .env("BATON_TEST_BATCH_SIZE", &captured_batch_size)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let serve_child = serve.spawn().expect("spawn external-agent serve");

    let mut send = Command::new(env!("CARGO_BIN_EXE_baton"));
    send.args([
        "send",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--await",
        "--timeout-ms",
        "10000",
        "--to",
        "worker",
        "--body",
        request_body,
    ]);
    send.env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let send_output = send.output().expect("send mailbox request");

    // Stop and reap the daemon before reading captures or asserting, so a
    // failed assertion cannot leave a live serve process behind.
    let stop = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["serve", "--stop", "--inbox", inbox.to_str().unwrap()])
        .env_clear()
        .output()
        .expect("stop external-agent serve");
    let serve_output = serve_child
        .wait_with_output()
        .expect("reap external-agent serve");

    assert!(
        stop.status.success(),
        "serve stop should succeed; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(
        serve_output.status.success(),
        "serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&serve_output.stderr)
    );
    assert!(
        send_output.status.success(),
        "send should receive a response; stderr: {}",
        String::from_utf8_lossy(&send_output.stderr)
    );

    let args = std::fs::read_to_string(&captured_args).expect("read captured agent args");
    assert_eq!(args, format!("{}\n", expected_args.join("\n")));
    assert_eq!(
        std::fs::read_to_string(&captured_stdin).expect("read captured agent stdin"),
        request_body
    );
    // `--agent-batch-max`/`--agent-input` omitted: the default-flag
    // compatibility criterion — raw body on stdin (asserted above) plus
    // `BATON_BATCH_SIZE=1`.
    assert_eq!(
        std::fs::read_to_string(&captured_batch_size).expect("read captured batch size"),
        "1"
    );

    let response: serde_json::Value =
        serde_json::from_slice(&send_output.stdout).expect("awaited response is JSON");
    assert_eq!(response["kind"], "response");
    assert_eq!(response["body"], "stub response");
    assert!(
        response["in_reply_to"].is_string(),
        "mailbox response correlates to the request"
    );
}

/// Writes an executable `#!/bin/sh` stub at `path` with `body` as its script
/// content (the caller supplies everything after the shebang).
#[cfg(unix)]
fn write_stub(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).expect("write agent stub");
    let mut permissions = std::fs::metadata(path)
        .expect("stat agent stub")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("make agent stub executable");
}

/// Reads every `outbox` reply into a map keyed by `in_reply_to`, so a test can
/// look up the reply that answers a specific seeded request by its
/// `message_id` regardless of file-write order.
#[cfg(unix)]
fn read_outbox_by_in_reply_to(
    outbox: &std::path::Path,
) -> std::collections::HashMap<String, serde_json::Value> {
    std::fs::read_dir(outbox)
        .expect("read outbox")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .map(|entry| {
            let raw = std::fs::read_to_string(entry.path()).expect("read outbox reply");
            let value: serde_json::Value =
                serde_json::from_str(&raw).expect("outbox reply is JSON");
            let in_reply_to = value["in_reply_to"]
                .as_str()
                .expect("reply correlates via in_reply_to")
                .to_string();
            (in_reply_to, value)
        })
        .collect()
}

/// A batch invocation is one `--agent-cmd` run answering every claimed member
/// at once: `--agent-batch-max 3 --agent-input batch-json` claims all 3
/// seeded pending messages into a single ordered `{"batch": [...]}` stdin
/// payload, and the one stub reply fans out as each member's own correlated
/// response — not a single reply, not just the newest member answered.
#[cfg(unix)]
#[test]
fn external_agent_serve_batches_pending_into_one_ordered_invocation() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("batch-happy-path");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    let invocation_count = root.path.join("invocation-count.txt");
    let captured_stdin = root.path.join("agent-stdin.txt");

    write_stub(
        &stub,
        r#"cat > "$BATON_TEST_STDIN"
printf 'x' >> "$BATON_TEST_COUNT"
printf 'batched reply'"#,
    );

    let members = ["member-a", "member-b", "member-c"];
    for (index, from) in members.iter().enumerate() {
        let request = MessageEnvelope::new(
            format!("batch-happy-{index}"),
            "batch-happy-conv",
            *from,
            "worker",
            MessageKind::Request,
            format!("body from {from}"),
            1_700_000_000_000 + index as u64,
        );
        mailbox::deliver_to(&inbox, &request).expect("seed pending request");
        // Distinct mtimes so `claim_next`'s mtime ordering matches seed order.
        thread::sleep(Duration::from_millis(5));
    }

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--once",
        "--agent-cmd",
        stub.to_str().unwrap(),
        "--agent-batch-max",
        "3",
        "--agent-input",
        "batch-json",
    ]);
    serve
        .env_clear()
        .env("BATON_TEST_STDIN", &captured_stdin)
        .env("BATON_TEST_COUNT", &invocation_count)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let out = serve.output().expect("run batching serve --once");
    assert!(
        out.status.success(),
        "serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        std::fs::read_to_string(&invocation_count).expect("read invocation count"),
        "x",
        "3 pending under --agent-batch-max 3 must claim into exactly one invocation"
    );

    let stdin_raw = std::fs::read_to_string(&captured_stdin).expect("read captured stdin");
    let stdin_json: serde_json::Value =
        serde_json::from_str(&stdin_raw).expect("batch-json stdin parses as JSON");
    let batch = stdin_json["batch"]
        .as_array()
        .expect("stdin has a batch array");
    assert_eq!(batch.len(), 3, "batch carries every claimed member");
    let seen_ids: Vec<&str> = batch
        .iter()
        .map(|entry| entry["message_id"].as_str().expect("member has message_id"))
        .collect();
    assert_eq!(
        seen_ids,
        vec!["batch-happy-0", "batch-happy-1", "batch-happy-2"],
        "batch-json stdin preserves claim order (oldest first)"
    );

    let replies = read_outbox_by_in_reply_to(&outbox);
    assert_eq!(replies.len(), 3, "every member gets its own reply");
    for (index, from) in members.iter().enumerate() {
        let reply = replies
            .get(&format!("batch-happy-{index}"))
            .unwrap_or_else(|| panic!("missing reply correlated to batch-happy-{index}"));
        assert_eq!(reply["kind"], "response");
        assert_eq!(reply["body"], "batched reply");
        assert_eq!(
            reply["to"], *from,
            "reply routes back to its own originator"
        );
    }

    assert_eq!(count_dir(&inbox.join("pending")), 0);
    assert_eq!(count_dir(&inbox.join("claimed")), 0);
    assert_eq!(count_dir(&inbox.join("done")), 3);
}

/// Real concurrent `baton send --await` clients each get back their own
/// correlated reply from a live batching daemon — batching answers a whole
/// batch at once, but never conflates or cross-delivers members.
#[cfg(unix)]
#[test]
fn external_agent_serve_batching_answers_concurrent_send_await_clients() {
    let root = TempMailbox::new("batch-concurrent");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");

    write_stub(&stub, "cat > /dev/null\nprintf 'concurrent reply'");

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "10",
        "--agent-cmd",
        stub.to_str().unwrap(),
        "--agent-batch-max",
        "3",
        "--agent-input",
        "batch-json",
    ]);
    serve
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let serve_child = serve.spawn().expect("spawn batching serve");

    let inbox_a = inbox.clone();
    let outbox_a = outbox.clone();
    let handles: Vec<_> = ["alpha", "beta", "gamma"]
        .into_iter()
        .map(|tag| {
            let inbox = inbox_a.clone();
            let outbox = outbox_a.clone();
            thread::spawn(move || {
                send_awaiting_reply(
                    &inbox,
                    &outbox,
                    &format!("batch-concurrent-{tag}"),
                    &format!("hello from {tag}"),
                )
            })
        })
        .collect();
    let outputs: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("send thread panicked"))
        .collect();

    let (stop, served) = stop_and_reap(&inbox, serve_child);
    assert!(stop.status.success());
    assert!(
        served.status.success(),
        "serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&served.stderr)
    );

    let mut correlated_ids = std::collections::HashSet::new();
    for out in &outputs {
        assert!(
            out.status.success(),
            "each send --await should succeed; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let response: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("awaited response is JSON");
        assert_eq!(response["kind"], "response");
        assert_eq!(response["body"], "concurrent reply");
        let in_reply_to = response["in_reply_to"]
            .as_str()
            .expect("response correlates via in_reply_to")
            .to_string();
        assert!(
            correlated_ids.insert(in_reply_to),
            "each client must correlate to its own distinct request, not a shared/duplicated one"
        );
    }
    assert_eq!(
        correlated_ids.len(),
        3,
        "all 3 clients got distinct replies"
    );
}

/// `--agent-batch-max` is a ceiling, not a wait target: with fewer pending
/// messages than the max, `serve` runs with what it already has rather than
/// blocking for a full batch.
#[cfg(unix)]
#[test]
fn external_agent_serve_batch_bounded_by_available_pending_not_max() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("batch-bounded");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    let invocation_count = root.path.join("invocation-count.txt");
    let captured_stdin = root.path.join("agent-stdin.txt");

    write_stub(
        &stub,
        r#"cat > "$BATON_TEST_STDIN"
printf 'x' >> "$BATON_TEST_COUNT"
printf 'partial batch reply'"#,
    );

    for (index, from) in ["member-a", "member-b"].iter().enumerate() {
        let request = MessageEnvelope::new(
            format!("batch-bounded-{index}"),
            "batch-bounded-conv",
            *from,
            "worker",
            MessageKind::Request,
            "body",
            1_700_000_000_000 + index as u64,
        );
        mailbox::deliver_to(&inbox, &request).expect("seed pending request");
    }

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--once",
        "--agent-cmd",
        stub.to_str().unwrap(),
        "--agent-batch-max",
        "5",
        "--agent-input",
        "batch-json",
    ]);
    serve
        .env_clear()
        .env("BATON_TEST_STDIN", &captured_stdin)
        .env("BATON_TEST_COUNT", &invocation_count)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let out = serve.output().expect("run bounded-batch serve --once");
    assert!(
        out.status.success(),
        "serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        std::fs::read_to_string(&invocation_count).expect("read invocation count"),
        "x",
        "2 pending under --agent-batch-max 5 must still claim into exactly one invocation"
    );
    let stdin_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&captured_stdin).expect("read captured stdin"),
    )
    .expect("batch-json stdin parses as JSON");
    assert_eq!(
        stdin_json["batch"]
            .as_array()
            .expect("stdin has a batch array")
            .len(),
        2,
        "the batch must never wait/pad for a 3rd member that never arrives"
    );

    let replies = read_outbox_by_in_reply_to(&outbox);
    assert_eq!(replies.len(), 2);
    assert!(replies.contains_key("batch-bounded-0"));
    assert!(replies.contains_key("batch-bounded-1"));
    assert_eq!(count_dir(&inbox.join("pending")), 0);
    assert_eq!(count_dir(&inbox.join("claimed")), 0);
    assert_eq!(count_dir(&inbox.join("done")), 2);
}

/// A batch invocation is all-or-nothing per member: if the single
/// `--agent-cmd` run fails (here, a non-zero exit), every claimed member gets
/// its own synthesized `kind: "error"` reply — a batch never drops a message
/// silently and never answers only the newest member.
#[cfg(unix)]
#[test]
fn external_agent_serve_batch_failure_fans_out_error_to_every_member() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("batch-failure");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");

    write_stub(&stub, "cat > /dev/null\nexit 1");

    let members = ["member-a", "member-b", "member-c"];
    for (index, from) in members.iter().enumerate() {
        let request = MessageEnvelope::new(
            format!("batch-failure-{index}"),
            "batch-failure-conv",
            *from,
            "worker",
            MessageKind::Request,
            "body",
            1_700_000_000_000 + index as u64,
        );
        mailbox::deliver_to(&inbox, &request).expect("seed pending request");
    }

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--once",
        "--agent-cmd",
        stub.to_str().unwrap(),
        "--agent-batch-max",
        "3",
        "--agent-input",
        "batch-json",
    ]);
    serve
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let out = serve.output().expect("run failing-batch serve --once");
    assert!(
        out.status.success(),
        "serve keeps running even when the agent invocation fails; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let replies = read_outbox_by_in_reply_to(&outbox);
    assert_eq!(replies.len(), 3, "every member gets its own error reply");
    for (index, from) in members.iter().enumerate() {
        let reply = replies
            .get(&format!("batch-failure-{index}"))
            .unwrap_or_else(|| panic!("missing error reply correlated to batch-failure-{index}"));
        assert_eq!(reply["kind"], "error");
        assert_eq!(reply["to"], *from);
    }
    assert_eq!(count_dir(&inbox.join("pending")), 0);
    assert_eq!(count_dir(&inbox.join("claimed")), 0);
    assert_eq!(count_dir(&inbox.join("done")), 3);
}

/// A crash (`SIGKILL`) mid-batch must not lose or half-answer a batch: every
/// claimed member sits untouched in `claimed/` until the next `serve` start
/// reclaims and redelivers all of them — the same crash-safety guarantee a
/// single message already had, now proven across a whole batch.
#[cfg(unix)]
#[test]
fn external_agent_serve_batch_sigkill_reclaims_every_claimed_member() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("batch-sigkill");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let blocking_stub = root.path.join("agent-stub-blocking");
    let recovery_stub = root.path.join("agent-stub-recovery");
    let agent_started = root.path.join("agent-started");

    write_stub(
        &blocking_stub,
        r#"cat > /dev/null
touch "$1"
sleep 30"#,
    );
    write_stub(&recovery_stub, "cat > /dev/null\nprintf 'recovered reply'");

    let members = ["member-a", "member-b", "member-c"];
    for (index, from) in members.iter().enumerate() {
        let request = MessageEnvelope::new(
            format!("batch-sigkill-{index}"),
            "batch-sigkill-conv",
            *from,
            "worker",
            MessageKind::Request,
            "body",
            1_700_000_000_000 + index as u64,
        );
        mailbox::deliver_to(&inbox, &request).expect("seed pending request");
    }

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "10",
        "--agent-cmd",
        blocking_stub.to_str().unwrap(),
        "--agent-arg",
        agent_started.to_str().unwrap(),
        "--agent-batch-max",
        "3",
        "--agent-input",
        "batch-json",
    ]);
    serve
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut serve_child = serve.spawn().expect("spawn blocking batching serve");

    let ready_deadline = integration_test_deadline();
    while !agent_started.exists() && std::time::Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        agent_started.exists(),
        "the batch invocation must reach its blocking agent turn"
    );

    serve_child.kill().expect("SIGKILL the batching serve");
    serve_child.wait().expect("reap killed serve");

    assert_eq!(
        count_dir(&inbox.join("pending")),
        0,
        "nothing left pending mid-batch"
    );
    assert_eq!(
        count_dir(&inbox.join("claimed")),
        3,
        "all 3 claimed members must survive the crash untouched"
    );
    assert_eq!(count_dir(&inbox.join("done")), 0);

    let mut recovery = Command::new(env!("CARGO_BIN_EXE_baton"));
    recovery.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--once",
        "--agent-cmd",
        recovery_stub.to_str().unwrap(),
        "--agent-batch-max",
        "3",
        "--agent-input",
        "batch-json",
    ]);
    recovery
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let recovery_out = recovery.output().expect("run recovery serve --once");
    assert!(
        recovery_out.status.success(),
        "recovery serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&recovery_out.stderr)
    );

    let replies = read_outbox_by_in_reply_to(&outbox);
    assert_eq!(replies.len(), 3, "every reclaimed member gets answered");
    for (index, from) in members.iter().enumerate() {
        let reply = replies
            .get(&format!("batch-sigkill-{index}"))
            .unwrap_or_else(|| panic!("missing reply correlated to batch-sigkill-{index}"));
        assert_eq!(reply["kind"], "response");
        assert_eq!(reply["body"], "recovered reply");
        assert_eq!(reply["to"], *from);
    }
    assert_eq!(count_dir(&inbox.join("pending")), 0);
    assert_eq!(count_dir(&inbox.join("claimed")), 0);
    assert_eq!(count_dir(&inbox.join("done")), 3);
}

/// A resident `serve` whose output goes to files, killed on drop so a failed
/// assertion cannot leave a daemon behind.
#[cfg(unix)]
struct RetryServe {
    root: TempMailbox,
    child: Child,
}

#[cfg(unix)]
impl RetryServe {
    /// Seeds `ids` in delivery order, lets `prepare` damage the mailbox root,
    /// then starts serve with a stub that appends to `runs` and replies with
    /// its run number. `agent_step` runs inside the stub with `$1` = the root.
    fn start(tag: &str, ids: &[&str], agent_step: &str, prepare: impl FnOnce(&Path)) -> Self {
        let root = TempMailbox::new(tag);
        let serve = retry_serve_command(&root.path, ids, agent_step, prepare);
        Self::spawn(root, serve)
    }

    fn spawn(root: TempMailbox, mut serve: Command) -> Self {
        serve
            .args(["--poll-ms", "10"])
            .stdout(std::fs::File::create(root.path.join("stdout")).expect("stdout capture"))
            .stderr(std::fs::File::create(root.path.join("stderr")).expect("stderr capture"));
        let child = serve.spawn().expect("spawn serve");
        Self { root, child }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path.join(relative)
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.path("stderr")).expect("read serve stderr")
    }

    fn runs(&self) -> usize {
        std::fs::read_to_string(self.path("runs")).map_or(0, |runs| runs.lines().count())
    }

    fn wait_for(&mut self, what: &str, mut ready: impl FnMut(&Self) -> bool) {
        let deadline = integration_test_deadline();
        while !ready(self) {
            let status = self.child.try_wait().expect("poll serve");
            assert!(
                status.is_none() && std::time::Instant::now() < deadline,
                "waiting for {what}: status={status:?}; stderr: {}",
                self.stderr()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&mut self) {
        let stop = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["serve", "--stop", "--inbox"])
            .arg(self.path("inbox"))
            .env_clear()
            .output()
            .expect("stop serve");
        assert!(stop.status.success(), "serve --stop succeeds");
        let status = wait_child_bounded(&mut self.child, "stop", Duration::from_secs(2), None);
        assert!(status.success(), "serve exits 0; stderr: {}", self.stderr());
    }
}

#[cfg(unix)]
impl Drop for RetryServe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn retry_serve_command(
    root: &Path,
    ids: &[&str],
    agent_step: &str,
    prepare: impl FnOnce(&Path),
) -> Command {
    use baton::message::{MessageEnvelope, MessageKind};

    let stub = root.join("agent-stub");
    write_stub(
        &stub,
        &format!(
            "cat > /dev/null\necho run >> \"$1/runs\"\n{agent_step}\nprintf 'reply %s' $(wc -l < \"$1/runs\")"
        ),
    );
    for (index, id) in ids.iter().enumerate() {
        let request = MessageEnvelope::new(
            *id,
            "retry-conv",
            "boss",
            "worker",
            MessageKind::Request,
            "body",
            1_700_000_000_000,
        );
        baton::mailbox::deliver_to(root.join("inbox"), &request).expect("seed request");
        // Distinct mtimes make the claim order match the seed order.
        let mtime = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index as u64);
        std::fs::File::open(root.join(format!("inbox/pending/{id}.json")))
            .and_then(|file| file.set_modified(mtime))
            .expect("order request");
    }
    prepare(root);

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve
        .arg("serve")
        .arg("--inbox")
        .arg(root.join("inbox"))
        .arg("--outbox")
        .arg(root.join("outbox"))
        .arg("--agent-cmd")
        .arg(&stub)
        .arg("--agent-arg")
        .arg(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    serve
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

/// A regular file at the outbox path makes every reply write fail, on any
/// platform and even as root; removing it is the recovery.
#[cfg(unix)]
fn block_outbox(root: &Path) {
    std::fs::write(root.join("outbox"), "").expect("block outbox");
}

#[cfg(unix)]
#[test]
fn serve_answers_an_unreadable_envelope_once_it_becomes_readable() {
    let mut serve = RetryServe::start("retry-unreadable", &["m-blocked", "m-ok"], "", |root| {
        set_mode(&root.join("inbox/pending/m-blocked.json"), 0o000);
    });
    let blocked = serve.path("inbox/pending/m-blocked.json");
    assert!(
        std::fs::read(&blocked).is_err(),
        "chmod 000 does not bind root; run this test as an ordinary user"
    );

    serve.wait_for("the readable reply", |s| {
        s.path("outbox/m-ok.json").exists()
    });
    // Many 10 ms polls meet the unreadable file.
    thread::sleep(Duration::from_millis(300));
    assert!(blocked.exists(), "unreadable envelope stays in pending");
    assert!(!serve.path("outbox/m-blocked.json").exists());

    set_mode(&blocked, 0o644);
    serve.wait_for("the recovered completion", |s| {
        s.path("inbox/done/m-blocked.json").exists()
    });
    serve.stop();

    assert_eq!(read_outbox_by_in_reply_to(&serve.path("outbox")).len(), 2);
    assert_eq!(serve.runs(), 2, "each message is answered once");
    let stderr = serve.stderr();
    assert_eq!(
        stderr.matches("leaving unreadable mailbox message").count(),
        1,
        "one warning per file: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn serve_retries_reply_delivery_without_rerunning_the_agent() {
    let mut serve = RetryServe::start("retry-deliver", &["m-1"], "", block_outbox);
    serve.wait_for("the failed delivery", |s| {
        s.stderr().contains("mailbox reply delivery failed")
    });
    thread::sleep(Duration::from_secs(2));

    // `wait_for` also asserts the original child is still the one running.
    std::fs::remove_file(serve.path("outbox")).expect("unblock outbox");
    let recovered = std::time::Instant::now();
    serve.wait_for("the original reply", |s| {
        s.path("inbox/done/m-1.json").exists()
    });
    assert!(recovered.elapsed() < Duration::from_secs(5));
    serve.stop();

    let replies = read_outbox_by_in_reply_to(&serve.path("outbox"));
    assert_eq!(replies["m-1"]["body"], "reply 1");
    assert_eq!(serve.runs(), 1);
    assert_eq!(count_dir(&serve.path("outbox")), 1, "no temp files left");
}

#[cfg(unix)]
#[test]
fn serve_retries_completion_without_delivering_again() {
    // The stub blocks `done/` after the claim, so the dedup check has passed.
    let mut serve = RetryServe::start(
        "retry-complete",
        &["m-1"],
        "mkdir \"$1/inbox/done/m-1.json\"",
        |_| {},
    );
    serve.wait_for("the failed completion", |s| {
        s.stderr().contains("mailbox completion failed")
    });
    std::fs::remove_file(serve.path("outbox/m-1.json")).expect("consume the delivered reply");

    std::fs::remove_dir(serve.path("inbox/done/m-1.json")).expect("unblock done");
    serve.wait_for("the completion", |s| {
        s.path("inbox/done/m-1.json").is_file()
    });
    serve.stop();

    assert_eq!(count_dir(&serve.path("outbox")), 0, "not delivered twice");
    assert_eq!(serve.runs(), 1);
}

/// A claim that fails while a batch is filling must not cost the members
/// already claimed: they are answered once, and only the claim is retried.
#[cfg(unix)]
#[test]
fn serve_answers_a_partial_batch_and_retries_only_the_failed_claim() {
    let root = TempMailbox::new("retry-batch-fill");
    let events = root.path.join("events.jsonl");
    let home = root.path.join("home");
    // The first run answers m-1 and m-2 and blocks the claim of m-4 with a
    // directory, so the second batch claims m-3 and then fails to fill.
    let mut command = retry_serve_command(
        &root.path,
        &["m-1", "m-2", "m-3", "m-4"],
        "[ -e \"$1/blocked\" ] || { touch \"$1/blocked\"; mkdir \"$1/inbox/claimed/m-4.json\"; }",
        |root| {
            let role = root.join("home/roles/worker");
            std::fs::create_dir_all(&role).expect("create role home");
            std::fs::write(role.join("config.json"), "{}").expect("write role config");
        },
    );
    command
        .args(["--agent-batch-max", "2", "--agent-input", "batch-json"])
        .args(["--role", "worker"])
        .env("BATON_HOME", &home)
        .env("BATON_EVENT_LOG", &events);
    let mut serve = RetryServe::spawn(root, command);

    serve.wait_for("the failed claim", |s| {
        s.stderr().contains("mailbox claim failed")
    });
    // The claim is still blocked, yet the member claimed before it is done.
    assert!(serve.path("inbox/done/m-3.json").exists());
    assert!(serve.path("inbox/pending/m-4.json").exists());
    assert_eq!(serve.runs(), 2);

    std::fs::remove_dir(serve.path("inbox/claimed/m-4.json")).expect("unblock claim");
    serve.wait_for("the retried claim", |s| {
        s.path("inbox/done/m-4.json").exists()
    });
    serve.stop();

    assert_eq!(serve.runs(), 3, "two batches, then the retried message");
    let replies = read_outbox_by_in_reply_to(&serve.path("outbox"));
    let bodies = ["m-1", "m-2", "m-3", "m-4"].map(|id| replies[id]["body"].clone());
    assert_eq!(bodies, ["reply 1", "reply 1", "reply 2", "reply 3"]);

    let requests: Vec<String> = std::fs::read_to_string(&events)
        .expect("read event log")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("event is JSON"))
        .filter(|event| event["event"] == "request")
        .map(|event| {
            event["message_id"]
                .as_str()
                .expect("message id")
                .to_string()
        })
        .collect();
    assert_eq!(requests, ["m-1", "m-2", "m-3", "m-4"], "one event each");

    let session = home.join("roles/worker/sessions/retry-conv.jsonl");
    let report = baton::log::parse_sessions(std::fs::File::open(session).expect("open session"))
        .expect("session parses");
    assert_eq!(report.sessions.len(), 1);
    assert_eq!(report.sessions[0].turns.len(), 4, "one turn each");
}

#[cfg(unix)]
#[test]
fn serve_exits_non_zero_when_the_inbox_is_gone() {
    let mut serve = RetryServe::start("retry-inbox-gone", &[], "", |_| {});
    serve.wait_for("readiness", |s| {
        std::fs::read_to_string(s.path("stdout")).is_ok_and(|out| out.contains("ready"))
    });
    std::fs::rename(serve.path("inbox"), serve.path("inbox-moved")).expect("remove inbox");

    let status = wait_child_bounded(&mut serve.child, "exit", Duration::from_secs(5), None);
    assert!(!status.success());
    let stderr = serve.stderr();
    assert!(
        stderr.contains("could not read mailbox directory"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn serve_continues_when_only_the_claimed_file_is_gone() {
    let mut serve = RetryServe::start(
        "retry-claim-gone",
        &["m-lost", "m-next"],
        "rm -f \"$1/inbox/claimed/m-lost.json\"",
        |_| {},
    );
    serve.wait_for("the next completion", |s| {
        s.path("inbox/done/m-next.json").exists()
    });
    serve.stop();

    let stderr = serve.stderr();
    assert_eq!(
        stderr.matches("disappeared before completion").count(),
        1,
        "{stderr}"
    );
    assert_eq!(serve.runs(), 2);
}

#[cfg(unix)]
#[test]
fn serve_stop_during_backoff_leaves_the_message_claimed() {
    let mut serve = RetryServe::start("retry-stop", &["m-1"], "", block_outbox);
    serve.wait_for("the failed delivery", |s| {
        s.stderr().contains("mailbox reply delivery failed")
    });
    // `stop` asserts exit 0 within 2 s.
    serve.stop();

    assert!(serve.path("inbox/claimed/m-1.json").exists());
    assert_eq!(count_dir(&serve.path("inbox/done")), 0);
}

#[cfg(unix)]
#[test]
fn serve_once_skips_unreadable_and_fails_on_other_mailbox_errors() {
    let root = TempMailbox::new("retry-once-unreadable");
    let out = retry_serve_command(&root.path, &["m-blocked", "m-ok"], "", |root| {
        set_mode(&root.join("inbox/pending/m-blocked.json"), 0o000);
    })
    .arg("--once")
    .output()
    .expect("run serve --once");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("leaving unreadable mailbox message"),
        "{stderr}"
    );
    assert!(root.path.join("inbox/pending/m-blocked.json").exists());
    assert!(root.path.join("outbox/m-ok.json").exists());

    let root = TempMailbox::new("retry-once-outbox");
    let out = retry_serve_command(&root.path, &["m-1"], "", block_outbox)
        .arg("--once")
        .output()
        .expect("run serve --once");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(!stderr.contains("retrying"), "{stderr}");
    assert!(root.path.join("inbox/claimed/m-1.json").exists());
}

/// `--agent-batch-max 1 --agent-input batch-json` still wraps its single
/// claimed member as a one-element batch, not a bare envelope and not the
/// raw body — `batch-json`'s shape is independent of how many members fill
/// it.
#[cfg(unix)]
#[test]
fn external_agent_serve_batch_json_single_member_is_one_element_batch() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("batch-json-single");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    let captured_stdin = root.path.join("agent-stdin.txt");

    write_stub(
        &stub,
        r#"cat > "$BATON_TEST_STDIN"
printf 'lone reply'"#,
    );

    let request = MessageEnvelope::new(
        "batch-json-single-0",
        "batch-json-single-conv",
        "member-a",
        "worker",
        MessageKind::Request,
        "body",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&inbox, &request).expect("seed pending request");

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--once",
        "--agent-cmd",
        stub.to_str().unwrap(),
        "--agent-batch-max",
        "1",
        "--agent-input",
        "batch-json",
    ]);
    serve
        .env_clear()
        .env("BATON_TEST_STDIN", &captured_stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let out = serve
        .output()
        .expect("run single-member batch-json serve --once");
    assert!(
        out.status.success(),
        "serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdin_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&captured_stdin).expect("read captured stdin"),
    )
    .expect("batch-json stdin parses as JSON");
    let batch = stdin_json["batch"]
        .as_array()
        .expect("stdin is a batch object, not a bare envelope or raw body");
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0]["message_id"], "batch-json-single-0");
}

#[cfg(feature = "local")]
#[test]
fn converse_b_mailbox_drives_multi_turn_against_live_serve() {
    let server = MockServer::spawn_repeating(200, SUCCESS_BODY);
    let root = TempMailbox::new("async");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");

    // Side B: a live `serve` daemon consuming `inbox`, replying into `outbox`,
    // its provider calls answered by the mock. A tight poll keeps the driven
    // turns responsive.
    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "20",
    ]);
    serve.env("ANTHROPIC_API_KEY", "test-key");
    serve.env("ANTHROPIC_BASE_URL", server.base_url());
    serve.env("BATON_MODEL", "model-b");
    serve.env("BATON_TIMEOUT_SECS", "5");
    serve.env_remove("ANTHROPIC_AUTH_TOKEN");
    serve.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    serve.env_remove("BATON_EVENT_LOG");
    serve.stdout(Stdio::null());
    serve.stderr(Stdio::null());
    let mut serve_child = serve.spawn().expect("spawn baton serve");

    // Side A: the in-process participant inside the `converse` process. Delivery
    // to `pending/` does not require the daemon to be up yet — the generous
    // await covers any startup lag — so no explicit readiness handshake.
    let mut converse = Command::new(env!("CARGO_BIN_EXE_baton"));
    converse.args([
        "converse",
        "--seed",
        "kick off",
        "--a-model",
        "model-a",
        "--b-mailbox",
        "--b-inbox",
        inbox.to_str().unwrap(),
        "--b-outbox",
        outbox.to_str().unwrap(),
        "--b-await-ms",
        "10000",
    ]);
    converse.env("ANTHROPIC_API_KEY", "test-key");
    converse.env("ANTHROPIC_BASE_URL", server.base_url());
    converse.env("BATON_MODEL", "claude-test-model");
    converse.env("BATON_TIMEOUT_SECS", "5");
    converse.env("BATON_MAX_TURNS", "2");
    converse.env_remove("ANTHROPIC_AUTH_TOKEN");
    converse.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    converse.env_remove("BATON_TOKEN_BUDGET");
    converse.env_remove("BATON_EVENT_LOG");
    converse.stdout(Stdio::piped());
    converse.stderr(Stdio::piped());

    let out = converse.output().expect("run baton converse");

    // Tear the daemon down cooperatively regardless of the assertions below.
    let _ = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["serve", "--stop", "--inbox", inbox.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = serve_child.wait();

    assert!(
        out.status.success(),
        "converse should exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    // Seed + 2 replies (BATON_MAX_TURNS=2).
    assert_eq!(lines.len(), 3, "seed + 2 reply turns: {stdout}");

    let seed: serde_json::Value = serde_json::from_str(lines[0]).expect("seed is JSON");
    assert_eq!(seed["kind"], "request");
    assert_eq!(seed["from"], "agent-a");
    assert_eq!(seed["to"], "agent-b");

    // Turn 1 is B, answered over the mailbox by the live `serve` peer: a
    // `response` carrying the peer's provider call in-band and correlated to the
    // seed. This is the async round-trip that proves the mailbox-backed
    // participant.
    let reply_b: serde_json::Value = serde_json::from_str(lines[1]).expect("B reply is JSON");
    assert_eq!(reply_b["kind"], "response");
    assert_eq!(reply_b["from"], "agent-b");
    assert_eq!(reply_b["to"], "agent-a");
    assert_eq!(reply_b["body"], "hello from the mock server");
    assert_eq!(
        reply_b["exchange"]["schema"], "baton.exchange/v1",
        "the served peer nests its provider call in-band"
    );
    assert!(
        reply_b["in_reply_to"].is_string(),
        "B's reply links its request"
    );

    // Turn 2 is A (in-process), completing the alternation.
    let reply_a: serde_json::Value = serde_json::from_str(lines[2]).expect("A reply is JSON");
    assert_eq!(reply_a["kind"], "response");
    assert_eq!(reply_a["from"], "agent-a");
    assert_eq!(reply_a["to"], "agent-b");

    // Governance still bounds the driven conversation exactly as in-process.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TurnCap"),
        "stderr names the terminal reason: {stderr}"
    );
}

/// When no `serve` peer ever answers, the mailbox-backed B synthesizes a
/// transport-timeout terminal: the driver stops waiting after `--b-await-ms`
/// and records a `kind:"error"` turn with **no** nested record — distinct in
/// the trail from a peer-delivered error (which nests the peer's call).
#[cfg(feature = "local")]
#[test]
fn converse_b_mailbox_times_out_when_no_peer_answers() {
    let server = MockServer::spawn_repeating(200, SUCCESS_BODY);
    let root = TempMailbox::new("timeout");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    // No `serve` daemon is started, so no reply is ever delivered.

    let mut converse = Command::new(env!("CARGO_BIN_EXE_baton"));
    converse.args([
        "converse",
        "--seed",
        "kick off",
        "--a-model",
        "model-a",
        "--b-mailbox",
        "--b-inbox",
        inbox.to_str().unwrap(),
        "--b-outbox",
        outbox.to_str().unwrap(),
        "--b-await-ms",
        "300",
    ]);
    converse.env("ANTHROPIC_API_KEY", "test-key");
    converse.env("ANTHROPIC_BASE_URL", server.base_url());
    converse.env("BATON_MODEL", "claude-test-model");
    converse.env("BATON_TIMEOUT_SECS", "5");
    converse.env("BATON_MAX_TURNS", "4");
    converse.env_remove("ANTHROPIC_AUTH_TOKEN");
    converse.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    converse.env_remove("BATON_TOKEN_BUDGET");
    converse.env_remove("BATON_EVENT_LOG");
    converse.stdout(Stdio::piped());
    converse.stderr(Stdio::piped());

    let out = converse.output().expect("run baton converse");
    assert!(
        out.status.success(),
        "converse exits 0 even when B times out; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    // Seed + B's synthesized timeout turn — the run ends on the error, well
    // before the turn-cap of 4.
    assert_eq!(lines.len(), 2, "seed + one terminal error turn: {stdout}");

    let reply_b: serde_json::Value = serde_json::from_str(lines[1]).expect("B turn is JSON");
    assert_eq!(reply_b["kind"], "error");
    assert!(
        reply_b["exchange"].is_null(),
        "a driver-timeout nests no provider record (unlike a peer-delivered error)"
    );
    assert!(
        reply_b["body"].as_str().unwrap().contains("timed out"),
        "the timeout turn names the await-timeout: {}",
        reply_b["body"]
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error"),
        "stderr names the terminal reason: {stderr}"
    );
}

/// A `baton converse` run whose side B is the unserved mailbox under `root`, so
/// the first turn stays pending and side A never makes its provider call.
#[cfg(feature = "local")]
fn unserved_b_converse(root: &Path, out: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
    cmd.args(["converse", "--seed", "kick off", "--b-mailbox"]);
    cmd.arg("--b-inbox").arg(root.join("inbox"));
    cmd.arg("--b-outbox").arg(root.join("outbox"));
    cmd.args(["--b-await-ms", "10000"]);
    cmd.arg("--out").arg(out);
    cmd.env("ANTHROPIC_API_KEY", "test-key");
    cmd.env("BATON_MODEL", "claude-test-model");
    cmd.env_remove("ANTHROPIC_AUTH_TOKEN");
    cmd.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    cmd.env_remove("BATON_MAX_TURNS");
    cmd.env_remove("BATON_TOKEN_BUDGET");
    cmd.env_remove("BATON_EVENT_LOG");
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

#[cfg(feature = "local")]
#[test]
fn converse_uncreatable_out_path_asks_nobody() {
    let root = TempMailbox::new("converse-bad-out");

    let out = unserved_b_converse(&root.path, &root.path.join("missing-dir/trail.jsonl"))
        .output()
        .expect("run baton converse");

    assert!(!out.status.success(), "a bad --out path must fail the run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to create --out file"), "{stderr}");
    assert_mailbox_untouched(&root.path.join("inbox"));
}

#[cfg(all(unix, feature = "local"))]
#[test]
fn converse_killed_mid_turn_keeps_the_trail_so_far() {
    let root = TempMailbox::new("converse-killed");
    let trail_path = root.path.join("trail.jsonl");
    let mut converse = KillOnDrop(
        unserved_b_converse(&root.path, &trail_path)
            .spawn()
            .expect("spawn baton converse"),
    );
    wait_for_trail_lines(&trail_path, 1);
    converse.0.kill().expect("kill driver");
    converse.0.wait().expect("reap driver");

    let trail = std::fs::read_to_string(&trail_path).expect("read trail");
    assert_eq!(
        trail_turns(&trail),
        [["request", "agent-a", "agent-b", "kick off"]]
    );
}

/// The operator quickstart (`scripts/quickstart.sh`) runs the full A2A loop
/// with external-agent stubs over `--agent-cmd` — no network, no credential,
/// no provider at all — and exits 0 having written both trails. This keeps
/// the shipped demo artifact CI-covered under the default, harness-only
/// feature set.
///
/// Unix-only: `quickstart.sh` is a bash artifact and the stub agents are
/// `#!/bin/sh` scripts, so the harness assumptions hold on Unix (Linux +
/// macOS) only.
#[cfg(unix)]
#[test]
fn quickstart_script_runs_full_loop() {
    let baton_bin = PathBuf::from(env!("CARGO_BIN_EXE_baton"));
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join("quickstart.sh");

    let run_quickstart = |out_dir: &Path| {
        // The script needs no provider env and strips it itself; remove host
        // leakage anyway so every run is deterministic regardless of the
        // developer's shell.
        Command::new("bash")
            .arg(&script)
            .env("BATON_BIN", &baton_bin)
            .env("QUICKSTART_OUT", out_dir)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("ANTHROPIC_BASE_URL")
            .env_remove("BATON_EVENT_LOG")
            .env_remove("BATON_MODEL")
            .env_remove("BATON_MAX_TURNS")
            .output()
            .expect("run quickstart.sh")
    };

    // Repeat the background startup ordering so a regression cannot pass only
    // because one run happened to schedule `serve` before `send`.
    for attempt in 0..3 {
        let out_dir =
            std::env::temp_dir().join(format!("baton-quickstart-{}-{attempt}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out_dir);
        let out = run_quickstart(&out_dir);

        assert!(
            out.status.success(),
            "quickstart.sh exits 0 on attempt {attempt}; stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );

        // Both trails exist, are non-empty, and the printed paths name them.
        let converse_trail = out_dir.join("converse-trail.jsonl");
        let reply_trail = out_dir.join("serve-send-reply.jsonl");
        for trail in [&converse_trail, &reply_trail] {
            let bytes =
                std::fs::read(trail).unwrap_or_else(|e| panic!("read {}: {e}", trail.display()));
            assert!(!bytes.is_empty(), "{} is non-empty", trail.display());
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("quickstart: serve ready"),
            "stdout records the serve readiness barrier: {stdout}"
        );
        assert!(
            stdout.contains(converse_trail.to_str().unwrap()),
            "stdout names the converse trail path: {stdout}"
        );
        assert!(
            stdout.contains(reply_trail.to_str().unwrap()),
            "stdout names the serve+send reply path: {stdout}"
        );

        // The converse trail carries the seed plus one response per governed
        // turn (the script caps at BATON_MAX_TURNS=3): seed + 3 replies.
        let converse_text = std::fs::read_to_string(&converse_trail).expect("read converse trail");
        let converse_lines: Vec<&str> = converse_text.lines().collect();
        assert_eq!(
            converse_lines.len(),
            4,
            "converse trail is seed + 3 turns: {converse_text}"
        );
        let seed: serde_json::Value =
            serde_json::from_str(converse_lines[0]).expect("seed is one JSON line");
        assert_eq!(seed["kind"], "request");

        // The consumed reply is a well-formed, correlated response envelope;
        // an error envelope must never be accepted as a successful run.
        let reply_line = std::fs::read_to_string(&reply_trail).expect("read reply trail");
        let reply: serde_json::Value =
            serde_json::from_str(reply_line.trim()).expect("reply is one JSON line");
        assert_eq!(reply["kind"], "response");
        assert!(
            reply["in_reply_to"].is_string(),
            "the consumed reply correlates to the sent request"
        );

        let _ = std::fs::remove_dir_all(&out_dir);
    }
}

/// A serve startup failure must stop the quickstart before it posts the first
/// request. The wrapper makes that failure deterministic — every non-`--stop`
/// `serve` invocation exits 42, so the script's first serve (the interviewer
/// ring peer) fails its readiness barrier — while delegating everything else
/// to the real binary, so the test also exercises the script's real process
/// cleanup and captured-stderr path.
#[cfg(unix)]
#[test]
fn quickstart_reports_serve_startup_failure_before_send() {
    let baton_bin = PathBuf::from(env!("CARGO_BIN_EXE_baton"));
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join("quickstart.sh");
    let root = std::env::temp_dir().join(format!(
        "baton-quickstart-startup-failure-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create failure-test root");

    let wrapper = root.join("baton-wrapper.sh");
    std::fs::write(
        &wrapper,
        r##"#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  serve)
    for arg in "$@"; do
      if [[ "$arg" == "--stop" ]]; then
        exec "$REAL_BATON_BIN" "$@"
      fi
    done
    echo "controlled serve failure" >&2
    exit 42
    ;;
  send)
    : > "$SEND_MARKER"
    echo "send invoked unexpectedly" >&2
    exit 43
    ;;
  *)
    exec "$REAL_BATON_BIN" "$@"
    ;;
esac
"##,
    )
    .expect("write baton wrapper");
    let mut permissions = std::fs::metadata(&wrapper)
        .expect("stat baton wrapper")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).expect("make baton wrapper executable");

    let out_dir = root.join("out");
    let send_marker = root.join("send-invoked");
    let out = Command::new("bash")
        .arg(&script)
        .env("BATON_BIN", &wrapper)
        .env("QUICKSTART_OUT", &out_dir)
        .env("REAL_BATON_BIN", &baton_bin)
        .env("SEND_MARKER", &send_marker)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .env_remove("ANTHROPIC_BASE_URL")
        .env_remove("BATON_EVENT_LOG")
        .output()
        .expect("run quickstart startup-failure test");

    assert!(
        !out.status.success(),
        "quickstart rejects failed serve startup"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("serve did not become ready"),
        "stderr names the readiness failure: {stderr}"
    );
    assert!(
        stderr.contains("interviewer"),
        "the failure is the script's first serve (the interviewer ring peer): {stderr}"
    );
    assert!(
        stderr.contains("controlled serve failure"),
        "stderr includes the daemon diagnostic: {stderr}"
    );
    assert!(
        !send_marker.exists(),
        "send is not invoked after serve startup failure"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Linux-only positive coverage for #396. The ordinary integration matrix
/// prints a visible skip when this host policy disables unprivileged user
/// namespaces; the dedicated CI job sets BATON_REQUIRE_PID_ISOLATION=1 and
/// therefore turns the same condition into a failure.
#[cfg(target_os = "linux")]
#[test]
fn service_pid_namespace_isolation() {
    struct ChildGuard(Option<std::process::Child>);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let require = std::env::var("BATON_REQUIRE_PID_ISOLATION").ok().as_deref() == Some("1");
    let probe = Command::new("unshare")
        .args([
            "--user",
            "--map-current-user",
            "--pid",
            "--fork",
            "--mount-proc",
            "--kill-child",
            "true",
        ])
        .status();
    let probe_ok = matches!(probe, Ok(status) if status.success());
    if !probe_ok && !require {
        eprintln!(
            "SKIP service_pid_namespace_isolation: exact unshare PID-namespace probe is unavailable ({probe:?})"
        );
        return;
    }
    assert!(
        probe_ok,
        "BATON_REQUIRE_PID_ISOLATION=1 but exact unshare probe failed: {probe:?}"
    );

    let root = TempMailbox::new("pid-namespace-isolation");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let callback_inbox = root.path.join("callback");
    let ps_file = root.path.join("namespace-ps");
    let kill_file = root.path.join("namespace-kill");
    let session_file = root.path.join("session-id");
    let task_file = root.path.join("task-id");
    let status_file = root.path.join("namespace-status.json");
    let status_err_file = root.path.join("namespace-status.err");
    let task_status_file = root.path.join("namespace-task-status.json");
    let task_status_err_file = root.path.join("namespace-task-status.err");
    let task_cancel_file = root.path.join("namespace-task-cancel");
    let task_cancel_err_file = root.path.join("namespace-task-cancel.err");
    let git_repo = root.path.join("namespace-git-repo");
    let git_file = root.path.join("namespace-git");
    let network_file = root.path.join("namespace-network");
    let child_file = root.path.join("namespace-child");
    let trace_file = root.path.join("namespace-trace");
    let completion_file = root.path.join("namespace-complete");
    let control_str = control.display().to_string();
    let baton_path = env!("CARGO_BIN_EXE_baton");

    let sentinel = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn same-user host sentinel");
    let sentinel_pid = sentinel.id();
    let _sentinel = ChildGuard(Some(sentinel));

    let run = Command::new(baton_path)
        .args(["service", "run", "--control", control_str.as_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn service run");
    let mut run = ChildGuard(Some(run));

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut daemon = None;
    while std::time::Instant::now() < deadline {
        let status = Command::new(baton_path)
            .args(["service", "status", "--control", control_str.as_str()])
            .output()
            .expect("read service status");
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            && json["service_running"] == true
            && json["daemon"].is_object()
        {
            daemon = Some(json["daemon"].clone());
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let daemon = daemon.expect("service run did not publish daemon info");
    assert_eq!(daemon["pid_isolation"], "available");
    assert!(
        daemon["pid_isolation_launcher"]
            .as_str()
            .is_some_and(|path| Path::new(path).is_absolute()),
        "available isolation records an absolute launcher path: {daemon}"
    );
    assert!(daemon["pid_namespace"].is_u64());

    let start = Command::new(baton_path)
        .args([
            "service",
            "start",
            "--control",
            control_str.as_str(),
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "exec 2> \"${18}\"; PS4='+ $(date +%s.%N) '; set -eux; cat >/dev/null; ps -e -o pid=,comm= > \"$1\"; if kill -0 \"$2\" 2>/dev/null; then echo visible > \"$3\"; else echo hidden > \"$3\"; fi; sleep 60 & child=\"$!\"; kill \"$child\" 2>/dev/null || true; wait \"$child\" 2>/dev/null || true; if kill -0 \"$child\" 2>/dev/null; then echo alive > \"${17}\"; else echo gone > \"${17}\"; fi; mkdir -p \"${14}\"; git -C \"${14}\" init -q; git -C \"${14}\" config user.email namespace@example.invalid; git -C \"${14}\" config user.name namespace; printf 'namespace probe\\n' > \"${14}/probe.txt\"; git -C \"${14}\" add probe.txt; git -C \"${14}\" commit -qm namespace-probe; git -C \"${14}\" rev-parse HEAD > \"${15}\"; if timeout --foreground 30s git ls-remote https://github.com/SHUKE-LABS/baton HEAD > \"${16}\" 2>/dev/null; then :; else echo failed > \"${16}\"; fi; while [ ! -s \"$4\" ] || [ ! -s \"$5\" ]; do sleep 0.1; done; session=\"$(cat \"$4\")\"; task=\"$(cat \"$5\")\"; \"$6\" service status --control \"$7\" --session \"$session\" > \"$8\" 2> \"$9\"; \"$6\" task status --control \"$7\" --task \"$task\" > \"${10}\" 2> \"${11}\"; \"$6\" task cancel --control \"$7\" --task \"$task\" > \"${12}\" 2> \"${13}\"; : > \"${19}\"; \"$6\" service stop --control \"$7\" --session \"$session\"",
            "--agent-arg",
            "namespace-agent",
            "--agent-arg",
            ps_file.to_str().unwrap(),
            "--agent-arg",
            &sentinel_pid.to_string(),
            "--agent-arg",
            kill_file.to_str().unwrap(),
            "--agent-arg",
            session_file.to_str().unwrap(),
            "--agent-arg",
            task_file.to_str().unwrap(),
            "--agent-arg",
            baton_path,
            "--agent-arg",
            control_str.as_str(),
            "--agent-arg",
            status_file.to_str().unwrap(),
            "--agent-arg",
            status_err_file.to_str().unwrap(),
            "--agent-arg",
            task_status_file.to_str().unwrap(),
            "--agent-arg",
            task_status_err_file.to_str().unwrap(),
            "--agent-arg",
            task_cancel_file.to_str().unwrap(),
            "--agent-arg",
            task_cancel_err_file.to_str().unwrap(),
            "--agent-arg",
            git_repo.to_str().unwrap(),
            "--agent-arg",
            git_file.to_str().unwrap(),
            "--agent-arg",
            network_file.to_str().unwrap(),
            "--agent-arg",
            child_file.to_str().unwrap(),
            "--agent-arg",
            trace_file.to_str().unwrap(),
            "--agent-arg",
            completion_file.to_str().unwrap(),
        ])
        .output()
        .expect("start isolated session");
    assert!(
        start.status.success(),
        "isolated service start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty());
    std::fs::write(&session_file, &session_id).expect("publish session id to agent");

    let task_start = Command::new(baton_path)
        .args([
            "task",
            "start",
            "--control",
            control_str.as_str(),
            "--session",
            session_id.as_str(),
            "--command",
            "sh",
            "--arg",
            "-c",
            "--arg",
            "exec sleep 600",
            "--max-duration-ms",
            "600000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("start host task");
    assert!(
        task_start.status.success(),
        "host task start failed: {}",
        String::from_utf8_lossy(&task_start.stderr)
    );
    let task_id = String::from_utf8_lossy(&task_start.stdout)
        .trim()
        .to_string();
    assert!(!task_id.is_empty());
    std::fs::write(&task_file, &task_id).expect("publish task id to agent");

    let record_path = control.join("sessions").join(format!("{session_id}.json"));
    let record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&record_path).expect("read isolated session record"),
    )
    .expect("decode isolated session record");
    let session_pid = record["pid"].as_u64().expect("session host pid") as u32;

    let request = MessageEnvelope::new(
        "pid-namespace-m1",
        "pid-namespace-conv",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "inspect the process boundary",
        1_700_000_000_000,
    );
    baton::mailbox::deliver_to(&inbox, &request).expect("deliver isolation probe request");

    let session_stderr_file = control
        .join("sessions")
        .join(&session_id)
        .join("stderr.log");
    let read_diagnostic_file = |path: &Path| {
        std::fs::read_to_string(path)
            .map(|contents| {
                if contents.is_empty() {
                    "<empty>".to_string()
                } else {
                    contents
                }
            })
            .unwrap_or_else(|err| format!("<unavailable: {err}>"))
    };
    let isolation_diagnostic = |reason: &str| {
        format!(
            "{reason}\nagent trace ({trace_file:?}):\n{}\nsession stderr ({session_stderr_file:?}):\n{}\nservice status stderr ({status_err_file:?}):\n{}\ntask status stderr ({task_status_err_file:?}):\n{}\ntask cancel stderr ({task_cancel_err_file:?}):\n{}",
            read_diagnostic_file(&trace_file),
            read_diagnostic_file(&session_stderr_file),
            read_diagnostic_file(&status_err_file),
            read_diagnostic_file(&task_status_err_file),
            read_diagnostic_file(&task_cancel_err_file),
        )
    };

    // The probe includes a bounded network check and up to CONTROL_AWAIT_MS for
    // each namespace-side control request; keep those tails out of a short
    // marker deadline so a slow but healthy host produces evidence, not a
    // misleading "status did not return" failure.
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    while std::time::Instant::now() < deadline
        && (!ps_file.is_file()
            || !kill_file.is_file()
            || !status_file.is_file()
            || !task_status_file.is_file()
            || !task_cancel_file.is_file()
            || !git_file.is_file()
            || !network_file.is_file()
            || !child_file.is_file()
            || !trace_file.is_file()
            || !completion_file.is_file())
    {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        ps_file.is_file()
            && kill_file.is_file()
            && status_file.is_file()
            && task_status_file.is_file()
            && task_cancel_file.is_file()
            && git_file.is_file()
            && network_file.is_file()
            && child_file.is_file()
            && trace_file.is_file()
            && completion_file.is_file(),
        "{}",
        isolation_diagnostic("isolated agent did not complete the namespace probe")
    );
    let git_revision = std::fs::read_to_string(&git_file).expect("read namespace git revision");
    assert_eq!(git_revision.trim().len(), 40, "namespace git commit exists");
    assert!(
        std::fs::read_to_string(&network_file)
            .expect("read namespace network result")
            .lines()
            .any(|line| line.split_whitespace().count() >= 2),
        "namespace git-over-https network probe returned no ref"
    );
    assert_eq!(
        std::fs::read_to_string(&child_file)
            .expect("read namespace child-kill result")
            .trim(),
        "gone",
        "agent can kill its own child"
    );
    let ps = std::fs::read_to_string(&ps_file).expect("read namespace ps snapshot");
    assert!(
        !ps.lines()
            .filter_map(|line| line.split_whitespace().next())
            .any(|pid| pid == sentinel_pid.to_string()),
        "namespace ps exposed host sentinel {sentinel_pid}: {ps}"
    );
    assert_eq!(
        std::fs::read_to_string(&kill_file)
            .expect("read kill-0 result")
            .trim(),
        "hidden"
    );
    assert!(
        std::fs::read_to_string(&status_err_file)
            .expect("read proxied status stderr")
            .is_empty()
    );
    assert!(
        std::fs::read_to_string(&task_status_err_file)
            .expect("read proxied task status stderr")
            .is_empty()
    );
    assert!(
        std::fs::read_to_string(&task_cancel_err_file)
            .expect("read proxied task cancel stderr")
            .is_empty()
    );

    let namespace_status: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&status_file).expect("read proxied namespace status"),
    )
    .expect("proxied namespace status is JSON");
    assert_eq!(namespace_status["service_running"], true);
    assert_eq!(namespace_status["daemon"]["pid_isolation"], "available");
    assert_eq!(namespace_status["sessions"][0]["id"], session_id);
    assert_eq!(namespace_status["sessions"][0]["liveness"], "live");

    let namespace_task_status_json =
        std::fs::read_to_string(&task_status_file).expect("read proxied task status");
    let namespace_task_status: serde_json::Value =
        serde_json::from_str(&namespace_task_status_json).expect("proxied task status is JSON");
    assert_eq!(namespace_task_status["tasks"][0]["id"], task_id);
    let host_task_status = Command::new(baton_path)
        .args([
            "task",
            "status",
            "--control",
            control_str.as_str(),
            "--task",
            task_id.as_str(),
        ])
        .output()
        .expect("read host-side task status");
    let host_task_status_stdout = String::from_utf8_lossy(&host_task_status.stdout);
    let host_task_status_stderr = String::from_utf8_lossy(&host_task_status.stderr);
    assert_eq!(
        namespace_task_status["tasks"][0]["liveness"],
        "live",
        "proxied task status JSON:\n{namespace_task_status_json}\nhost-side task status (exit {:?}):\n{host_task_status_stdout}\nhost-side task status stderr:\n{host_task_status_stderr}\n{}",
        host_task_status.status,
        isolation_diagnostic("proxied task status reported a non-live task")
    );
    let task_cancel_output =
        std::fs::read_to_string(&task_cancel_file).expect("read proxied task cancel");
    assert!(
        task_cancel_output.contains("cancelled task"),
        "proxied task cancel output:\n{task_cancel_output}\n{}",
        isolation_diagnostic("proxied task cancel did not report a cancellation")
    );

    let task_deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut task_cancelled = false;
    while std::time::Instant::now() < task_deadline {
        let status = Command::new(baton_path)
            .args([
                "task",
                "status",
                "--control",
                control_str.as_str(),
                "--task",
                task_id.as_str(),
            ])
            .output()
            .expect("read cancelled task status");
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            && json["tasks"][0]["state"] == "cancelled"
        {
            task_cancelled = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        task_cancelled,
        "{}",
        isolation_diagnostic("host task did not reach cancelled state")
    );

    let stop_deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < stop_deadline && process_is_live(session_pid) {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !process_is_live(session_pid),
        "{}",
        isolation_diagnostic("proxied self-stop left the host session leader alive")
    );
    let group_scan = Command::new("ps")
        .args(["-eo", "pid=,pgid=,state="])
        .output()
        .expect("scan stopped session process group");
    let live_group_member = String::from_utf8_lossy(&group_scan.stdout)
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields.len() == 3).then_some(fields)
        })
        .any(|fields| fields[1] == session_pid.to_string() && !fields[2].starts_with('Z'));
    assert!(
        !live_group_member,
        "stopped session process group still has a live member"
    );

    // A fresh isolated session exercises the separate --force path. The
    // outer unshare PID is still corroborated, so the host can signal its
    // process group and prove that no namespace member survives.
    let force_marker = root.path.join("force-agent-started");
    let force_inbox = root.path.join("force-inbox");
    let force_outbox = root.path.join("force-outbox");
    let force_start = Command::new(baton_path)
        .args([
            "service",
            "start",
            "--control",
            control_str.as_str(),
            "--inbox",
            force_inbox.to_str().unwrap(),
            "--outbox",
            force_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "echo started > \"$1\"; cat >/dev/null; sleep 60",
            "--agent-arg",
            "force-agent",
            "--agent-arg",
            force_marker.to_str().unwrap(),
        ])
        .output()
        .expect("start force-stop session");
    assert!(
        force_start.status.success(),
        "force service start failed: {}",
        String::from_utf8_lossy(&force_start.stderr)
    );
    let force_session = String::from_utf8_lossy(&force_start.stdout)
        .trim()
        .to_string();
    baton::mailbox::deliver_to(
        &force_inbox,
        &MessageEnvelope::new(
            "pid-namespace-force-m1",
            "pid-namespace-force-conv",
            "agent-a",
            "agent-b",
            MessageKind::Request,
            "hold for force stop",
            1_700_000_000_001,
        ),
    )
    .expect("deliver force-stop request");
    let force_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < force_deadline && !force_marker.is_file() {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        force_marker.is_file(),
        "force-stop session did not enter agent"
    );
    let force_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            control
                .join("sessions")
                .join(format!("{force_session}.json")),
        )
        .expect("read force-stop record"),
    )
    .expect("decode force-stop record");
    let force_pid = force_record["pid"].as_u64().expect("force session pid") as u32;
    let force_stop = Command::new(baton_path)
        .args([
            "service",
            "stop",
            "--control",
            control_str.as_str(),
            "--session",
            force_session.as_str(),
            "--force",
        ])
        .output()
        .expect("force-stop isolated session");
    assert!(
        force_stop.status.success(),
        "force service stop failed: {}",
        String::from_utf8_lossy(&force_stop.stderr)
    );
    let force_reap_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < force_reap_deadline && process_is_live(force_pid) {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !process_is_live(force_pid),
        "force stop left session leader alive"
    );
    let force_group_scan = Command::new("ps")
        .args(["-eo", "pid=,pgid=,state="])
        .output()
        .expect("scan force-stopped process group");
    let force_group_live = String::from_utf8_lossy(&force_group_scan.stdout)
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields.len() == 3).then_some(fields)
        })
        .any(|fields| fields[1] == force_pid.to_string() && !fields[2].starts_with('Z'));
    assert!(
        !force_group_live,
        "force stop left a live process-group member"
    );

    let teardown = Command::new(baton_path)
        .args(["service", "teardown", "--control", control_str.as_str()])
        .output()
        .expect("tear down isolation service");
    assert!(
        teardown.status.success(),
        "isolation teardown failed: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run.0.as_mut().expect("service child exists").wait();
    assert!(run_status.expect("wait for service run").success());
    run.0 = None;
}

// ---------------------------------------------------------------------------
// N-party `baton converse-ring` over a static routing registry.
//
// The registry maps each participant name to its `{inbox, outbox}` pair; the
// ring driver resolves every roster name at startup and builds one live,
// mailbox-backed peer per member. Here three independent `baton serve` daemons
// (alice / bob / carol) answer over their own mailboxes, each backed by its own
// external-agent stub script — the harness-only path, with no provider
// involved. This is the end-to-end proof that the registry wires an N-party
// round-robin conversation.
// ---------------------------------------------------------------------------

/// Writes an executable shell stub that discards its stdin request and prints
/// a fixed `reply` body — a minimal external agent for `serve --agent-cmd`.
#[cfg(unix)]
fn write_reply_stub(path: &Path, reply: &str) {
    std::fs::write(
        path,
        format!(
            r#"#!/bin/sh
set -eu
cat > /dev/null
printf '%s' '{reply}'
"#
        ),
    )
    .expect("write agent stub");
    let mut permissions = std::fs::metadata(path)
        .expect("stat agent stub")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("make agent stub executable");
}

/// Spawns a `baton serve` daemon for one ring member, consuming `<root>/inbox`
/// and replying into `<root>/outbox`, answered by the external-agent `stub`.
#[cfg(unix)]
fn spawn_ring_serve(member_root: &Path, stub: &Path) -> std::process::Child {
    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        member_root.join("inbox").to_str().unwrap(),
        "--outbox",
        member_root.join("outbox").to_str().unwrap(),
        "--poll-ms",
        "20",
        "--agent-cmd",
        stub.to_str().unwrap(),
    ]);
    serve.env_remove("BATON_EVENT_LOG");
    serve.stdout(Stdio::null());
    serve.stderr(Stdio::null());
    serve.spawn().expect("spawn baton serve")
}

/// Cooperatively stops the `serve` daemon consuming `<root>/inbox`.
#[cfg(unix)]
fn stop_ring_serve(member_root: &Path) {
    let _ = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "serve",
            "--stop",
            "--inbox",
            member_root.join("inbox").to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Writes a registry giving each of `names` the mailbox pair `<root>/<name>/`
/// `{inbox,outbox}`, returning its path.
fn write_ring_registry(root: &Path, names: &[&str]) -> PathBuf {
    let participants: serde_json::Map<String, serde_json::Value> = names
        .iter()
        .map(|name| {
            let home = root.join(name);
            let pair = serde_json::json!({
                "inbox": home.join("inbox").to_string_lossy(),
                "outbox": home.join("outbox").to_string_lossy(),
            });
            (name.to_string(), pair)
        })
        .collect();
    let path = root.join("registry.json");
    let registry = serde_json::json!({ "participants": participants });
    std::fs::write(&path, registry.to_string()).expect("write registry");
    path
}

/// A `baton converse-ring` run over `roster`, capped at `max_turns`, with both
/// output streams piped.
fn ring_command(registry: &Path, roster: &str, max_turns: usize) -> Command {
    let mut ring = Command::new(env!("CARGO_BIN_EXE_baton"));
    ring.arg("converse-ring").arg("--registry").arg(registry);
    ring.args(["--roster", roster, "--seed", "kick off"]);
    ring.args(["--await-ms", "10000"]);
    ring.env("BATON_MAX_TURNS", max_turns.to_string());
    ring.env_remove("BATON_TOKEN_BUDGET");
    ring.env_remove("BATON_EVENT_LOG");
    ring.stdout(Stdio::piped());
    ring.stderr(Stdio::piped());
    ring
}

/// The run-independent part of each trail line: ids and timestamps differ
/// between runs. Panics on a line that is not complete JSON.
#[cfg(unix)]
fn trail_turns(trail: &str) -> Vec<[String; 4]> {
    trail
        .lines()
        .map(|line| {
            let envelope: serde_json::Value = serde_json::from_str(line).expect("line is JSON");
            ["kind", "from", "to", "body"].map(|key| envelope[key].as_str().unwrap().to_string())
        })
        .collect()
}

/// Asserts no message ever reached the mailbox at `inbox`. A missing stage
/// directory counts as empty; delivery is what creates it.
fn assert_mailbox_untouched(inbox: &Path) {
    for stage in ["pending", "claimed", "done"] {
        let entries = std::fs::read_dir(inbox.join(stage)).map_or(0, |dir| dir.count());
        assert_eq!(entries, 0, "{stage}/ of {} must be empty", inbox.display());
    }
}

/// Kills its child when dropped, so a failed assertion leaves no process behind.
#[cfg(unix)]
struct KillOnDrop(Child);

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits until the trail at `path` holds `count` complete lines.
#[cfg(unix)]
fn wait_for_trail_lines(path: &Path, count: usize) {
    let deadline = integration_test_deadline();
    loop {
        let trail = std::fs::read_to_string(path).unwrap_or_default();
        if trail.matches('\n').count() >= count {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "trail never reached {count} lines: {trail:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn converse_ring_uncreatable_out_path_reaches_no_peer() {
    let root = TempMailbox::new("ring-bad-out");
    let names = ["alice", "bob", "carol"];
    let registry = write_ring_registry(&root.path, &names);

    let out = ring_command(&registry, "alice,bob,carol", 3)
        .arg("--out")
        .arg(root.path.join("missing-dir/trail.jsonl"))
        .output()
        .expect("run baton converse-ring");

    assert!(!out.status.success(), "a bad --out path must fail the run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to create --out file"), "{stderr}");
    for name in names {
        assert_mailbox_untouched(&root.path.join(name).join("inbox"));
    }
}

#[test]
fn converse_ring_startup_errors_leave_existing_out_file_unchanged() {
    let root = TempMailbox::new("ring-keep-out");
    let registry = write_ring_registry(&root.path, &["alice", "bob"]);
    let trail_path = root.path.join("trail.jsonl");
    std::fs::write(&trail_path, "earlier trail\n").expect("write earlier trail");

    for (registry, roster) in [
        (registry, "alice,ghost"),
        (root.path.join("no-such-registry.json"), "alice,bob"),
    ] {
        let out = ring_command(&registry, roster, 2)
            .arg("--out")
            .arg(&trail_path)
            .output()
            .expect("run baton converse-ring");
        assert!(!out.status.success(), "{roster} must fail at startup");
        assert_eq!(
            std::fs::read_to_string(&trail_path).expect("read earlier trail"),
            "earlier trail\n"
        );
    }
}

/// Only bob is served, so the second turn stays pending on carol: the seed and
/// bob's reply are already on disk and survive killing the driver there.
#[cfg(unix)]
#[test]
fn converse_ring_killed_mid_turn_keeps_finished_turns() {
    let root = TempMailbox::new("ring-killed");
    let registry = write_ring_registry(&root.path, &["alice", "bob", "carol"]);
    let bob = root.path.join("bob");
    std::fs::create_dir_all(&bob).expect("create bob dir");
    let stub = bob.join("agent-stub");
    write_reply_stub(&stub, "ack from bob");
    let _bob_serve = KillOnDrop(spawn_ring_serve(&bob, &stub));

    let trail_path = root.path.join("trail.jsonl");
    let mut ring = KillOnDrop(
        ring_command(&registry, "alice,bob,carol", 3)
            .arg("--out")
            .arg(&trail_path)
            .spawn()
            .expect("spawn baton converse-ring"),
    );
    wait_for_trail_lines(&trail_path, 2);
    assert!(
        ring.0.try_wait().expect("poll driver").is_none(),
        "the driver is still waiting on carol"
    );
    ring.0.kill().expect("kill driver");
    ring.0.wait().expect("reap driver");

    let trail = std::fs::read_to_string(&trail_path).expect("read trail");
    let expected = [
        ["request", "alice", "bob", "kick off"],
        ["response", "bob", "alice", "ack from bob"],
    ];
    assert_eq!(trail_turns(&trail), expected);
}

/// Stdout closes after the seed and before bob can answer, so recording bob's
/// reply fails: the run ends there and carol is never asked.
#[cfg(unix)]
#[test]
fn converse_ring_failed_write_stops_before_the_next_peer() {
    let root = TempMailbox::new("ring-write-fail");
    let registry = write_ring_registry(&root.path, &["alice", "bob", "carol"]);
    let bob = root.path.join("bob");
    std::fs::create_dir_all(&bob).expect("create bob dir");
    let stub = bob.join("agent-stub");
    write_reply_stub(&stub, "ack from bob");

    let stderr_path = root.path.join("ring.stderr");
    let mut ring = KillOnDrop(
        ring_command(&registry, "alice,bob,carol", 3)
            .stderr(File::create(&stderr_path).expect("create stderr capture"))
            .spawn()
            .expect("spawn baton converse-ring"),
    );
    let mut stdout = BufReader::new(ring.0.stdout.take().expect("piped stdout"));
    let mut seed = String::new();
    stdout.read_line(&mut seed).expect("read seed line");
    assert_eq!(
        trail_turns(&seed),
        [["request", "alice", "bob", "kick off"]]
    );
    drop(stdout);

    let _bob_serve = KillOnDrop(spawn_ring_serve(&bob, &stub));
    let status = wait_child_bounded(
        &mut ring.0,
        "ring-write-fail",
        Duration::from_secs(10),
        None,
    );

    let stderr = std::fs::read_to_string(&stderr_path).expect("read stderr capture");
    assert!(!status.success(), "a failed write must fail the run");
    assert!(
        stderr.contains("failed to write the conversation trail"),
        "{stderr}"
    );
    assert!(!stderr.contains("conversation ended"), "{stderr}");
    assert_mailbox_untouched(&root.path.join("carol/inbox"));
}

#[cfg(unix)]
#[test]
fn converse_ring_drives_three_live_serve_peers() {
    let root = TempMailbox::new("ring");
    let alice = root.path.join("alice");
    let bob = root.path.join("bob");
    let carol = root.path.join("carol");
    std::fs::create_dir_all(&alice).expect("create alice dir");
    std::fs::create_dir_all(&bob).expect("create bob dir");
    std::fs::create_dir_all(&carol).expect("create carol dir");

    let alice_stub = alice.join("agent-stub");
    let bob_stub = bob.join("agent-stub");
    let carol_stub = carol.join("agent-stub");
    write_reply_stub(&alice_stub, "ack from alice");
    write_reply_stub(&bob_stub, "ack from bob");
    write_reply_stub(&carol_stub, "ack from carol");

    let registry_path = write_ring_registry(&root.path, &["alice", "bob", "carol"]);

    // Three independent peers; each is a full `baton serve` daemon.
    let mut alice_child = spawn_ring_serve(&alice, &alice_stub);
    let mut bob_child = spawn_ring_serve(&bob, &bob_stub);
    let mut carol_child = spawn_ring_serve(&carol, &carol_stub);

    // The driver itself runs no provider call, but `Governance::from_lookup`
    // reads the turn-cap; three turns visit bob, carol, then alice (the wrap).
    let out = ring_command(&registry_path, "alice,bob,carol", 3)
        .output()
        .expect("run baton converse-ring");
    let trail_path = root.path.join("trail.jsonl");
    let out_file_run = ring_command(&registry_path, "alice,bob,carol", 3)
        .arg("--out")
        .arg(&trail_path)
        .output()
        .expect("run baton converse-ring --out");

    // Tear all three peers down regardless of the assertions below.
    stop_ring_serve(&alice);
    stop_ring_serve(&bob);
    stop_ring_serve(&carol);
    let _ = alice_child.wait();
    let _ = bob_child.wait();
    let _ = carol_child.wait();

    assert!(
        out.status.success(),
        "converse-ring should exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    // Seed + 3 reply turns (BATON_MAX_TURNS=3).
    assert_eq!(lines.len(), 4, "seed + 3 reply turns: {stdout}");

    let seed: serde_json::Value = serde_json::from_str(lines[0]).expect("seed is JSON");
    assert_eq!(seed["kind"], "request");
    assert_eq!(seed["from"], "alice", "seed is addressed from roster[0]");
    assert_eq!(seed["to"], "bob", "seed is addressed to roster[1]");

    // Round-robin order: each reply's authoritative speaker (`from`) advances by
    // ring position — bob, carol, then alice on the wrap. Each reply's body is
    // its stub's fixed text, proving the external-agent participant (not a
    // provider call) answered.
    let speakers: Vec<String> = lines[1..]
        .iter()
        .map(|line| {
            let reply: serde_json::Value = serde_json::from_str(line).expect("reply is JSON");
            assert_eq!(reply["kind"], "response", "each peer answers: {line}");
            let from = reply["from"].as_str().unwrap().to_string();
            assert_eq!(
                reply["body"],
                format!("ack from {from}"),
                "the peer's own stub answered: {line}"
            );
            from
        })
        .collect();
    assert_eq!(
        speakers,
        vec!["bob".to_string(), "carol".to_string(), "alice".to_string()],
        "round-robin visits the ring in order, wrapping past roster[0]"
    );

    // `--out` receives the same envelopes in the same order, and stdout nothing.
    assert!(
        out_file_run.status.success(),
        "converse-ring --out should exit 0; stderr: {}",
        String::from_utf8_lossy(&out_file_run.stderr)
    );
    assert!(out_file_run.stdout.is_empty());
    let trail = std::fs::read_to_string(&trail_path).expect("read --out trail");
    assert_eq!(trail_turns(&trail), trail_turns(&stdout));

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("TurnCap"),
        "stderr names the terminal reason: {stderr}"
    );
}

#[test]
fn converse_ring_unknown_roster_name_is_startup_error() {
    // A roster name absent from the registry must fail fast at startup — before
    // any turn runs and without needing a live peer.
    let root = TempMailbox::new("ring-unknown");
    let registry_json = serde_json::json!({
        "participants": {
            "alice": {
                "inbox": root.path.join("alice/inbox").to_string_lossy(),
                "outbox": root.path.join("alice/outbox").to_string_lossy(),
            },
            "bob": {
                "inbox": root.path.join("bob/inbox").to_string_lossy(),
                "outbox": root.path.join("bob/outbox").to_string_lossy(),
            },
        },
    });
    let registry_path = root.path.join("registry.json");
    std::fs::write(
        &registry_path,
        serde_json::to_string(&registry_json).expect("serialize registry"),
    )
    .expect("write registry");

    let mut ring = Command::new(env!("CARGO_BIN_EXE_baton"));
    ring.args([
        "converse-ring",
        "--registry",
        registry_path.to_str().unwrap(),
        "--roster",
        "alice,bob,ghost",
        "--seed",
        "kick off",
    ]);
    ring.env_remove("BATON_EVENT_LOG");
    ring.stdout(Stdio::piped());
    ring.stderr(Stdio::piped());

    let out = ring.output().expect("run baton converse-ring");
    assert!(
        !out.status.success(),
        "an unknown roster name is a startup error (non-zero exit)"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("ghost"),
        "the error names the unroutable participant: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "no trail is written when startup fails: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Reads a process's parent PID through the portable Unix `ps` interface.
#[cfg(unix)]
fn read_ppid(pid: u32) -> Option<u32> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "ppid="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// A Unix process sample used to classify a cleanup timeout.
#[cfg(unix)]
#[derive(Debug, Clone, Default)]
struct ProcessObservation {
    state: Option<String>,
    start_key: Option<String>,
}

/// Captures both the process state and its start identity so a timeout can
/// distinguish a live original process from a zombie or a reused PID.
#[cfg(unix)]
fn process_observation(pid: u32) -> ProcessObservation {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return ProcessObservation::default();
        };
        let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            return ProcessObservation::default();
        };
        let fields: Vec<&str> = after_comm.split_whitespace().collect();
        ProcessObservation {
            state: fields.first().map(|state| (*state).to_string()),
            // `/proc/<pid>/stat` field 22 is index 19 after the comm field.
            start_key: fields.get(19).map(|key| (*key).to_string()),
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let Ok(output) = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "state=,lstart="])
            .env("LC_ALL", "C")
            .env("LC_TIME", "C")
            .env("TZ", "UTC")
            .output()
        else {
            return ProcessObservation::default();
        };
        if !output.status.success() {
            return ProcessObservation::default();
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let fields: Vec<&str> = stdout.split_whitespace().collect();
        ProcessObservation {
            state: fields.first().map(|state| (*state).to_string()),
            start_key: (fields.len() > 1).then(|| fields[1..].join(" ")),
        }
    }
}

/// Reports whether a Unix process is still running rather than a zombie.
#[cfg(unix)]
fn process_is_live(pid: u32) -> bool {
    let Ok(output) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "state="])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .chars()
        .next()
        .is_some_and(|state| state != 'Z')
}

/// Reads Linux's NUL-separated argv snapshot so liveness tests can assert
/// that a shell task really did exec-replace its command line.
#[cfg(target_os = "linux")]
fn read_proc_cmdline(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut argv = Vec::new();
    for value in bytes
        .split(|byte| *byte == 0)
        .filter(|value| !value.is_empty())
    {
        argv.push(std::str::from_utf8(value).ok()?.to_string());
    }
    (!argv.is_empty()).then_some(argv)
}

/// Reads macOS's untruncated command column so liveness tests assert the
/// exact suffix used by the session argv corroborator.
#[cfg(target_os = "macos")]
fn read_ps_command(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .env("LC_ALL", "C")
        .env("LC_TIME", "C")
        .env("TZ", "UTC")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8(output.stdout)
            .ok()?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Reads macOS's human-readable process start key under a caller-selected
/// time zone, for constructing a v0.2.1-shaped legacy record.
#[cfg(target_os = "macos")]
fn read_ps_lstart(pid: u32, timezone: &str) -> Option<String> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env("LC_ALL", "C")
        .env("LC_TIME", "C")
        .env("TZ", timezone)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8(output.stdout)
            .ok()?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Issue #147 regression: macOS `ps` start keys must remain stable when the
/// supervisor records a session under one environment and later CLI probes
/// run under another. The test covers status, stop, and teardown, including
/// the process cleanup that depends on a live-session match.
#[cfg(target_os = "macos")]
#[test]
fn service_liveness_keys_ignore_supervisor_and_client_environment() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service-macos-liveness");
    let control = root.path.join("control");
    let first_inbox = root.path.join("first-inbox");
    let first_outbox = root.path.join("first-outbox");
    let first_agent_started = root.path.join("first-agent-started");
    let second_inbox = root.path.join("second-inbox");
    let second_outbox = root.path.join("second-outbox");
    let second_agent_started = root.path.join("second-agent-started");
    let control_str = control.to_str().unwrap().to_string();

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str.as_str()]);
    run.env("LC_ALL", "C");
    run.env("LC_TIME", "C");
    run.env("TZ", "UTC");
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn macOS service run");

    let cli = |args: &[String]| {
        Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(args)
            .env("LC_ALL", "POSIX")
            .env("LC_TIME", "POSIX")
            .env("TZ", "Pacific/Auckland")
            .output()
            .expect("run macOS service client")
    };

    let status_args = vec![
        "service".to_string(),
        "status".to_string(),
        "--control".to_string(),
        control_str.clone(),
    ];
    let mut live_status_json: Option<serde_json::Value> = None;
    for _ in 0..100 {
        let status = cli(&status_args);
        if status.status.success() {
            let json: serde_json::Value =
                serde_json::from_slice(&status.stdout).expect("live status is JSON");
            // `service_running:true` can be observed before `run_service`
            // finishes writing `service.info.json` (the lock is taken first);
            // keep polling through that startup race until `daemon` itself
            // is populated, not just liveness.
            if json["service_running"] == true && json["daemon"].is_object() {
                live_status_json = Some(json);
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    let live_status_json =
        live_status_json.expect("macOS service run did not report a live daemon identity in time");
    // Canonicalize only the test's own expected literal, to absorb macOS's
    // `/tmp` -> `/private/tmp` symlink in `CARGO_BIN_EXE_baton`'s path — the
    // production `daemon.exe` value itself must stay exactly what the
    // running process's own `current_exe()` reported, uncanonicalized, per
    // the unnormalized-path contract.
    let expected_exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_baton"))
        .expect("canonicalize CARGO_BIN_EXE_baton");
    let actual_exe = std::path::PathBuf::from(
        live_status_json["daemon"]["exe"]
            .as_str()
            .expect("live status reports daemon.exe"),
    );
    assert_eq!(
        actual_exe, expected_exe,
        "live daemon.exe must resolve to the spawned baton binary"
    );
    assert_eq!(
        live_status_json["daemon"]["version"],
        format!("baton {}", env!("CARGO_PKG_VERSION")),
        "live daemon.version must match the crate's own version"
    );

    let start_args = vec![
        "service".to_string(),
        "start".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--inbox".to_string(),
        first_inbox.display().to_string(),
        "--outbox".to_string(),
        first_outbox.display().to_string(),
        "--poll-ms".to_string(),
        "20".to_string(),
        "--agent-cmd".to_string(),
        "sh".to_string(),
        "--agent-arg".to_string(),
        "-c".to_string(),
        "--agent-arg".to_string(),
        "cat >/dev/null; touch \"$1\"; sleep 30".to_string(),
        "--agent-arg".to_string(),
        "macos-liveness-agent".to_string(),
        "--agent-arg".to_string(),
        first_agent_started.display().to_string(),
    ];
    let start = cli(&start_args);
    assert!(
        start.status.success(),
        "first service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let first_session = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(
        !first_session.is_empty(),
        "first service start prints a session id"
    );

    let first_request = MessageEnvelope::new(
        "macos-liveness-first-m1",
        "macos-liveness-first-conv",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hold the first session",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&first_inbox, &first_request).expect("deliver first in-flight request");
    let mut first_in_flight = false;
    for _ in 0..100 {
        if first_agent_started.is_file() {
            first_in_flight = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        first_in_flight,
        "first session did not enter its long-running agent turn"
    );

    let first_status_args = vec![
        "service".to_string(),
        "status".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--session".to_string(),
        first_session.clone(),
    ];
    let first_status = cli(&first_status_args);
    assert!(
        first_status.status.success(),
        "cross-environment service status should exit 0; stderr: {}",
        String::from_utf8_lossy(&first_status.stderr)
    );
    let first_status_json: serde_json::Value =
        serde_json::from_slice(&first_status.stdout).expect("first status is JSON");
    assert_eq!(
        first_status_json["sessions"][0]["live"], true,
        "cross-environment status recognizes the recorded session"
    );
    assert_eq!(first_status_json["sessions"][0]["liveness"], "live");
    let first_pid = first_status_json["sessions"][0]["pid"]
        .as_u64()
        .expect("first session pid") as u32;
    let first_actual_command = read_ps_command(first_pid).expect("read macOS session command");
    let first_expected_command = format!(
        "serve --inbox {} --outbox {} --poll-ms 20 --agent-cmd sh --agent-arg -c --agent-arg cat >/dev/null; touch \"$1\"; sleep 30 --agent-arg macos-liveness-agent --agent-arg {}",
        first_inbox.display(),
        first_outbox.display(),
        first_agent_started.display(),
    );
    assert!(
        first_actual_command.ends_with(&first_expected_command),
        "macOS ps command must expose the session argv suffix; observed {first_actual_command:?}"
    );

    let stop_args = vec![
        "service".to_string(),
        "stop".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--session".to_string(),
        first_session,
    ];
    let stop = cli(&stop_args);
    assert!(
        stop.status.success(),
        "cross-environment service stop should exit 0; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let mut first_stopped = false;
    for _ in 0..160 {
        if !process_is_live(first_pid) {
            first_stopped = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        first_stopped,
        "cross-environment service stop must terminate the managed process"
    );

    let second_start_args = vec![
        "service".to_string(),
        "start".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--inbox".to_string(),
        second_inbox.display().to_string(),
        "--outbox".to_string(),
        second_outbox.display().to_string(),
        "--poll-ms".to_string(),
        "20".to_string(),
        "--agent-cmd".to_string(),
        "sh".to_string(),
        "--agent-arg".to_string(),
        "-c".to_string(),
        "--agent-arg".to_string(),
        "cat >/dev/null; touch \"$1\"; sleep 30".to_string(),
        "--agent-arg".to_string(),
        "macos-liveness-agent".to_string(),
        "--agent-arg".to_string(),
        second_agent_started.display().to_string(),
    ];
    let second_start = cli(&second_start_args);
    assert!(
        second_start.status.success(),
        "second service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&second_start.stderr)
    );
    let second_session = String::from_utf8_lossy(&second_start.stdout)
        .trim()
        .to_string();
    assert!(
        !second_session.is_empty(),
        "second service start prints a session id"
    );

    let second_request = MessageEnvelope::new(
        "macos-liveness-second-m1",
        "macos-liveness-second-conv",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hold the second session",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&second_inbox, &second_request).expect("deliver second in-flight request");
    let mut second_in_flight = false;
    for _ in 0..100 {
        if second_agent_started.is_file() {
            second_in_flight = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        second_in_flight,
        "second session did not enter its long-running agent turn"
    );

    let second_status_args = vec![
        "service".to_string(),
        "status".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--session".to_string(),
        second_session,
    ];
    let second_status = cli(&second_status_args);
    assert!(
        second_status.status.success(),
        "second cross-environment status should exit 0; stderr: {}",
        String::from_utf8_lossy(&second_status.stderr)
    );
    let second_status_json: serde_json::Value =
        serde_json::from_slice(&second_status.stdout).expect("second status is JSON");
    assert_eq!(
        second_status_json["sessions"][0]["live"], true,
        "cross-environment status recognizes the second session"
    );
    assert_eq!(second_status_json["sessions"][0]["liveness"], "live");
    let second_pid = second_status_json["sessions"][0]["pid"]
        .as_u64()
        .expect("second session pid") as u32;

    let teardown_args = vec![
        "service".to_string(),
        "teardown".to_string(),
        "--control".to_string(),
        control_str.clone(),
    ];
    let teardown = cli(&teardown_args);
    assert!(
        teardown.status.success(),
        "cross-environment service teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("macOS service run exits");
    assert!(
        run_status.success(),
        "macOS service run exits 0 on teardown"
    );

    let mut second_stopped = false;
    for _ in 0..160 {
        if !process_is_live(second_pid) {
            second_stopped = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        second_stopped,
        "cross-environment service teardown must terminate the managed process"
    );

    let final_status = cli(&status_args);
    assert!(
        final_status.status.success(),
        "final cross-environment service status should exit 0; stderr: {}",
        String::from_utf8_lossy(&final_status.stderr)
    );
    let final_json: serde_json::Value =
        serde_json::from_slice(&final_status.stdout).expect("final status is JSON");
    assert_eq!(final_json["service_running"], false);
    assert!(
        final_json.get("daemon").is_none(),
        "teardown must clear the daemon identity from a subsequent status"
    );
    assert!(
        final_json["sessions"].as_array().unwrap().is_empty(),
        "cross-environment teardown removes every session record"
    );
    let session_records = std::fs::read_dir(control.join("sessions"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry.path().extension().and_then(|ext| ext.to_str()) == Some("json")
                })
                .count()
        })
        .unwrap_or(0);
    assert_eq!(session_records, 0, "teardown removes every session record");
}

/// Issue #355 regression: a no-deadline external-agent session
/// (`--agent-timeout-ms 0`) parked in an in-flight turn is terminated and
/// reaped — session process *and* agent child — by `service stop`, whose
/// bounded grace escalates to a process-group signal that reaches the whole
/// session tree. Direct `baton serve --stop` stays sentinel-only between
/// messages; the service-managed stop path is what owns forceful teardown.
#[cfg(unix)]
#[test]
fn service_stop_reaps_a_no_deadline_in_flight_agent_tree() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service-no-deadline-stop");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let agent_pid_file = root.path.join("agent-pid");
    let control_str = control.to_str().unwrap().to_string();

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str.as_str()]);
    run.env_remove("BATON_EVENT_LOG");
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn baton service run");

    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str.as_str()])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    // `--agent-timeout-ms 0` is the no-deadline mode: the turn below sleeps
    // far past any bounded default and must survive until the stop, never
    // dying into a synthesized timeout error. The stub records its own pid so
    // the agent child's reaping is observable.
    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str.as_str(),
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-timeout-ms",
            "0",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; echo $$ > \"$1\"; sleep 30",
            "--agent-arg",
            "no-deadline-agent",
            "--agent-arg",
            agent_pid_file.to_str().unwrap(),
        ])
        .output()
        .expect("run baton service start");
    assert!(
        start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let request = MessageEnvelope::new(
        "svc-no-deadline-m1",
        "conv-svc-no-deadline",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hold this turn",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&inbox, &request).expect("deliver the in-flight session request");
    let mut in_flight = false;
    for _ in 0..100 {
        if agent_pid_file.is_file() {
            in_flight = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        in_flight,
        "session did not enter its in-flight no-deadline agent turn"
    );
    let agent_pid: u32 = std::fs::read_to_string(&agent_pid_file)
        .expect("read agent pid file")
        .trim()
        .parse()
        .expect("agent pid is a number");
    assert!(
        process_is_live(agent_pid),
        "the no-deadline agent child is running"
    );

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str.as_str(),
            "--session",
            &session_id,
        ])
        .output()
        .expect("run baton service status");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    let session_pid = status_json["sessions"][0]["pid"]
        .as_u64()
        .expect("session pid") as u32;
    assert!(process_is_live(session_pid), "the serve session is running");

    let stop = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "stop",
            "--control",
            control_str.as_str(),
            "--session",
            &session_id,
        ])
        .output()
        .expect("run baton service stop");
    assert!(
        stop.status.success(),
        "service stop should exit 0; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );

    // The stop ladder is STOP_GRACE_MS + KILL_GRACE_MS (7s) worst case; poll
    // past it with margin so the cooperative grace is observed to escalate.
    let mut reaped = false;
    for _ in 0..240 {
        if !process_is_live(session_pid) && !process_is_live(agent_pid) {
            reaped = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        reaped,
        "service stop must reap the session and the no-deadline agent child"
    );

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "status", "--control", control_str.as_str()])
        .output()
        .expect("run baton service status after stop");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    assert_eq!(
        status_json["sessions"].as_array().unwrap().len(),
        0,
        "service stop removes the stopped session record"
    );

    let _ = run_child.kill();
    let _ = run_child.wait();
    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "teardown",
            "--control",
            control_str.as_str(),
            "--force",
        ])
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
}

/// Issue #335 regression: a Unix `service run` launched from an absolute
/// executable path keeps accepting `service start` after that path's file is
/// atomically replaced in place (e.g. `cargo install` or a systemd-managed
/// upgrade) — `spawn_serve_child` retries with the process's own immutable
/// launch identity (`argv[0]`) once `current_exe()` resolves to the
/// since-deleted inode, and the fresh session is recorded and live.
#[cfg(target_os = "linux")]
#[test]
fn service_start_recovers_after_absolute_path_binary_replacement() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service-exe-replace-absolute");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let agent_started = root.path.join("agent-started");
    let control_str = control.to_str().unwrap().to_string();

    let bin_path = root.path.join("baton-under-test");
    copy_executable_in_child(Path::new(env!("CARGO_BIN_EXE_baton")), &bin_path);

    let wait_for_live = || {
        let deadline = integration_test_deadline();
        loop {
            if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str.as_str()])
                .output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "baton service run did not report live in time"
            );
            thread::sleep(Duration::from_millis(50));
        }
    };

    let mut run = Command::new(&bin_path);
    run.args(["service", "run", "--control", control_str.as_str()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run
        .spawn()
        .expect("spawn baton service run from an absolute path");
    wait_for_live();

    // Atomically replace the running binary: copy to a sibling temp name,
    // then rename over the original path. The resident process keeps its
    // already-open executable alive, but a fresh `current_exe()` now
    // resolves to the since-unlinked (deleted) inode.
    let replacement = root.path.join("baton-under-test.replacement");
    copy_executable_in_child(Path::new(env!("CARGO_BIN_EXE_baton")), &replacement);
    std::fs::rename(&replacement, &bin_path).expect("atomically replace the running binary");

    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str.as_str(),
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; touch \"$1\"; sleep 30",
            "--agent-arg",
            "exe-replace-absolute-agent",
            "--agent-arg",
            agent_started.to_str().unwrap(),
        ])
        .output()
        .expect("start session after binary replacement");
    assert!(
        start.status.success(),
        "service start should exit 0 after the running binary was replaced; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let request = MessageEnvelope::new(
        "exe-replace-absolute-m1",
        "exe-replace-absolute-conv",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hold the post-replacement session",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&inbox, &request).expect("deliver post-replacement request");
    let ready_deadline = integration_test_deadline();
    while !agent_started.exists() && std::time::Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        agent_started.exists(),
        "the post-replacement session must reach its agent turn"
    );

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str.as_str(),
            "--session",
            session_id.as_str(),
        ])
        .output()
        .expect("read post-replacement session status");
    assert!(status.status.success(), "service status should exit 0");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    assert_eq!(
        status_json["sessions"][0]["live"], true,
        "the post-replacement session is recorded and live"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str.as_str()])
        .output()
        .expect("tear down after binary replacement");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Issue #335 regression: a bare `baton service run` (resolved through the
/// inherited `PATH` at launch — the non-managed-install counterpart of the
/// absolute-path case above) recovers the same way through a fresh `PATH`
/// lookup when its own binary is replaced, and reports the actionable
/// diagnostic — naming the stale executable and the recovery command, with
/// no session record created — when no resolution succeeds at all.
#[cfg(target_os = "linux")]
#[test]
fn service_start_recovers_after_bare_invocation_binary_replacement() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service-exe-replace-bare");
    let control = root.path.join("control");
    let first_inbox = root.path.join("first-inbox");
    let first_outbox = root.path.join("first-outbox");
    let second_inbox = root.path.join("second-inbox");
    let second_outbox = root.path.join("second-outbox");
    let agent_started = root.path.join("agent-started");
    let path_dir = root.path.join("bin");
    std::fs::create_dir_all(&path_dir).expect("create PATH directory");
    let bin_path = path_dir.join("baton");
    copy_executable_in_child(Path::new(env!("CARGO_BIN_EXE_baton")), &bin_path);
    let control_str = control.to_str().unwrap().to_string();

    // Deliberately not chaining onto the ambient `$PATH`: a dev machine or
    // CI runner may have its own real `baton` install further down that
    // path, which would mask the "nothing resolves" branch this test
    // exercises once the local copy is removed.
    let inherited_path = format!("{}:/usr/bin:/bin", path_dir.display());

    let wait_for_live = || {
        let deadline = integration_test_deadline();
        loop {
            if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str.as_str()])
                .output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "baton service run did not report live in time"
            );
            thread::sleep(Duration::from_millis(50));
        }
    };

    let mut run = Command::new("baton");
    run.env("PATH", &inherited_path);
    run.args(["service", "run", "--control", control_str.as_str()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run
        .spawn()
        .expect("spawn baton service run via a bare PATH lookup");
    wait_for_live();

    // Replace the PATH-resolved binary the same way as the absolute-path
    // case. The resident process's own `argv[0]` is the bare name "baton",
    // so recovery must go through a fresh `PATH` lookup at spawn time.
    let replacement = path_dir.join("baton.replacement");
    copy_executable_in_child(Path::new(env!("CARGO_BIN_EXE_baton")), &replacement);
    std::fs::rename(&replacement, &bin_path).expect("atomically replace the PATH binary");

    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str.as_str(),
            "--inbox",
            first_inbox.to_str().unwrap(),
            "--outbox",
            first_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; touch \"$1\"; sleep 30",
            "--agent-arg",
            "exe-replace-bare-agent",
            "--agent-arg",
            agent_started.to_str().unwrap(),
        ])
        .output()
        .expect("start session after PATH binary replacement");
    assert!(
        start.status.success(),
        "service start should exit 0 after the PATH-resolved binary was replaced; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let request = MessageEnvelope::new(
        "exe-replace-bare-m1",
        "exe-replace-bare-conv",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hold the PATH-recovered session",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&first_inbox, &request).expect("deliver PATH-recovered request");
    let ready_deadline = integration_test_deadline();
    while !agent_started.exists() && std::time::Instant::now() < ready_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        agent_started.exists(),
        "the PATH-recovered session must reach its agent turn"
    );

    let first_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str.as_str(),
            "--session",
            session_id.as_str(),
        ])
        .output()
        .expect("read PATH-recovered session status");
    assert!(
        first_status.status.success(),
        "service status should exit 0"
    );
    let first_status_json: serde_json::Value =
        serde_json::from_slice(&first_status.stdout).expect("status is JSON");
    assert_eq!(
        first_status_json["sessions"][0]["live"], true,
        "the PATH-recovered session is recorded and live"
    );

    // Remove the PATH-resolved binary entirely: neither the stale
    // `current_exe()` path nor a fresh `PATH` lookup for "baton" can resolve
    // anything now.
    std::fs::remove_file(&bin_path).expect("remove the PATH binary entirely");

    let failed_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str.as_str(),
            "--inbox",
            second_inbox.to_str().unwrap(),
            "--outbox",
            second_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; sleep 30",
        ])
        .output()
        .expect("attempt a start with no resolvable executable");
    assert!(
        !failed_start.status.success(),
        "service start must fail when no executable can be resolved"
    );
    let failed_message = format!(
        "{}{}",
        String::from_utf8_lossy(&failed_start.stdout),
        String::from_utf8_lossy(&failed_start.stderr)
    );
    assert!(
        failed_message.contains(bin_path.to_str().unwrap()),
        "failure names the stale executable path: {failed_message}"
    );
    assert!(
        failed_message.contains("restart the baton service"),
        "failure names the recovery command: {failed_message}"
    );

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "status", "--control", control_str.as_str()])
        .output()
        .expect("read status after the failed start");
    assert!(status.status.success(), "service status should exit 0");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    assert_eq!(
        status_json["sessions"].as_array().unwrap().len(),
        1,
        "the failed start request must not create a new session record"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str.as_str()])
        .output()
        .expect("tear down after the failed start");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Issue #154 regression: v0.2.1-shaped macOS records remain live across a
/// supervisor restart even when their time-zone-rendered `started_at` keys no
/// longer match the canonical probe. Session liveness uses argv, task
/// liveness uses its persisted spawn instant, and ordinary cleanup can then
/// stop and remove both records without rewriting them.
#[cfg(target_os = "macos")]
#[test]
fn service_stops_legacy_macos_start_epoch_records() {
    let root = TempMailbox::new("service-macos-legacy-start-epoch");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let control_str = control.to_str().unwrap().to_string();

    let spawn_run = || {
        let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
        run.args(["service", "run", "--control", control_str.as_str()]);
        run.stdout(Stdio::null());
        run.stderr(Stdio::null());
        run.spawn().expect("spawn macOS service run")
    };
    let wait_for_service = || {
        for _ in 0..200 {
            let status = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str.as_str()])
                .output()
                .expect("read service status");
            if status.status.success()
                && String::from_utf8_lossy(&status.stdout).contains("\"service_running\":true")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("macOS service run did not report live in time");
    };
    let run_cli = |args: &[String]| {
        Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(args)
            .output()
            .expect("run baton CLI")
    };

    let mut run = spawn_run();
    wait_for_service();

    let start_args = vec![
        "service".to_string(),
        "start".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--inbox".to_string(),
        session_inbox.display().to_string(),
        "--outbox".to_string(),
        session_outbox.display().to_string(),
        "--poll-ms".to_string(),
        "20".to_string(),
        "--agent-cmd".to_string(),
        "sh".to_string(),
        "--agent-arg".to_string(),
        "-c".to_string(),
        "--agent-arg".to_string(),
        "sleep 30".to_string(),
    ];
    let session_start = run_cli(&start_args);
    assert!(
        session_start.status.success(),
        "legacy session start should succeed; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let task_start_args = vec![
        "task".to_string(),
        "start".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--session".to_string(),
        session_id.clone(),
        "--command".to_string(),
        "sh".to_string(),
        "--arg".to_string(),
        "-c".to_string(),
        "--arg".to_string(),
        "exec sleep 30".to_string(),
        "--max-duration-ms".to_string(),
        "60000".to_string(),
        "--callback-inbox".to_string(),
        callback_inbox.display().to_string(),
    ];
    let task_start = run_cli(&task_start_args);
    assert!(
        task_start.status.success(),
        "legacy task start should succeed; stderr: {}",
        String::from_utf8_lossy(&task_start.stderr)
    );
    let task_id = String::from_utf8_lossy(&task_start.stdout)
        .trim()
        .to_string();
    assert!(!task_id.is_empty(), "task start prints a task id");

    let session_status_args = vec![
        "service".to_string(),
        "status".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--session".to_string(),
        session_id.clone(),
    ];
    let task_status_args = vec![
        "task".to_string(),
        "status".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--task".to_string(),
        task_id.clone(),
    ];
    let mut session_pid = None;
    let mut task_pid = None;
    let deadline = integration_test_deadline();
    while std::time::Instant::now() < deadline && (session_pid.is_none() || task_pid.is_none()) {
        let session_status = run_cli(&session_status_args);
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&session_status.stdout) {
            session_pid = json["sessions"][0]["pid"].as_u64().map(|pid| pid as u32);
        }
        let task_status = run_cli(&task_status_args);
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&task_status.stdout) {
            task_pid = json["tasks"][0]["pid"].as_u64().map(|pid| pid as u32);
        }
        thread::sleep(Duration::from_millis(20));
    }
    let session_pid = session_pid.expect("session status reports a PID");
    let task_pid = task_pid.expect("task status reports a PID");

    let session_record_path = control.join("sessions").join(format!("{session_id}.json"));
    let task_record_path = control.join("tasks").join(format!("{task_id}.json"));
    let session_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&session_record_path).expect("read new session record"),
    )
    .expect("decode new session record");
    let task_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&task_record_path).expect("read new task record"),
    )
    .expect("decode new task record");
    assert!(
        session_record["start_epoch_secs"].is_number(),
        "new session records carry the epoch marker"
    );
    assert!(
        task_record["start_epoch_secs"].is_number(),
        "new task records carry the epoch marker"
    );

    let canonical_session_key =
        read_ps_lstart(session_pid, "UTC").expect("read canonical session key");
    let legacy_session_key =
        read_ps_lstart(session_pid, "Pacific/Auckland").expect("read legacy session key");
    let canonical_task_key = read_ps_lstart(task_pid, "UTC").expect("read canonical task key");
    let legacy_task_key =
        read_ps_lstart(task_pid, "Pacific/Auckland").expect("read legacy task key");
    assert_ne!(
        legacy_session_key, canonical_session_key,
        "legacy session key differs from the canonical key"
    );
    assert_ne!(
        legacy_task_key, canonical_task_key,
        "legacy task key differs from the canonical key"
    );

    let mut epoch_only_session = session_record.clone();
    epoch_only_session["started_at"] = serde_json::Value::String("not-the-current-key".to_string());
    std::fs::write(
        &session_record_path,
        serde_json::to_string(&epoch_only_session).expect("encode epoch-only session record"),
    )
    .expect("write epoch-only session record");
    let mut epoch_only_task = task_record.clone();
    epoch_only_task["started_at"] = serde_json::Value::String("not-the-current-key".to_string());
    std::fs::write(
        &task_record_path,
        serde_json::to_string(&epoch_only_task).expect("encode epoch-only task record"),
    )
    .expect("write epoch-only task record");
    let epoch_only_session_status = run_cli(&session_status_args);
    let epoch_only_session_json: serde_json::Value =
        serde_json::from_slice(&epoch_only_session_status.stdout)
            .expect("epoch-only session status is JSON");
    assert_eq!(epoch_only_session_json["sessions"][0]["liveness"], "live");
    let epoch_only_task_status = run_cli(&task_status_args);
    let epoch_only_task_json: serde_json::Value =
        serde_json::from_slice(&epoch_only_task_status.stdout)
            .expect("epoch-only task status is JSON");
    assert_eq!(epoch_only_task_json["tasks"][0]["liveness"], "live");

    let mut legacy_session_record = session_record;
    legacy_session_record["started_at"] = serde_json::Value::String(legacy_session_key);
    legacy_session_record
        .as_object_mut()
        .expect("session record is an object")
        .remove("start_epoch_secs");
    std::fs::write(
        &session_record_path,
        serde_json::to_string(&legacy_session_record).expect("encode legacy session record"),
    )
    .expect("write legacy session record");

    let mut legacy_task_record = task_record;
    legacy_task_record["started_at"] = serde_json::Value::String(legacy_task_key);
    legacy_task_record
        .as_object_mut()
        .expect("task record is an object")
        .remove("start_epoch_secs");
    std::fs::write(
        &task_record_path,
        serde_json::to_string(&legacy_task_record).expect("encode legacy task record"),
    )
    .expect("write legacy task record");

    let status = run_cli(&session_status_args);
    assert!(status.status.success(), "legacy service status succeeds");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("legacy service status is JSON");
    assert_eq!(status_json["sessions"][0]["live"], true);
    assert_eq!(status_json["sessions"][0]["liveness"], "live");
    let task_status = run_cli(&task_status_args);
    assert!(task_status.status.success(), "legacy task status succeeds");
    let task_status_json: serde_json::Value =
        serde_json::from_slice(&task_status.stdout).expect("legacy task status is JSON");
    assert_eq!(task_status_json["tasks"][0]["live"], true);
    assert_eq!(task_status_json["tasks"][0]["liveness"], "live");
    let status_session_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&session_record_path).expect("read legacy session after status"),
    )
    .expect("decode legacy session after status");
    let status_task_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&task_record_path).expect("read legacy task after status"),
    )
    .expect("decode legacy task after status");
    assert!(
        !status_session_record
            .as_object()
            .expect("session status record is an object")
            .contains_key("start_epoch_secs"),
        "service status does not rewrite the session record"
    );
    assert!(
        !status_task_record
            .as_object()
            .expect("task status record is an object")
            .contains_key("start_epoch_secs"),
        "task status does not rewrite the task record"
    );

    run.kill().expect("kill initial service supervisor");
    let _ = run.wait();
    let mut restarted = spawn_run();
    wait_for_service();

    let mut rehydrated_live = false;
    let deadline = integration_test_deadline();
    while std::time::Instant::now() < deadline {
        let task_status = run_cli(&task_status_args);
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&task_status.stdout)
            && json["tasks"][0]["live"] == true
            && json["tasks"][0]["liveness"] == "live"
        {
            rehydrated_live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        rehydrated_live,
        "legacy task remains live after rehydration"
    );
    assert!(
        process_is_live(task_pid),
        "rehydrated task process remains live"
    );

    let stop_args = vec![
        "service".to_string(),
        "stop".to_string(),
        "--control".to_string(),
        control_str.clone(),
        "--session".to_string(),
        session_id,
    ];
    let stop = run_cli(&stop_args);
    assert!(
        stop.status.success(),
        "legacy service stop succeeds; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let deadline = integration_test_deadline();
    while (process_is_live(session_pid) || process_is_live(task_pid))
        && std::time::Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !process_is_live(session_pid),
        "legacy session process is stopped"
    );
    assert!(!process_is_live(task_pid), "legacy task process is stopped");
    assert!(
        !session_record_path.is_file(),
        "stopped session record is removed"
    );
    assert!(
        !task_record_path.is_file(),
        "stopped task record is removed"
    );

    let teardown_args = vec![
        "service".to_string(),
        "teardown".to_string(),
        "--control".to_string(),
        control_str,
    ];
    let teardown = run_cli(&teardown_args);
    assert!(
        teardown.status.success(),
        "legacy service teardown succeeds; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    assert!(
        restarted
            .wait()
            .expect("wait for restarted service")
            .success(),
        "restarted service exits cleanly on teardown"
    );
}

/// Issue #158 regression: a rehydrated Linux task whose durable start key is
/// absent must not be finalized as failed merely because bash has
/// exec-replaced its argv. The fixture asserts the actual `/proc` command line,
/// survives a supervisor restart, preserves the unresolved record through
/// ordinary teardown, and removes it only through the explicit force path —
/// which, with no start key to prove the process, drops the record without
/// signalling it (#382).
#[cfg(target_os = "linux")]
#[test]
fn service_rehydrated_exec_replaced_task_without_start_key_is_unresolved() {
    let root = TempMailbox::new("service-linux-unresolved-task");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let task_ready = root.path.join("task-ready");
    let task_command = format!("touch {}; exec sleep 30", task_ready.display());
    let control_str = control.to_str().unwrap().to_string();

    let spawn_run = || {
        let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
        run.args(["service", "run", "--control", control_str.as_str()]);
        run.stdout(Stdio::null());
        run.stderr(Stdio::null());
        run.spawn().expect("spawn baton service run")
    };
    let wait_for_service = || {
        for _ in 0..200 {
            if let Ok(status) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str.as_str()])
                .output()
                && status.status.success()
                && String::from_utf8_lossy(&status.stdout).contains("\"service_running\":true")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("baton service run did not report live in time");
    };

    let mut run = spawn_run();
    wait_for_service();

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str.as_str(),
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; sleep 30",
        ])
        .output()
        .expect("run baton service start");
    assert!(
        session_start.status.success(),
        "service start should succeed; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str.as_str(),
            "--session",
            session_id.as_str(),
            "--command",
            "bash",
            "--arg",
            "-c",
            "--arg",
            task_command.as_str(),
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .current_dir(&root.path)
        .output()
        .expect("run baton task start");
    assert!(
        task_start.status.success(),
        "task start should succeed; stderr: {}",
        String::from_utf8_lossy(&task_start.stderr)
    );
    let task_id = String::from_utf8_lossy(&task_start.stdout)
        .trim()
        .to_string();
    assert!(!task_id.is_empty(), "task start prints a task id");

    let task_status_args = [
        "task",
        "status",
        "--control",
        control_str.as_str(),
        "--task",
        task_id.as_str(),
    ];
    let mut task_pid = None;
    let deadline = integration_test_deadline();
    let mut observed_argv = None;
    while std::time::Instant::now() < deadline {
        if let Some(argv) = read_proc_cmdline(task_pid.unwrap_or(0))
            && argv.iter().any(|arg| arg == "sleep")
        {
            observed_argv = Some(argv);
            break;
        }
        let status = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(task_status_args)
            .output()
            .expect("read task status");
        if status.status.success()
            && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            && let Some(pid) = json["tasks"][0]["pid"].as_u64()
        {
            task_pid = Some(pid as u32);
        }
        thread::sleep(Duration::from_millis(20));
    }
    let task_pid = task_pid.expect("task status reports a PID");
    let actual_argv = observed_argv
        .or_else(|| read_proc_cmdline(task_pid))
        .expect("read exec-replaced task argv");
    assert!(
        actual_argv.iter().any(|arg| arg == "sleep"),
        "bash task must exec-replace its argv; observed {actual_argv:?}"
    );
    assert_ne!(
        actual_argv,
        vec!["bash".to_string(), "-c".to_string(), task_command.clone()],
        "the fixture must exercise argv replacement rather than a no-op shell"
    );

    run.kill().expect("kill first service supervisor");
    let _ = run.wait();

    let task_record_path = control.join("tasks").join(format!("{task_id}.json"));
    let mut task_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&task_record_path).expect("read task record"),
    )
    .expect("decode task record");
    task_record["started_at"] = serde_json::Value::Null;
    std::fs::write(
        &task_record_path,
        serde_json::to_string(&task_record).expect("encode legacy task record"),
    )
    .expect("write legacy task record");

    let mut restarted = spawn_run();
    wait_for_service();

    let mut unresolved_status = None;
    let deadline = integration_test_deadline();
    while std::time::Instant::now() < deadline {
        let status = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(task_status_args)
            .output()
            .expect("read rehydrated task status");
        if status.status.success()
            && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            && json["tasks"][0]["liveness"] == "unresolved"
        {
            unresolved_status = Some(json);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let unresolved_status = unresolved_status.expect("rehydrated task remains unresolved");
    assert_eq!(unresolved_status["tasks"][0]["live"], false);
    assert_eq!(unresolved_status["tasks"][0]["state"], "running");
    assert!(
        process_is_live(task_pid),
        "unresolved task process survives restart"
    );

    restarted.kill().expect("kill second service supervisor");
    let _ = restarted.wait();

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str.as_str()])
        .output()
        .expect("run ordinary service teardown");
    assert!(
        !teardown.status.success(),
        "ordinary teardown reports unresolved residue; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    assert!(
        task_record_path.is_file(),
        "ordinary teardown preserves task record"
    );

    let forced = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "teardown",
            "--control",
            control_str.as_str(),
            "--force",
        ])
        .output()
        .expect("run forced service teardown");
    let forced_stderr = String::from_utf8_lossy(&forced.stderr);
    assert!(
        forced.status.success(),
        "forced teardown removes unresolved residue; stderr: {forced_stderr}"
    );
    assert!(
        !task_record_path.is_file(),
        "forced teardown removes the unresolved task record"
    );
    assert!(
        forced_stderr.contains(&format!("pid={task_pid}"))
            && forced_stderr.contains("not signalled; record dropped"),
        "forced teardown reports the unsignalled drop; stderr: {forced_stderr}"
    );
    assert!(
        process_is_live(task_pid),
        "forced teardown never signals a task whose identity is unresolved"
    );
    let _ = Command::new("kill")
        .args(["-KILL", &task_pid.to_string()])
        .status();
}

/// Issue #109 AC #5 (orphan-survival regression): a session started through
/// `baton service start` is spawned as a **direct child of the long-lived
/// `baton service run`**, not of the short-lived `service start` client that
/// submitted it — so it survives that client's exit (and could never have
/// been taken down by a kill of the client's process tree, since it was never
/// part of it). Unix-only: the parentage proof uses the Unix `ps` interface.
#[cfg(unix)]
#[test]
fn service_session_survives_submitting_client_and_is_owned_by_run() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    write_reply_stub(&stub, "hello from the agent stub");

    // The long-lived supervisor.
    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn baton service run");
    let run_pid = run_child.id();

    let control_str = control.to_str().unwrap();

    // Wait for `Run` to acquire its control lock: `Start` fails fast rather
    // than waiting when no live service is found yet.
    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    // The short-lived submitting client: it starts the session and has fully
    // exited (`.output()` waits for it) by the time this call returns — there
    // is no lingering process tree behind it to kill.
    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            stub.to_str().unwrap(),
        ])
        .output()
        .expect("run baton service start");
    assert!(
        start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    // Structural proof: the session's real PID's parent is `service run`,
    // never the already-exited `service start` client.
    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str,
            "--session",
            &session_id,
        ])
        .output()
        .expect("run baton service status");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    let sessions = status_json["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 1, "status reports the started session");
    assert_eq!(sessions[0]["live"], true, "the session reads as live");
    let serve_pid = sessions[0]["pid"].as_u64().expect("pid") as u32;
    let ppid = read_ppid(serve_pid).expect("the serve session has a PPid");
    assert_eq!(
        ppid, run_pid,
        "the serve session's parent is the live `service run`, not the exited submitter"
    );

    // Functional proof: a message delivered after the submitter is long gone
    // is still consumed by the still-running, service-owned session.
    let request = MessageEnvelope::new(
        "svc-m1",
        "conv-svc",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hello",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&inbox, &request).expect("deliver to the live session's inbox");
    let mut reply = None;
    for _ in 0..100 {
        if let Ok(Some(envelope)) = mailbox::try_claim_response(&outbox, "svc-m1") {
            reply = Some(envelope);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let reply = reply.expect("the still-running session answers a message from a later sender");
    assert_eq!(reply.body, "hello from the agent stub");

    // Teardown reaps the session and stops `Run` cooperatively; wait it out.
    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Issue #380: `service start --agent-batch-max 3 --agent-input batch-json`
/// persists both options into the session spec and reconstructs them in the
/// supervised child's argv, so a service-managed session batches exactly like
/// a direct `baton serve` — three seeded pending requests produce one agent
/// invocation whose stdin is a three-element ordered batch-json payload, three
/// correlated replies, and empty `pending/` + `claimed/` at the end.
#[cfg(unix)]
#[test]
fn service_start_forwards_batching_options() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service-batching");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    let invocation_count = root.path.join("invocation-count.txt");
    let captured_stdin = root.path.join("agent-stdin.txt");

    write_stub(
        &stub,
        r#"cat > "$BATON_TEST_STDIN"
printf 'x' >> "$BATON_TEST_COUNT"
printf 'batched reply'"#,
    );

    // Seed all three pending envelopes before the session is admitted: a
    // live daemon may poll at any moment, so delivering after `service start`
    // could let it claim a partial batch and legitimately split the
    // invocation count.
    let members = ["member-a", "member-b", "member-c"];
    for (index, from) in members.iter().enumerate() {
        let request = MessageEnvelope::new(
            format!("svc-batch-{index}"),
            "svc-batch-conv",
            *from,
            "worker",
            MessageKind::Request,
            format!("body from {from}"),
            1_700_000_000_000 + index as u64,
        );
        mailbox::deliver_to(&inbox, &request).expect("seed pending request");
        thread::sleep(Duration::from_millis(5));
    }

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    // The supervised serve child inherits `run`'s environment, so the stub's
    // capture variables ride on the supervisor, not the start client.
    run.env("BATON_TEST_STDIN", &captured_stdin);
    run.env("BATON_TEST_COUNT", &invocation_count);
    let mut run_child = run.spawn().expect("spawn baton service run");

    let control_str = control.to_str().unwrap();
    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            stub.to_str().unwrap(),
            "--agent-batch-max",
            "3",
            "--agent-input",
            "batch-json",
        ])
        .output()
        .expect("run baton service start");
    assert!(
        start.status.success(),
        "service start should accept the batching options; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let mut replies = None;
    for _ in 0..200 {
        // The outbox directory only appears with the first reply.
        if !outbox.is_dir() {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        let found = read_outbox_by_in_reply_to(&outbox);
        if found.len() == members.len() {
            replies = Some(found);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let replies = replies.expect("the service-managed session answers every batched member");

    assert_eq!(
        std::fs::read_to_string(&invocation_count).expect("read invocation count"),
        "x",
        "3 pending under --agent-batch-max 3 must claim into exactly one invocation"
    );

    let stdin_raw = std::fs::read_to_string(&captured_stdin).expect("read captured stdin");
    let stdin_json: serde_json::Value =
        serde_json::from_str(&stdin_raw).expect("batch-json stdin parses as JSON");
    let batch = stdin_json["batch"]
        .as_array()
        .expect("stdin has a batch array");
    assert_eq!(batch.len(), 3, "batch carries every claimed member");
    let seen_ids: Vec<&str> = batch
        .iter()
        .map(|entry| entry["message_id"].as_str().expect("member has message_id"))
        .collect();
    assert_eq!(
        seen_ids,
        vec!["svc-batch-0", "svc-batch-1", "svc-batch-2"],
        "batch-json stdin preserves claim order (oldest first)"
    );

    for (index, from) in members.iter().enumerate() {
        let reply = replies
            .get(&format!("svc-batch-{index}"))
            .unwrap_or_else(|| panic!("missing reply correlated to svc-batch-{index}"));
        assert_eq!(reply["kind"], "response");
        assert_eq!(reply["body"], "batched reply");
        assert_eq!(
            reply["to"], *from,
            "reply routes back to its own originator"
        );
    }

    assert_eq!(count_dir(&inbox.join("pending")), 0);
    assert_eq!(count_dir(&inbox.join("claimed")), 0);
    assert_eq!(count_dir(&inbox.join("done")), 3);

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Issue #196 regression: a service-owned session keeps a durable stderr log
/// and exposes its path through `service status`, so warnings from malformed
/// mailbox messages remain inspectable after the message is moved to `done/`.
#[cfg(unix)]
#[test]
fn service_session_captures_daemon_stderr_in_status_path() {
    let root = TempMailbox::new("service-session-stderr");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let control_str = control.to_str().unwrap();

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn baton service run");

    let mut live = false;
    for _ in 0..100 {
        if let Ok(status) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && status.status.success()
            && String::from_utf8_lossy(&status.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null",
        ])
        .output()
        .expect("run baton service start");
    assert!(
        start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let pending = inbox.join("pending");
    let mut inbox_ready = false;
    for _ in 0..100 {
        if pending.is_dir() {
            inbox_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(inbox_ready, "the session creates its mailbox");

    let malformed = pending.join("malformed.json");
    std::fs::write(&malformed, b"not a message envelope").expect("write malformed mailbox message");
    let done = inbox.join("done").join("malformed.json");
    let mut dropped = false;
    for _ in 0..100 {
        if done.is_file() {
            dropped = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(dropped, "the daemon moves the malformed message to done");

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str,
            "--session",
            &session_id,
        ])
        .output()
        .expect("run baton service status");
    assert!(
        status.status.success(),
        "service status should exit 0; stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    let session = &status_json["sessions"][0];
    let stderr_path = session["stderr_path"]
        .as_str()
        .expect("status exposes the session stderr path");
    let expected_stderr = control
        .join("sessions")
        .join(&session_id)
        .join("stderr.log");
    assert_eq!(
        Path::new(stderr_path),
        expected_stderr.as_path(),
        "status exposes the per-session stderr log"
    );
    let stderr = std::fs::read_to_string(stderr_path).expect("read session stderr log");
    assert!(
        stderr.contains("warning: dropping unparseable mailbox message")
            && stderr.contains("malformed"),
        "the malformed-message warning is durable: {stderr:?}"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Starts `service run` on `control` and waits until it is live.
#[cfg(unix)]
fn start_guarded_service(control: &Path) -> IntegrationProcessGuard {
    let mut guard = IntegrationProcessGuard::new(control.to_path_buf());
    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.stdout(Stdio::null()).stderr(Stdio::null());
    guard.track(run.spawn().expect("spawn baton service run"));
    for _ in 0..200 {
        if service_status(control)["service_running"] == true {
            return guard;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("baton service run did not report live in time");
}

#[cfg(unix)]
fn service_status(control: &Path) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "status", "--control", control.to_str().unwrap()])
        .output()
        .expect("run baton service status");
    serde_json::from_slice(&out.stdout).unwrap_or_default()
}

/// Runs `service start` for a session on `root/inbox`.
#[cfg(unix)]
fn start_session_bounded(root: &Path, timeout: Duration, extra: &[&str]) -> Output {
    run_baton_bounded(root, "service-start", timeout, |command| {
        command.args(["service", "start", "--control"]);
        command.arg(root.join("control"));
        command.arg("--inbox").arg(root.join("inbox"));
        command.arg("--outbox").arg(root.join("outbox"));
        command.args(["--poll-ms", "20", "--agent-cmd", "true"]);
        command.args(extra);
    })
}

/// Names under `control/sessions/`: a record file and a log directory for
/// each session.
#[cfg(unix)]
fn session_entries(control: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(control.join("sessions")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.expect("read sessions entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Issue #464: a `serve` that dies at startup fails the start with the reason
/// from its stderr, and leaves no session behind.
#[cfg(unix)]
#[test]
fn service_start_reports_a_session_that_dies_at_startup() {
    let root = TempMailbox::new("service-start-dies");
    let control = root.path.join("control");
    let _guard = start_guarded_service(&control);

    let missing = root.path.join("missing.json");
    let start = start_session_bounded(
        &root.path,
        Duration::from_secs(5),
        &["--role", "a", "--registry", missing.to_str().unwrap()],
    );
    let stderr = String::from_utf8_lossy(&start.stderr);
    assert!(!start.status.success(), "a dead session is not a success");
    assert!(start.stdout.is_empty(), "no session id is printed");
    assert!(
        stderr.contains("exited during startup")
            && stderr.contains("routing registry could not be read"),
        "the error names the exit and its reason: {stderr}"
    );

    let status = service_status(&control);
    assert_eq!(status["service_running"], true);
    assert_eq!(status["sessions"], serde_json::json!([]));
    assert_eq!(session_entries(&control), Vec::<String>::new());
}

/// Issue #464: a started session already serves its inbox when `service
/// start` returns, and a second start on that inbox is refused without
/// touching the first session.
#[cfg(unix)]
#[test]
fn service_start_returns_a_live_inbox_and_refuses_a_second_session_on_it() {
    let root = TempMailbox::new("service-start-held");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let _guard = start_guarded_service(&control);

    let first = start_session_bounded(&root.path, Duration::from_secs(10), &[]);
    let mailbox = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["status", "--mailbox", inbox.to_str().unwrap()])
        .output()
        .expect("run baton status");
    assert!(
        first.status.success(),
        "the first start succeeds; stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let mailbox: serde_json::Value =
        serde_json::from_slice(&mailbox.stdout).expect("status is JSON");
    assert_eq!(mailbox["daemon"], "live");
    let before = service_status(&control);
    let entries = session_entries(&control);

    let second = start_session_bounded(&root.path, Duration::from_secs(10), &[]);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(!second.status.success(), "a held inbox is refused");
    assert!(second.stdout.is_empty(), "no session id is printed");
    assert!(
        stderr.contains("already holds the inbox") && stderr.contains(inbox.to_str().unwrap()),
        "the error names the inbox: {stderr}"
    );

    let after = service_status(&control);
    assert_eq!(after["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(after["sessions"][0]["liveness"], "live");
    assert_eq!(after["sessions"][0]["id"], before["sessions"][0]["id"]);
    assert_eq!(after["sessions"][0]["pid"], before["sessions"][0]["pid"]);
    assert!(after["sessions"][0]["pid"].is_u64(), "status reports a PID");
    assert_eq!(session_entries(&control), entries);
}

/// Issue #477: stopping the record of a dead session leaves the live session
/// that now serves the same inbox alone. Stopping that live one still works.
#[cfg(unix)]
#[test]
fn service_stop_of_a_dead_session_spares_the_live_one_on_its_inbox() {
    let root = TempMailbox::new("service-stop-shared-inbox");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let _guard = start_guarded_service(&control);
    let start = || {
        let start = start_session_bounded(&root.path, Duration::from_secs(10), &[]);
        assert!(
            start.status.success(),
            "service start succeeds; stderr: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        let id = String::from_utf8_lossy(&start.stdout).trim().to_string();
        let status = service_status(&control);
        let pid = status["sessions"]
            .as_array()
            .and_then(|sessions| sessions.iter().find(|session| session["id"] == id.as_str()))
            .and_then(|session| session["pid"].as_u64())
            .expect("status reports the session's PID") as u32;
        (id, pid)
    };
    let stop = |id: &str, extra: &[&str]| {
        let stop = run_baton_bounded(
            &root.path,
            "service-stop",
            Duration::from_secs(20),
            |command| {
                command.args(["service", "stop", "--session", id, "--control"]);
                command.arg(&control).args(extra);
            },
        );
        assert!(
            stop.status.success(),
            "service stop succeeds; stderr: {}",
            String::from_utf8_lossy(&stop.stderr)
        );
    };

    for (round, extra) in [&[][..], &["--force"][..]].into_iter().enumerate() {
        let (dead, dead_pid) = start();
        assert_eq!(
            unsafe { libc::kill(dead_pid as libc::pid_t, libc::SIGKILL) },
            0
        );
        let deadline = integration_test_deadline();
        while process_is_live(dead_pid) || baton::mailbox::serve_live(&inbox).expect("probe inbox")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the killed serve releases its inbox"
            );
            thread::sleep(Duration::from_millis(20));
        }

        let (live, live_pid) = start();
        stop(&dead, extra);
        assert!(
            !inbox.join("serve.stop").exists(),
            "no stop request is left in the shared inbox"
        );

        let key = format!("svc-shared-inbox-{round}");
        let request = MessageEnvelope::new(
            key.as_str(),
            "conv-svc-shared-inbox",
            "agent-a",
            "agent-b",
            MessageKind::Request,
            "are you still there",
            1_700_000_000_000,
        );
        baton::mailbox::deliver_to(&inbox, &request).expect("deliver to the live session");
        let answer = root.path.join("outbox").join(format!("{key}.json"));
        let deadline = integration_test_deadline();
        while !answer.is_file() {
            assert!(
                std::time::Instant::now() < deadline,
                "the live session still answers after the dead one is stopped"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let status = service_status(&control);
        assert_eq!(status["sessions"].as_array().map(Vec::len), Some(1));
        assert_eq!(status["sessions"][0]["id"], live.as_str());
        assert_eq!(status["sessions"][0]["pid"], live_pid);
        assert_eq!(status["sessions"][0]["liveness"], "live");

        stop(&live, extra);
        assert!(
            !process_is_live(live_pid),
            "a live session is still stopped"
        );
        assert_eq!(service_status(&control)["sessions"], serde_json::json!([]));
    }
}

/// Issue #476: a restarted service removes the record of a long-dead session
/// and leaves the live session that now serves the same inbox running, though
/// both records are older than the default retention.
#[cfg(unix)]
#[test]
fn service_run_removes_a_long_dead_session_and_spares_the_live_one_on_its_inbox() {
    let root = TempMailbox::new("service-session-retention");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let mut first = start_guarded_service(&control);
    let start = || {
        let start = start_session_bounded(&root.path, Duration::from_secs(10), &[]);
        assert!(
            start.status.success(),
            "service start succeeds; stderr: {}",
            String::from_utf8_lossy(&start.stderr)
        );
        String::from_utf8_lossy(&start.stdout).trim().to_string()
    };

    let dead = start();
    let dead_pid = service_status(&control)["sessions"][0]["pid"]
        .as_u64()
        .expect("status reports a PID") as u32;
    assert_eq!(
        unsafe { libc::kill(dead_pid as libc::pid_t, libc::SIGKILL) },
        0
    );
    let deadline = integration_test_deadline();
    while process_is_live(dead_pid) || baton::mailbox::serve_live(&inbox).expect("probe inbox") {
        assert!(
            std::time::Instant::now() < deadline,
            "the killed serve releases its inbox"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let live = start();

    // The sessions outlive a killed supervisor.
    first.child_mut(0).kill().expect("kill the supervisor");
    first.reap(0, "killed supervisor", Duration::from_secs(5), None);
    for id in [&dead, &live] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(control.join("sessions").join(format!("{id}.json")))
            .and_then(|file| {
                file.set_modified(
                    std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60),
                )
            })
            .expect("backdate the session record");
    }

    let _second = start_guarded_service(&control);
    let deadline = integration_test_deadline();
    let status = loop {
        let status = service_status(&control);
        if status["sessions"].as_array().map(Vec::len) == Some(1) {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the dead session's record is removed: {status}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status["sessions"][0]["id"], live.as_str());
    assert_eq!(status["sessions"][0]["liveness"], "live");
    assert_eq!(
        session_entries(&control),
        [live.clone(), format!("{live}.json")]
    );
    assert!(
        !inbox.join("serve.stop").exists(),
        "no stop request is left in the shared inbox"
    );

    let request = MessageEnvelope::new(
        "svc-retention",
        "conv-svc-retention",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "are you still there",
        1_700_000_000_000,
    );
    baton::mailbox::deliver_to(&inbox, &request).expect("deliver to the live session");
    let answer = root.path.join("outbox").join("svc-retention.json");
    let deadline = integration_test_deadline();
    while !answer.is_file() {
        assert!(
            std::time::Instant::now() < deadline,
            "the live session still answers"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Issue #464: a `serve` that neither exits nor takes its inbox lock still
/// gets a session id once the startup wait ends, and its record was written
/// before that wait. Reading a FIFO as the registry blocks `serve` there.
#[cfg(unix)]
#[test]
fn service_start_admits_a_session_that_is_still_starting() {
    let root = TempMailbox::new("service-start-slow");
    let control = root.path.join("control");
    let fifo = root.path.join("registry.fifo");
    let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(made.success(), "mkfifo creates the registry FIFO");
    let _guard = start_guarded_service(&control);

    let start = start_session_bounded(
        &root.path,
        Duration::from_secs(10),
        &["--role", "a", "--registry", fifo.to_str().unwrap()],
    );
    assert!(
        start.status.success(),
        "a slow start is still a start; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    let record = control.join("sessions").join(format!("{id}.json"));
    let age = std::fs::metadata(&record)
        .and_then(|meta| meta.modified())
        .expect("the session record exists")
        .elapsed()
        .expect("the record was written in the past");
    assert!(
        age >= Duration::from_millis(1_900),
        "the record was written before the 2 s wait, not after it: {age:?}"
    );
    assert!(
        !root.path.join("inbox").join("serve.lock").exists(),
        "the session never reached its inbox lock"
    );
    assert_eq!(service_status(&control)["sessions"][0]["liveness"], "live");
}

/// Issue #136 regression: a task request can be written before `service run`
/// exits, but must not be replayed after the submitting client observes that
/// the supervisor never admitted it. The test holds the short-lived admission
/// lock to freeze the request before spawn, kills the supervisor, and then
/// restarts it to prove the request was discarded. It also stops a submitting
/// client after its successful response is written, so the response-first
/// rule is exercised when the supervisor exits before the client resumes, and
/// restarts once more to prove the committed task is retained without a
/// duplicate.
#[cfg(unix)]
#[test]
fn service_task_start_discards_unadmitted_request_after_run_loss() {
    let root = TempMailbox::new("task-start-admission-loss");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let failed_marker = root.path.join("failed-task-started");
    let response_phase_barrier = root.path.join("response-phase.barrier");
    std::fs::write(&response_phase_barrier, "hold").expect("create response phase barrier");
    let control_str = control.to_str().unwrap();
    let mut cleanup = IntegrationProcessGuard::new(control.clone());

    let wait_for_live = || {
        let deadline = integration_test_deadline();
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "phase service-live: status deadline expired"
            );
            let out = run_baton_bounded(&root.path, "service-status-live", remaining, |command| {
                command.args(["service", "status", "--control", control_str]);
            });
            if out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!(
                    "phase service-live: service did not report live\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    };

    let wait_for_task_request = || -> PathBuf {
        let deadline = integration_test_deadline();
        loop {
            for directory in ["task-requests", "task-processing"] {
                let dir = control.join(directory);
                if let Ok(entries) = std::fs::read_dir(&dir)
                    && let Some(path) = entries
                        .filter_map(Result::ok)
                        .map(|entry| entry.path())
                        .find(|path| {
                            path.extension().and_then(|extension| extension.to_str())
                                == Some("json")
                        })
                {
                    return path;
                }
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "phase task-request: request was not written or claimed in time"
            );
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    };

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    let run_stdout = root.path.join("initial-service-run.stdout");
    let run_stderr = root.path.join("initial-service-run.stderr");
    run.stdout(Stdio::from(
        File::create(&run_stdout).expect("create initial service-run stdout capture"),
    ));
    run.stderr(Stdio::from(
        File::create(&run_stderr).expect("create initial service-run stderr capture"),
    ));
    let run_slot = cleanup.track(run.spawn().expect("spawn initial baton service run"));
    wait_for_live();

    let session_start = run_baton_bounded(
        &root.path,
        "session-start",
        integration_test_deadline_duration(None),
        |command| {
            command.args([
                "service",
                "start",
                "--control",
                control_str,
                "--inbox",
                session_inbox.to_str().unwrap(),
                "--outbox",
                session_outbox.to_str().unwrap(),
                "--poll-ms",
                "20",
                "--agent-cmd",
                "sh",
                "--agent-arg",
                "-c",
                "--agent-arg",
                "cat >/dev/null; sleep 30",
            ]);
        },
    );
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let admission_lock_path = control.join("service.admission.lock");
    let admission_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&admission_lock_path)
        .expect("open service admission lock");
    admission_lock.lock().expect("hold service admission lock");

    let failed_stdout = root.path.join("failed-task-start.stdout");
    let failed_stderr = root.path.join("failed-task-start.stderr");
    let mut failed_start = Command::new(env!("CARGO_BIN_EXE_baton"));
    failed_start.args([
        "task",
        "start",
        "--control",
        control_str,
        "--session",
        &session_id,
        "--command",
        "sh",
        "--arg",
        "-c",
        "--arg",
        "touch \"$1\"; sleep 30",
        "--arg",
        "failed-task-start",
        "--arg",
        failed_marker.to_str().unwrap(),
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback_inbox.to_str().unwrap(),
    ]);
    failed_start.stdout(Stdio::from(
        File::create(&failed_stdout).expect("create failed task-start stdout capture"),
    ));
    failed_start.stderr(Stdio::from(
        File::create(&failed_stderr).expect("create failed task-start stderr capture"),
    ));
    let failed_slot = cleanup.track(
        failed_start
            .spawn()
            .expect("spawn task start that loses its supervisor"),
    );
    let failed_request = wait_for_task_request();
    let failed_request_name = failed_request
        .file_name()
        .expect("failed request filename")
        .to_owned();

    let failure_wait_started = std::time::Instant::now();
    cleanup
        .child_mut(run_slot)
        .kill()
        .expect("kill initial service run");
    let run_status = cleanup.reap(
        run_slot,
        "initial-service-run-stop",
        Duration::from_secs(15),
        Some((&run_stdout, &run_stderr)),
    );
    assert!(!run_status.success(), "initial service run was interrupted");
    drop(admission_lock);

    let failed_status = cleanup.reap(
        failed_slot,
        "failed-task-start",
        integration_test_deadline_duration(None),
        Some((&failed_stdout, &failed_stderr)),
    );
    let failed_output = captured_output(failed_status, &failed_stdout, &failed_stderr);
    let failed_message = format!(
        "{}{}",
        String::from_utf8_lossy(&failed_output.stdout),
        String::from_utf8_lossy(&failed_output.stderr)
    );
    assert!(
        failure_wait_started.elapsed() < Duration::from_secs(3),
        "task start should fail promptly after supervisor loss; stderr: {}",
        failed_message
    );
    assert!(
        !failed_output.status.success(),
        "task start must fail when admission is lost"
    );
    assert!(
        failed_message.contains("task start request was not admitted"),
        "failure should explain the admission loss: {}",
        failed_message
    );
    assert!(
        !failed_marker.exists(),
        "an unadmitted task must not spawn its command"
    );
    assert!(
        !control
            .join("task-requests")
            .join(&failed_request_name)
            .exists()
            && !control
                .join("task-processing")
                .join(&failed_request_name)
                .exists(),
        "an unadmitted request must be removed from both request states"
    );

    let mut restarted_run = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted_run.args(["service", "run", "--control", control_str]);
    restarted_run.env(
        "BATON_TEST_TASK_RESPONSE_PHASE_BARRIER",
        &response_phase_barrier,
    );
    let restarted_stdout = root.path.join("restarted-service-run.stdout");
    let restarted_stderr = root.path.join("restarted-service-run.stderr");
    restarted_run.stdout(Stdio::from(
        File::create(&restarted_stdout).expect("create restarted service-run stdout capture"),
    ));
    restarted_run.stderr(Stdio::from(
        File::create(&restarted_stderr).expect("create restarted service-run stderr capture"),
    ));
    let restarted_slot = cleanup.track(
        restarted_run
            .spawn()
            .expect("spawn restarted baton service run"),
    );
    wait_for_live();

    let restarted_status = run_baton_bounded(
        &root.path,
        "restarted-task-status",
        integration_test_deadline_duration(None),
        |command| {
            command.args(["task", "status", "--control", control_str]);
        },
    );
    let restarted_json: serde_json::Value =
        serde_json::from_slice(&restarted_status.stdout).expect("restarted task status is JSON");
    assert!(
        restarted_json["tasks"]
            .as_array()
            .expect("restarted tasks array")
            .is_empty(),
        "a discarded request must not be replayed after restart"
    );

    let admission_lock_path = control.join("service.admission.lock");
    let admission_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&admission_lock_path)
        .expect("reopen service admission lock");
    admission_lock
        .lock()
        .expect("hold admission lock for response race");

    let mut successful_start = Command::new(env!("CARGO_BIN_EXE_baton"));
    successful_start.args([
        "task",
        "start",
        "--control",
        control_str,
        "--session",
        &session_id,
        "--command",
        "sleep",
        "--arg",
        "30",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback_inbox.to_str().unwrap(),
    ]);
    let successful_stdout = root.path.join("successful-task-start.stdout");
    let successful_stderr = root.path.join("successful-task-start.stderr");
    successful_start.stdout(Stdio::from(
        File::create(&successful_stdout).expect("create successful task-start stdout capture"),
    ));
    successful_start.stderr(Stdio::from(
        File::create(&successful_stderr).expect("create successful task-start stderr capture"),
    ));
    let successful_slot = cleanup.track(
        successful_start
            .spawn()
            .expect("spawn task start for response race"),
    );
    let successful_request = wait_for_task_request();
    let successful_request_name = successful_request
        .file_name()
        .expect("successful request filename")
        .to_owned();
    let successful_pid = cleanup.child_mut(successful_slot).id();
    let stopped = unsafe { libc::kill(successful_pid as libc::pid_t, libc::SIGSTOP) == 0 };
    assert!(stopped, "SIGSTOP should stop the task-start client");
    cleanup.mark_stopped_client(successful_pid);
    drop(admission_lock);

    let response_path = control
        .join("task-responses")
        .join(&successful_request_name);
    let response_deadline = integration_test_deadline();
    while !response_path.is_file() && std::time::Instant::now() < response_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        response_path.is_file(),
        "phase response-publication: service run should write the successful task response"
    );
    assert!(
        response_phase_barrier.is_file(),
        "service run should pause before persisting responded"
    );

    cleanup
        .child_mut(restarted_slot)
        .kill()
        .expect("kill service run after successful response");
    let restarted_status = cleanup.reap(
        restarted_slot,
        "restarted-service-run-stop",
        Duration::from_secs(15),
        Some((&restarted_stdout, &restarted_stderr)),
    );
    assert!(
        !restarted_status.success(),
        "restarted service run was interrupted"
    );
    assert!(
        cleanup.resume_stopped_client(),
        "SIGCONT should resume the task-start client"
    );

    let successful_status = cleanup.reap(
        successful_slot,
        "successful-task-start",
        integration_test_deadline_duration(None),
        Some((&successful_stdout, &successful_stderr)),
    );
    let successful_output =
        captured_output(successful_status, &successful_stdout, &successful_stderr);
    assert!(
        successful_output.status.success(),
        "a written task response remains successful after supervisor exit; stderr: {}",
        String::from_utf8_lossy(&successful_output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&successful_output.stdout)
            .trim()
            .is_empty(),
        "successful task start prints a task id"
    );
    let successful_task_id = String::from_utf8_lossy(&successful_output.stdout)
        .trim()
        .to_string();
    let task_record_path = control
        .join("tasks")
        .join(format!("{successful_task_id}.json"));
    let ack_path = control
        .join("task-start-ack")
        .join(&successful_request_name);
    assert!(
        ack_path.is_file(),
        "successful task-start consumption writes a durable acknowledgement"
    );

    let mut final_run = Command::new(env!("CARGO_BIN_EXE_baton"));
    final_run.args(["service", "run", "--control", control_str]);
    let final_stdout = root.path.join("final-service-run.stdout");
    let final_stderr = root.path.join("final-service-run.stderr");
    final_run.stdout(Stdio::from(
        File::create(&final_stdout).expect("create final service-run stdout capture"),
    ));
    final_run.stderr(Stdio::from(
        File::create(&final_stderr).expect("create final service-run stderr capture"),
    ));
    let final_slot = cleanup.track(final_run.spawn().expect("spawn final baton service run"));
    wait_for_live();
    let final_status = run_baton_bounded(
        &root.path,
        "committed-task-status",
        integration_test_deadline_duration(None),
        |command| {
            command.args(["task", "status", "--control", control_str]);
        },
    );
    let final_json: serde_json::Value =
        serde_json::from_slice(&final_status.stdout).expect("final task status is JSON");
    let final_tasks = final_json["tasks"].as_array().expect("final tasks array");
    assert_eq!(final_tasks.len(), 1, "restart must not duplicate the task");
    assert_eq!(final_tasks[0]["id"], successful_task_id);
    let final_record = {
        let deadline = integration_test_deadline();
        loop {
            let record: serde_json::Value = serde_json::from_slice(
                &std::fs::read(&task_record_path).expect("read finalized task record"),
            )
            .expect("finalized task record is JSON");
            if record["admission"] == "responded" && !ack_path.exists() {
                break record;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "restart did not finish response reconciliation"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    assert_eq!(
        final_record["admission"], "responded",
        "acknowledged response is finalized on restart"
    );
    assert!(
        !ack_path.exists(),
        "restart cleans the durable acknowledgement"
    );
    assert!(
        !control
            .join("task-responses")
            .join(&successful_request_name)
            .exists(),
        "restart does not recreate a response already consumed by the client"
    );

    cleanup
        .child_mut(final_slot)
        .kill()
        .expect("kill first response reconciliation run");
    let final_run_status = cleanup.reap(
        final_slot,
        "first-response-reconciliation-run-stop",
        Duration::from_secs(15),
        Some((&final_stdout, &final_stderr)),
    );
    assert!(
        !final_run_status.success(),
        "first response reconciliation run was interrupted"
    );

    let mut second_run = Command::new(env!("CARGO_BIN_EXE_baton"));
    second_run.args(["service", "run", "--control", control_str]);
    let second_stdout = root.path.join("second-service-run.stdout");
    let second_stderr = root.path.join("second-service-run.stderr");
    second_run.stdout(Stdio::from(
        File::create(&second_stdout).expect("create second service-run stdout capture"),
    ));
    second_run.stderr(Stdio::from(
        File::create(&second_stderr).expect("create second service-run stderr capture"),
    ));
    let second_slot = cleanup.track(
        second_run
            .spawn()
            .expect("spawn second response reconciliation run"),
    );
    wait_for_live();
    let second_status = run_baton_bounded(
        &root.path,
        "second-task-status",
        integration_test_deadline_duration(None),
        |command| {
            command.args(["task", "status", "--control", control_str]);
        },
    );
    let second_json: serde_json::Value =
        serde_json::from_slice(&second_status.stdout).expect("second task status is JSON");
    let second_tasks = second_json["tasks"].as_array().expect("second tasks array");
    assert_eq!(second_tasks.len(), 1, "second restart retains one task");
    assert_eq!(second_tasks[0]["id"], successful_task_id);
    let second_record = {
        let deadline = integration_test_deadline();
        loop {
            let record: serde_json::Value = serde_json::from_slice(
                &std::fs::read(&task_record_path).expect("read second finalized task record"),
            )
            .expect("second finalized task record is JSON");
            if record["admission"] == "responded" && !ack_path.exists() {
                break record;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "second restart did not finish response reconciliation"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    assert_eq!(second_record["admission"], "responded");
    assert!(
        !ack_path.exists(),
        "second restart has no acknowledgement garbage"
    );
    assert!(
        !control
            .join("task-responses")
            .join(&successful_request_name)
            .exists(),
        "second restart does not recreate a consumed response"
    );

    let teardown = run_baton_bounded(
        &root.path,
        "normal-service-teardown",
        Duration::from_secs(15),
        |command| {
            command.args(["service", "teardown", "--control", control_str]);
        },
    );
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let final_status = run_baton_bounded(
        &root.path,
        "post-teardown-task-status",
        integration_test_deadline_duration(None),
        |command| {
            command.args(["task", "status", "--control", control_str]);
        },
    );
    let final_json: serde_json::Value =
        serde_json::from_slice(&final_status.stdout).expect("final task status is JSON");
    assert!(
        final_json["tasks"]
            .as_array()
            .expect("final tasks array")
            .is_empty(),
        "teardown removes the successfully admitted task"
    );
    let second_run_status = cleanup.reap(
        second_slot,
        "final-service-run",
        Duration::from_secs(15),
        Some((&second_stdout, &second_stderr)),
    );
    assert!(
        second_run_status.success(),
        "final service run exits cleanly on teardown"
    );
}

/// A response publication failure leaves the committed task tracked and lets
/// the next supervisor restore its response without spawning a second task.
#[cfg(unix)]
#[test]
fn service_task_start_response_write_failure_retries_committed_record() {
    let root = TempMailbox::new("task-start-response-write-failure");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let failure_marker = root.path.join("response-write.failure");
    let request_id = "response-write-failure-request";
    let response_path = control
        .join("task-responses")
        .join(format!("{request_id}.json"));
    let control_str = control.to_str().unwrap();
    std::fs::write(&failure_marker, "fail once").expect("create response failure marker");

    let wait_for_live = || {
        for _ in 0..200 {
            if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str])
                .output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("baton service run did not report live in time");
    };

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.env(
        "BATON_TEST_TASK_START_RESPONSE_WRITE_FAILURE",
        &failure_marker,
    );
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn service run");
    wait_for_live();

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; sleep 30",
        ])
        .output()
        .expect("start task owner session");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let task_request = serde_json::json!({
        "schema": "baton.task-spec/v1",
        "session": session_id,
        "command": "sleep",
        "args": ["30"],
        "cwd": null,
        "env": [],
        "milestones_ms": [],
        "max_duration_ms": 60000,
        "callback": {"inbox": callback_inbox, "role": null}
    });
    let task_requests = control.join("task-requests");
    std::fs::create_dir_all(&task_requests).expect("create task requests");
    std::fs::write(
        task_requests.join(format!("{request_id}.json")),
        serde_json::to_vec(&task_request).expect("serialize task request"),
    )
    .expect("write task request");

    let task_record_path = {
        let deadline = integration_test_deadline();
        loop {
            if let Ok(entries) = std::fs::read_dir(control.join("tasks"))
                && let Some(path) = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .find(|path| {
                        path.extension().and_then(|extension| extension.to_str()) == Some("json")
                            && std::fs::read_to_string(path)
                                .ok()
                                .and_then(|contents| {
                                    serde_json::from_str::<serde_json::Value>(&contents).ok()
                                })
                                .is_some_and(|record| {
                                    record["request_id"] == request_id
                                        && record["admission"] == "committed"
                                })
                    })
            {
                break path;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "committed task record was not persisted"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let committed: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&task_record_path).expect("read committed task record"),
    )
    .expect("committed task record is JSON");
    assert_eq!(committed["admission"], "committed");

    // The supervisor persists the committed record before
    // `write_task_start_response` consumes the failure marker, so observing
    // the committed record does not yet imply the marker has been consumed.
    // Wait for that boundary before asserting on it.
    let marker_deadline = integration_test_deadline();
    while failure_marker.exists() {
        assert!(
            std::time::Instant::now() < marker_deadline,
            "response failure marker was not consumed"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !failure_marker.exists(),
        "response failure marker is consumed"
    );
    assert!(!response_path.exists(), "failed response is not published");

    run_child
        .kill()
        .expect("kill service after response failure");
    assert!(
        !run_child.wait().expect("service run exits").success(),
        "service run was interrupted"
    );

    let mut restarted = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted.args(["service", "run", "--control", control_str]);
    restarted.stdout(Stdio::null());
    restarted.stderr(Stdio::null());
    let mut restarted_child = restarted.spawn().expect("spawn restarted service run");
    wait_for_live();

    let deadline = integration_test_deadline();
    loop {
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&task_record_path).expect("read restored task record"),
        )
        .expect("restored task record is JSON");
        if response_path.is_file() && record["admission"] == "responded" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "restart did not restore and finalize the committed response"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read restored tasks");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("restored task status is JSON");
    let tasks = status_json["tasks"]
        .as_array()
        .expect("restored tasks array");
    assert_eq!(tasks.len(), 1, "response retry retains one task");
    assert_eq!(tasks[0]["id"], committed["id"]);

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down response failure processes");
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        restarted_child
            .wait()
            .expect("restarted service exits")
            .success(),
        "restarted service exits cleanly on teardown"
    );
}

/// A startup response restoration failure leaves the committed record
/// recoverable, and a later restart retries it without creating another task.
#[cfg(unix)]
#[test]
fn service_task_start_restoration_failure_retries_committed_record() {
    let root = TempMailbox::new("task-start-restoration-failure");
    let control = root.path.join("control");
    let callback_inbox = root.path.join("callback");
    let failure_marker = root.path.join("restoration-write.failure");
    let request_id = "restoration-failure-request";
    let task_id = "restoration-failure-task";
    let control_str = control.to_str().unwrap();
    let response_path = control
        .join("task-responses")
        .join(format!("{request_id}.json"));
    let task_record = serde_json::json!({
        "id": task_id,
        "request_id": request_id,
        "admission": "committed",
        "spec": {
            "schema": "baton.task-spec/v1",
            "session": "session-not-needed-for-reconciliation",
            "command": "true",
            "args": [],
            "cwd": null,
            "env": [],
            "milestones_ms": [],
            "max_duration_ms": 60000,
            "callback": {"inbox": callback_inbox, "role": null}
        },
        "pid": 0,
        "started_at": null,
        "started_ms": 1,
        "state": "completed",
        "exit_code": 0,
        "elapsed_ms": 1,
        "stdout_path": "",
        "stderr_path": "",
        "delivered_milestones": 0
    });
    let tasks_dir = control.join("tasks");
    std::fs::create_dir_all(&tasks_dir).expect("create task records");
    std::fs::write(
        tasks_dir.join(format!("{task_id}.json")),
        serde_json::to_vec(&task_record).expect("serialize committed task record"),
    )
    .expect("write committed task record");
    std::fs::write(&failure_marker, "fail once").expect("create restoration failure marker");

    let wait_for_live = || {
        for _ in 0..200 {
            if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str])
                .output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("baton service run did not report live in time");
    };

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.env(
        "BATON_TEST_TASK_START_RESPONSE_WRITE_FAILURE",
        &failure_marker,
    );
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn service run");
    wait_for_live();
    let deadline = integration_test_deadline();
    while failure_marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "startup reconciliation did not attempt response restoration"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !failure_marker.exists(),
        "restoration failure marker is consumed"
    );
    assert!(
        !response_path.exists(),
        "failed restoration does not publish a response"
    );
    let committed: serde_json::Value = serde_json::from_slice(
        &std::fs::read(tasks_dir.join(format!("{task_id}.json")))
            .expect("read committed record after failed restoration"),
    )
    .expect("committed record after failed restoration is JSON");
    assert_eq!(committed["admission"], "committed");

    run_child
        .kill()
        .expect("kill service after failed restoration");
    assert!(
        !run_child.wait().expect("service run exits").success(),
        "service run was interrupted"
    );

    let mut restarted = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted.args(["service", "run", "--control", control_str]);
    restarted.stdout(Stdio::null());
    restarted.stderr(Stdio::null());
    let mut restarted_child = restarted.spawn().expect("spawn retry service run");
    wait_for_live();
    let deadline = integration_test_deadline();
    loop {
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(tasks_dir.join(format!("{task_id}.json")))
                .expect("read restored record"),
        )
        .expect("restored record is JSON");
        if response_path.is_file() && record["admission"] == "responded" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "retry did not restore and finalize the response"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read restored task status");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("restored task status is JSON");
    let tasks = status_json["tasks"]
        .as_array()
        .expect("restored tasks array");
    assert_eq!(tasks.len(), 1, "restoration retry retains one task");
    assert_eq!(tasks[0]["id"], task_id);

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down restoration failure processes");
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        restarted_child
            .wait()
            .expect("retry service exits")
            .success(),
        "retry service exits cleanly on teardown"
    );
}

/// A timeout that cannot be saved is reported on the supervisor's stderr and
/// the task is signalled all the same. The write failure comes from a
/// read-only `tasks/` directory, so this test must not run as root.
#[cfg(unix)]
#[test]
fn service_task_timeout_save_failure_is_reported_and_still_signals() {
    use std::os::unix::fs::PermissionsExt;

    let root = TempMailbox::new("task-timeout-save-failure");
    let control = root.path.join("control");
    let tasks_dir = control.join("tasks");
    let ready = root.path.join("task-ready");
    let signalled = root.path.join("task-signalled");
    let run_stderr = root.path.join("service-run.stderr");
    let control_str = control.to_str().unwrap();
    let mut cleanup = IntegrationProcessGuard::new(control.clone());
    // Leaves time to make `tasks/` read-only before the limit is reached.
    let max_duration = Duration::from_secs(5);
    let wait_until = |condition: &dyn Fn() -> bool| {
        let deadline = integration_test_deadline() + max_duration;
        while !condition() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    };

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::from(
        File::create(&run_stderr).expect("create service-run stderr capture"),
    ));
    cleanup.track(run.spawn().expect("spawn baton service run"));
    assert!(
        wait_until(&|| {
            let status = run_baton_bounded(
                &root.path,
                "service-status",
                integration_test_deadline_duration(None),
                |command| {
                    command.args(["service", "status", "--control", control_str]);
                },
            );
            String::from_utf8_lossy(&status.stdout).contains("\"service_running\":true")
        }),
        "service did not report live"
    );

    let session_start = run_baton_bounded(
        &root.path,
        "session-start",
        integration_test_deadline_duration(None),
        |command| {
            command.args(["service", "start", "--control", control_str, "--inbox"]);
            command.arg(root.path.join("session-inbox"));
            command
                .arg("--outbox")
                .arg(root.path.join("session-outbox"));
            command.args(["--agent-cmd", "sh", "--agent-arg", "-c", "--agent-arg"]);
            command.arg("cat >/dev/null; sleep 30");
        },
    );
    assert!(
        session_start.status.success(),
        "service start should succeed; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();

    let task_start = run_baton_bounded(
        &root.path,
        "task-start",
        integration_test_deadline_duration(None),
        |command| {
            command.args(["task", "start", "--control", control_str]);
            command.args(["--session", &session_id, "--command", "sh"]);
            command.args(["--arg", "-c", "--arg"]);
            command
                .arg("trap 'touch \"$2\"; exit 0' TERM; touch \"$1\"; while :; do sleep 0.1; done");
            command.args(["--arg", "sh", "--arg"]).arg(&ready);
            command.arg("--arg").arg(&signalled);
            command.arg("--max-duration-ms");
            command.arg(max_duration.as_millis().to_string());
            command.arg("--callback-inbox");
            command.arg(root.path.join("callback"));
        },
    );
    assert!(
        task_start.status.success(),
        "task start should succeed; stderr: {}",
        String::from_utf8_lossy(&task_start.stderr)
    );
    let task_id = String::from_utf8_lossy(&task_start.stdout)
        .trim()
        .to_string();
    let record = || -> serde_json::Value {
        let bytes = std::fs::read(tasks_dir.join(format!("{task_id}.json"))).expect("read record");
        serde_json::from_slice(&bytes).expect("task record is JSON")
    };
    assert!(
        wait_until(&|| ready.exists() && record()["admission"] == "responded"),
        "task did not become ready"
    );

    let set_mode = |mode| {
        std::fs::set_permissions(&tasks_dir, std::fs::Permissions::from_mode(mode))
            .expect("set tasks directory mode");
    };
    set_mode(0o555);
    let unwritable = File::create(tasks_dir.join("probe")).is_err();
    let early = record()["timeout_at_ms"].is_null() && !signalled.exists();
    let was_signalled = wait_until(&|| signalled.exists());
    let stderr = std::fs::read_to_string(&run_stderr).expect("read service-run stderr");
    // Restored before any assertion so a failure can still be cleaned up.
    set_mode(0o755);

    assert!(unwritable, "this test must not run as root");
    assert!(
        early,
        "the timeout was reached before the directory was read-only"
    );
    assert!(
        was_signalled,
        "the task was not signalled; stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!("could not save the timeout of task {task_id}")),
        "the save failure was not reported; stderr: {stderr}"
    );
    assert!(
        wait_until(&|| record()["state"] == "timeout"),
        "the task did not end as timeout; record: {}",
        record()
    );
}

/// A client crash after its response acknowledgement is durable leaves a
/// private claim that startup reconciliation can clean without replaying the
/// response or task.
#[cfg(unix)]
#[test]
fn service_task_start_claim_ack_cleanup_survives_client_loss() {
    let root = TempMailbox::new("task-start-claim-ack-loss");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let ack_barrier = root.path.join("task-start-ack.barrier");
    let control_str = control.to_str().unwrap();
    std::fs::write(&ack_barrier, "hold").expect("create task-start ack barrier");

    let wait_for_live = || {
        for _ in 0..200 {
            if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str])
                .output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("baton service run did not report live in time");
    };

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn service run");
    wait_for_live();

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; sleep 30",
        ])
        .output()
        .expect("start task owner session");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let admission_lock_path = control.join("service.admission.lock");
    let admission_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&admission_lock_path)
        .expect("open service admission lock");
    admission_lock.lock().expect("hold service admission lock");

    let mut client = Command::new(env!("CARGO_BIN_EXE_baton"));
    client.args([
        "task",
        "start",
        "--control",
        control_str,
        "--session",
        &session_id,
        "--command",
        "sleep",
        "--arg",
        "30",
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback_inbox.to_str().unwrap(),
    ]);
    client.env("BATON_TEST_TASK_START_ACK_BARRIER", &ack_barrier);
    client.stdout(Stdio::null());
    client.stderr(Stdio::null());
    let mut client = client.spawn().expect("spawn task-start client");

    let request_path = {
        let deadline = integration_test_deadline();
        'request: loop {
            for directory in ["task-requests", "task-processing"] {
                if let Ok(entries) = std::fs::read_dir(control.join(directory))
                    && let Some(path) = entries
                        .filter_map(Result::ok)
                        .map(|entry| entry.path())
                        .find(|path| {
                            path.extension().and_then(|extension| extension.to_str())
                                == Some("json")
                        })
                {
                    break 'request path;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "task-start request was not written"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let request_name = request_path
        .file_name()
        .expect("request filename")
        .to_owned();
    drop(admission_lock);

    let response_path = control.join("task-responses").join(&request_name);
    let ack_path = control.join("task-start-ack").join(&request_name);
    let claim_path = control
        .join("task-responses")
        .join(format!(".{}.claimed", request_name.to_string_lossy()));
    let deadline = integration_test_deadline();
    loop {
        if ack_path.is_file() && claim_path.is_file() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "client did not reach the durable acknowledgement boundary"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !response_path.exists(),
        "claimed response is no longer public"
    );
    client
        .kill()
        .expect("kill task-start client at claim boundary");
    assert!(
        !client.wait().expect("task-start client exits").success(),
        "task-start client was interrupted at the claim boundary"
    );
    assert!(ack_path.is_file(), "acknowledgement survives client loss");
    assert!(claim_path.is_file(), "private claim survives client loss");
    let claimed_response: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&claim_path).expect("read claimed task-start response"),
    )
    .expect("claimed task-start response is JSON");
    let task_id = claimed_response["task_id"]
        .as_str()
        .expect("claimed task-start response has a task id")
        .to_string();
    let task_record_path = control.join("tasks").join(format!("{task_id}.json"));

    run_child.kill().expect("kill service after client loss");
    assert!(
        !run_child.wait().expect("service run exits").success(),
        "service run was interrupted"
    );

    let mut restarted = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted.args(["service", "run", "--control", control_str]);
    restarted.stdout(Stdio::null());
    restarted.stderr(Stdio::null());
    let mut restarted_child = restarted.spawn().expect("spawn restarted service run");
    wait_for_live();
    // `service_running` becomes true when the control lock is held, before
    // startup admission reconciliation has finished. Wait for its durable
    // record boundary instead of treating the liveness probe as completion.
    let reconciled_record = {
        let deadline = integration_test_deadline();
        loop {
            let record: serde_json::Value = serde_json::from_slice(
                &std::fs::read(&task_record_path).expect("read task record during restart"),
            )
            .expect("task record during restart is JSON");
            if record["admission"] == "responded"
                && !ack_path.exists()
                && !claim_path.exists()
                && !response_path.exists()
            {
                break record;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "restart did not finish task-start reconciliation (admission: {:?}, ack: {}, claim: {}, response: {})",
                record["admission"],
                ack_path.exists(),
                claim_path.exists(),
                response_path.exists()
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    assert_eq!(
        reconciled_record["admission"], "responded",
        "restart finalizes the acknowledged task record"
    );
    assert!(
        !ack_path.exists(),
        "restart cleans the durable acknowledgement"
    );
    assert!(!claim_path.exists(), "restart cleans the private claim");
    assert!(
        !response_path.exists(),
        "restart does not recreate the consumed response"
    );

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read task status after claim cleanup");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("claim cleanup task status is JSON");
    let tasks = status_json["tasks"]
        .as_array()
        .expect("claim cleanup tasks array");
    assert_eq!(tasks.len(), 1, "claim cleanup retains one task");

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down claim cleanup processes");
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        restarted_child
            .wait()
            .expect("restarted service exits")
            .success(),
        "restarted service exits cleanly on teardown"
    );
}

/// Issue #143 regression: if the supervisor dies after persisting a prepared
/// task record but before writing the task-start response, the client marks
/// the request for rollback and the next supervisor must reap the process and
/// remove the durable record instead of rehydrating it.
#[cfg(target_os = "linux")]
#[test]
fn service_task_start_rolls_back_prepared_record_after_run_loss() {
    let root = TempMailbox::new("task-start-prepared-loss");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let task_started = root.path.join("task-started");
    let admission_barrier = root.path.join("task-admission.barrier");
    std::fs::write(&admission_barrier, "hold").expect("create admission barrier");
    let control_str = control.to_str().unwrap();

    let wait_for_live = || {
        for _ in 0..200 {
            if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str])
                .output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("baton service run did not report live in time");
    };

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.env("BATON_TEST_TASK_ADMISSION_BARRIER", &admission_barrier);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn initial baton service run");
    wait_for_live();

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; sleep 30",
        ])
        .output()
        .expect("start task owner session");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let mut failed_start = Command::new(env!("CARGO_BIN_EXE_baton"));
    failed_start.args([
        "task",
        "start",
        "--control",
        control_str,
        "--session",
        &session_id,
        "--command",
        "sh",
        "--arg",
        "-c",
        "--arg",
        "touch \"$1\"; sleep 30",
        "--arg",
        "task-started",
        "--arg",
        task_started.to_str().unwrap(),
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback_inbox.to_str().unwrap(),
    ]);
    failed_start.stdout(Stdio::piped());
    failed_start.stderr(Stdio::piped());
    let failed_start = failed_start
        .spawn()
        .expect("spawn task start that loses its supervisor");

    let task_record_path = {
        let deadline = integration_test_deadline();
        loop {
            if let Ok(entries) = std::fs::read_dir(control.join("tasks"))
                && let Some(path) = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            {
                break path;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "prepared task record was not persisted"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let task_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&task_record_path).expect("read prepared task record"),
    )
    .expect("prepared task record is JSON");
    assert_eq!(task_record["admission"], "prepared");
    let task_pid = task_record["pid"]
        .as_u64()
        .expect("prepared task record has pid");

    run_child.kill().expect("kill initial service run");
    let run_status = run_child.wait().expect("initial service run exits");
    assert!(!run_status.success(), "initial service run was interrupted");

    let failed_output = failed_start
        .wait_with_output()
        .expect("wait for failed task start");
    let failed_message = format!(
        "{}{}",
        String::from_utf8_lossy(&failed_output.stdout),
        String::from_utf8_lossy(&failed_output.stderr)
    );
    assert!(
        !failed_output.status.success(),
        "task start must fail when admission is lost"
    );
    assert!(
        failed_message.contains("task start request was not admitted"),
        "failure should explain the admission loss: {}",
        failed_message
    );
    let task_started_deadline = integration_test_deadline();
    while !task_started.exists() && std::time::Instant::now() < task_started_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(task_started.exists(), "the prepared task must have spawned");

    let mut restarted_run = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted_run.args(["service", "run", "--control", control_str]);
    restarted_run.stdout(Stdio::null());
    restarted_run.stderr(Stdio::null());
    let mut restarted_child = restarted_run
        .spawn()
        .expect("spawn restarted baton service run");
    wait_for_live();

    let deadline = integration_test_deadline();
    loop {
        let status = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["task", "status", "--control", control_str])
            .output()
            .expect("read tasks after prepared admission rollback");
        let status_json: serde_json::Value =
            serde_json::from_slice(&status.stdout).expect("task status is JSON");
        if status_json["tasks"]
            .as_array()
            .expect("tasks array")
            .is_empty()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "prepared task was rehydrated after rollback"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !task_record_path.exists(),
        "rollback removes the prepared task record"
    );
    let process_path = std::path::PathBuf::from(format!("/proc/{task_pid}"));
    let process_deadline = integration_test_deadline();
    while process_path.exists() && std::time::Instant::now() < process_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !process_path.exists(),
        "rollback reaps the prepared task process"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down prepared admission regression processes");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let restarted_status = restarted_child.wait().expect("restarted service exits");
    assert!(
        restarted_status.success(),
        "restarted service should exit cleanly on teardown"
    );
}

/// Issue #160 regression: an unresolved prepared task admission is retained
/// as cleanup residue, not rehydrated as active work. The task may exit while
/// unresolved without being finalized or emitting a terminal callback; a
/// later startup removes it once the PID is positively dead.
#[cfg(target_os = "linux")]
#[test]
fn service_prepared_unresolved_admission_is_not_rehydrated_or_finalized() {
    let root = TempMailbox::new("task-start-prepared-unresolved");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let task_started = root.path.join("task-started");
    let admission_barrier = root.path.join("task-admission.barrier");
    std::fs::write(&admission_barrier, "hold").expect("create admission barrier");
    let control_str = control.to_str().unwrap();

    let wait_for_live = || {
        for _ in 0..200 {
            if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
                .args(["service", "status", "--control", control_str])
                .output()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("baton service run did not report live in time");
    };

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.env("BATON_TEST_TASK_ADMISSION_BARRIER", &admission_barrier);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn initial baton service run");
    wait_for_live();

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; sleep 30",
        ])
        .output()
        .expect("start task owner session");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let mut failed_start = Command::new(env!("CARGO_BIN_EXE_baton"));
    failed_start.args([
        "task",
        "start",
        "--control",
        control_str,
        "--session",
        &session_id,
        "--command",
        "bash",
        "--arg",
        "-c",
        "--arg",
        "touch \"$1\"; exec sleep 30",
        "--arg",
        "task-started",
        "--arg",
        task_started.to_str().unwrap(),
        "--max-duration-ms",
        "60000",
        "--callback-inbox",
        callback_inbox.to_str().unwrap(),
    ]);
    failed_start.stdout(Stdio::piped());
    failed_start.stderr(Stdio::piped());
    let failed_start = failed_start
        .spawn()
        .expect("spawn task start that loses its supervisor");

    let task_record_path = {
        let deadline = integration_test_deadline();
        loop {
            if let Ok(entries) = std::fs::read_dir(control.join("tasks"))
                && let Some(path) = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            {
                break path;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "prepared task record was not persisted"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let mut task_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&task_record_path).expect("read prepared task record"),
    )
    .expect("prepared task record is JSON");
    assert_eq!(task_record["admission"], "prepared");
    let task_pid = task_record["pid"]
        .as_u64()
        .expect("prepared task record has pid") as u32;
    let request_id = task_record["request_id"]
        .as_str()
        .expect("prepared task record has request id")
        .to_string();
    let rollback_path = control
        .join("task-start-rollback")
        .join(format!("{request_id}.json"));

    run_child.kill().expect("kill initial service run");
    let run_status = run_child.wait().expect("initial service run exits");
    assert!(!run_status.success(), "initial service run was interrupted");

    let failed_output = failed_start
        .wait_with_output()
        .expect("wait for failed task start");
    let failed_message = format!(
        "{}{}",
        String::from_utf8_lossy(&failed_output.stdout),
        String::from_utf8_lossy(&failed_output.stderr)
    );
    assert!(
        !failed_output.status.success(),
        "task start must fail when admission is lost"
    );
    assert!(
        failed_message.contains("task start request was not admitted"),
        "failure should explain the admission loss: {}",
        failed_message
    );
    let task_started_deadline = integration_test_deadline();
    while !task_started.exists() && std::time::Instant::now() < task_started_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(task_started.exists(), "the prepared task must have spawned");

    let argv_deadline = integration_test_deadline();
    while !read_proc_cmdline(task_pid).is_some_and(|argv| argv.iter().any(|arg| arg == "sleep"))
        && std::time::Instant::now() < argv_deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    let actual_argv = read_proc_cmdline(task_pid).expect("read exec-replaced task argv");
    assert!(
        actual_argv.iter().any(|arg| arg == "sleep"),
        "bash task must exec-replace its argv; observed {actual_argv:?}"
    );
    task_record["started_at"] = serde_json::Value::Null;
    std::fs::write(
        &task_record_path,
        serde_json::to_string(&task_record).expect("encode unresolved prepared record"),
    )
    .expect("write unresolved prepared record");

    let mut restarted_run = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted_run.args(["service", "run", "--control", control_str]);
    restarted_run.stdout(Stdio::null());
    restarted_run.stderr(Stdio::null());
    let mut restarted_child = restarted_run
        .spawn()
        .expect("spawn restarted baton service run");
    wait_for_live();

    let task_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "status",
            "--control",
            control_str,
            "--task",
            task_record["id"].as_str().unwrap(),
        ])
        .output()
        .expect("read unresolved prepared task status");
    assert!(task_status.status.success(), "task status succeeds");
    let task_status: serde_json::Value =
        serde_json::from_slice(&task_status.stdout).expect("task status is JSON");
    assert_eq!(task_status["tasks"][0]["state"], "running");
    assert_eq!(task_status["tasks"][0]["liveness"], "unresolved");
    assert!(
        task_record_path.is_file(),
        "unresolved record remains durable"
    );
    assert!(rollback_path.is_file(), "rollback marker remains durable");
    thread::sleep(Duration::from_millis(200));
    let retained_record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&task_record_path).expect("read retained prepared record"),
    )
    .expect("retained prepared record is JSON");
    assert_eq!(retained_record["admission"], "prepared");
    assert_eq!(retained_record["state"], "running");
    assert!(
        !callback_inbox.join("pending").exists(),
        "unresolved prepared task emits no terminal callback"
    );

    Command::new("kill")
        .args(["-KILL", "--", &format!("-{task_pid}")])
        .status()
        .expect("kill unresolved prepared task");
    let task_exit_deadline = integration_test_deadline();
    while process_is_live(task_pid) && std::time::Instant::now() < task_exit_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!process_is_live(task_pid), "prepared task process exits");

    restarted_child.kill().expect("kill unresolved service run");
    let _ = restarted_child.wait();

    let mut final_run = Command::new(env!("CARGO_BIN_EXE_baton"));
    final_run.args(["service", "run", "--control", control_str]);
    final_run.stdout(Stdio::null());
    final_run.stderr(Stdio::null());
    let mut final_child = final_run.spawn().expect("spawn final service run");
    wait_for_live();
    let reconcile_deadline = integration_test_deadline();
    while (task_record_path.exists() || rollback_path.exists())
        && std::time::Instant::now() < reconcile_deadline
    {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !task_record_path.exists(),
        "dead prepared record is reconciled"
    );
    assert!(
        !rollback_path.exists(),
        "dead prepared rollback is reconciled"
    );
    assert!(
        !callback_inbox.join("pending").exists(),
        "dead prepared admission emits no terminal callback"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down final service run");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    assert!(
        final_child
            .wait()
            .expect("final service run exits")
            .success(),
        "final service exits cleanly on teardown"
    );
}

/// Issue #151 regression: startup reconciliation must retain a rollback marker
/// until the task record and both pending request locations are gone. The
/// barrier kills the supervisor at that durable boundary, then a later start
/// proves the orphan marker suppresses the request instead of replaying it.
#[cfg(unix)]
#[test]
fn service_task_start_reconcile_keeps_rollback_marker_until_cleanup() {
    let root = TempMailbox::new("task-rollback-reconcile-boundary");
    let control = root.path.join("control");
    let callback_inbox = root.path.join("callback");
    let barrier = root.path.join("rollback-reconcile.barrier");
    let request_id = "rollback-reconcile-request";
    let task_id = "rollback-reconcile-task";
    let control_str = control.to_str().unwrap();
    let request_file = control
        .join("task-requests")
        .join(format!("{request_id}.json"));
    let processing_file = control
        .join("task-processing")
        .join(format!("{request_id}.json"));
    let rollback_file = control
        .join("task-start-rollback")
        .join(format!("{request_id}.json"));
    let task_record_file = control.join("tasks").join(format!("{task_id}.json"));

    let task_spec = serde_json::json!({
        "schema": "baton.task-spec/v1",
        "session": "session-that-is-not-needed",
        "command": "true",
        "args": [],
        "cwd": null,
        "env": [],
        "milestones_ms": [],
        "max_duration_ms": 60000,
        "callback": {"inbox": callback_inbox, "role": null}
    });
    let task_request = serde_json::json!({
        "schema": "baton.task-spec/v1",
        "session": "session-that-is-not-needed",
        "command": "true",
        "args": [],
        "cwd": null,
        "env": [],
        "milestones_ms": [],
        "max_duration_ms": 60000,
        "callback": {"inbox": root.path.join("callback"), "role": null}
    });
    let task_record = serde_json::json!({
        "id": task_id,
        "request_id": request_id,
        "admission": "committed",
        "spec": task_spec,
        "pid": 0,
        "started_at": null,
        "started_ms": null,
        "state": "completed",
        "exit_code": 0,
        "elapsed_ms": 1,
        "stdout_path": "",
        "stderr_path": "",
        "delivered_milestones": 0
    });

    std::fs::create_dir_all(control.join("task-requests")).expect("create task requests");
    std::fs::create_dir_all(control.join("task-processing")).expect("create task processing");
    std::fs::create_dir_all(control.join("task-start-rollback")).expect("create rollback markers");
    std::fs::create_dir_all(control.join("tasks")).expect("create task records");
    std::fs::write(&request_file, serde_json::to_vec(&task_request).unwrap())
        .expect("write pending task request");
    std::fs::write(&processing_file, b"{}").expect("write claimed task request");
    std::fs::write(&rollback_file, b"").expect("write rollback marker");
    std::fs::write(&task_record_file, serde_json::to_vec(&task_record).unwrap())
        .expect("write task record");
    std::fs::write(&barrier, b"hold").expect("create rollback barrier");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.env("BATON_TEST_TASK_ROLLBACK_RECONCILE_BARRIER", &barrier);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn service run");

    let deadline = integration_test_deadline();
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "startup reconciliation did not reach the rollback cleanup boundary"
        );
        if rollback_file.exists()
            && !task_record_file.exists()
            && !request_file.exists()
            && !processing_file.exists()
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    run_child.kill().expect("kill service at rollback boundary");
    let run_status = run_child.wait().expect("service run exits");
    assert!(
        !run_status.success(),
        "service run was interrupted at the barrier"
    );
    assert!(rollback_file.exists(), "rollback marker survives the crash");

    let mut restarted = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted.args(["service", "run", "--control", control_str]);
    restarted.stdout(Stdio::null());
    restarted.stderr(Stdio::null());
    let mut restarted_child = restarted.spawn().expect("spawn restarted service run");

    let deadline = integration_test_deadline();
    while rollback_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "restart did not clear the completed rollback marker"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read tasks after rollback reconciliation");
    assert!(
        status.status.success(),
        "task status succeeds after restart"
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("task status is JSON");
    assert!(
        status_json["tasks"]
            .as_array()
            .expect("tasks array")
            .is_empty(),
        "a rollback request is not replayed after startup cleanup"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down restarted service");
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        restarted_child
            .wait()
            .expect("restarted service exits")
            .success(),
        "restarted service exits cleanly on teardown"
    );
}

/// Issue #151 regression: a rollback marker can arrive after startup
/// reconciliation, while its request is already claimed by the request loop.
/// The loop must remove the claimed request before clearing the marker.
#[cfg(unix)]
#[test]
fn service_task_start_request_loop_keeps_rollback_marker_until_cleanup() {
    let root = TempMailbox::new("task-rollback-request-boundary");
    let control = root.path.join("control");
    let callback_inbox = root.path.join("callback");
    let barrier = root.path.join("rollback-request.barrier");
    let request_id = "rollback-request-loop-request";
    let control_str = control.to_str().unwrap();
    let request_file = control
        .join("task-requests")
        .join(format!("{request_id}.json"));
    let processing_file = control
        .join("task-processing")
        .join(format!("{request_id}.json"));
    let rollback_file = control
        .join("task-start-rollback")
        .join(format!("{request_id}.json"));
    let task_request = serde_json::json!({
        "schema": "baton.task-spec/v1",
        "session": "session-that-is-not-needed",
        "command": "true",
        "args": [],
        "cwd": null,
        "env": [],
        "milestones_ms": [],
        "max_duration_ms": 60000,
        "callback": {"inbox": callback_inbox, "role": null}
    });
    std::fs::write(&barrier, b"hold").expect("create rollback barrier");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.env("BATON_TEST_TASK_ROLLBACK_REQUEST_BARRIER", &barrier);
    run.stdout(Stdio::piped());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn service run");
    let stdout = run_child.stdout.take().expect("service stdout");
    let mut stdout = BufReader::new(stdout);
    let mut startup_line = String::new();
    stdout
        .read_line(&mut startup_line)
        .expect("read service startup line");
    assert!(
        startup_line.contains("baton service running"),
        "service reached its request loop"
    );

    std::fs::create_dir_all(control.join("task-requests")).expect("create task requests");
    std::fs::create_dir_all(control.join("task-start-rollback")).expect("create rollback markers");
    std::fs::write(&rollback_file, b"").expect("write rollback marker");
    std::fs::write(&request_file, serde_json::to_vec(&task_request).unwrap())
        .expect("write task request");

    let deadline = integration_test_deadline();
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "request loop did not reach the rollback cleanup boundary"
        );
        if rollback_file.exists() && !request_file.exists() && !processing_file.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    run_child.kill().expect("kill service at rollback boundary");
    let run_status = run_child.wait().expect("service run exits");
    assert!(
        !run_status.success(),
        "service run was interrupted at the barrier"
    );
    assert!(rollback_file.exists(), "rollback marker survives the crash");

    let mut restarted = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted.args(["service", "run", "--control", control_str]);
    restarted.stdout(Stdio::null());
    restarted.stderr(Stdio::null());
    let mut restarted_child = restarted.spawn().expect("spawn restarted service run");

    let deadline = integration_test_deadline();
    while rollback_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "restart did not clear the request-loop rollback marker"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read tasks after request-loop rollback");
    assert!(
        status.status.success(),
        "task status succeeds after restart"
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("task status is JSON");
    assert!(
        status_json["tasks"]
            .as_array()
            .expect("tasks array")
            .is_empty(),
        "a rollback request is not replayed after request-loop cleanup"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down restarted service");
    assert!(teardown.status.success(), "teardown succeeds");
    assert!(
        restarted_child
            .wait()
            .expect("restarted service exits")
            .success(),
        "restarted service exits cleanly on teardown"
    );
}

/// Issue #123 regression: task admission and session cleanup are serialized
/// by a separate lock. The stop path reaps an already-admitted task, rejects
/// a racing task request after owner removal, and teardown reaps another
/// running task whose callback inbox is outside the owning session.
#[cfg(unix)]
#[test]
fn service_stop_serializes_task_admission_and_reaps_owned_tasks() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("task-cleanup-race");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let agent_started = root.path.join("agent-started");
    let callback_inbox = root.path.join("callback");
    let racing_marker = root.path.join("racing-marker");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn baton service run");
    let control_str = control.to_str().unwrap();

    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; touch \"$1\"; sleep 30",
            "--agent-arg",
            "task-stop-agent",
            "--agent-arg",
            agent_started.to_str().unwrap(),
        ])
        .output()
        .expect("run service start for cleanup race");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let admitted_task = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "sleep",
            "--arg",
            "30",
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("start task under live owner");
    assert!(
        admitted_task.status.success(),
        "task start should succeed for a live owner; stderr: {}",
        String::from_utf8_lossy(&admitted_task.stderr)
    );
    let admitted_task_id = String::from_utf8_lossy(&admitted_task.stdout)
        .trim()
        .to_string();
    assert!(!admitted_task_id.is_empty(), "task start prints a task id");
    let admitted_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "status",
            "--control",
            control_str,
            "--task",
            &admitted_task_id,
        ])
        .output()
        .expect("read admitted task status");
    let admitted_json: serde_json::Value =
        serde_json::from_slice(&admitted_status.stdout).expect("admitted task status is JSON");
    let admitted_pid = admitted_json["tasks"][0]["pid"]
        .as_u64()
        .expect("admitted task pid") as u32;
    let admitted_process = process_observation(admitted_pid);
    assert!(
        process_is_live(admitted_pid),
        "admitted task should be running"
    );

    let request = MessageEnvelope::new(
        "task-stop-race-m1",
        "conv-task-stop-race",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hold this turn",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&session_inbox, &request).expect("deliver in-flight session request");
    let mut in_flight = false;
    for _ in 0..100 {
        if agent_started.is_file() {
            in_flight = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(in_flight, "session did not enter its in-flight agent turn");

    let stop = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "stop",
            "--control",
            control_str,
            "--session",
            &session_id,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn service stop");
    let session_stop = session_inbox.join("serve.stop");
    let mut draining = false;
    for _ in 0..250 {
        if session_stop.is_file() {
            draining = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(draining, "service stop did not begin draining the session");

    let racing_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "sh",
            "--arg",
            "-c",
            "--arg",
            "touch \"$1\"; sleep 30",
            "--arg",
            "racing-task",
            "--arg",
            racing_marker.to_str().unwrap(),
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("run racing task start");
    let stop_output = stop.wait_with_output().expect("wait for service stop");
    assert!(
        stop_output.status.success(),
        "service stop should exit 0; stderr: {}",
        String::from_utf8_lossy(&stop_output.stderr)
    );
    assert!(
        !racing_start.status.success(),
        "task admission racing cleanup must be rejected; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&racing_start.stdout),
        String::from_utf8_lossy(&racing_start.stderr)
    );
    assert!(
        String::from_utf8_lossy(&racing_start.stderr)
            .contains("does not name a live managed session"),
        "racing rejection should explain the owner failure: {}",
        String::from_utf8_lossy(&racing_start.stderr)
    );
    assert!(
        !racing_marker.exists(),
        "rejected racing task must not spawn"
    );

    // `service stop`'s own kill ladder (session STOP_GRACE_MS/KILL_GRACE_MS,
    // then the admitted task's KILL_GRACE_MS ladder) already ran inside the
    // awaited command above. The admission lock must also make cleanup win
    // over any supervisor terminal/milestone write that races with it, so a
    // dead process cannot leave a durable task record behind for the default
    // 24-hour retention window. Keep a bounded scheduler margin here for the
    // process observation and record-status reads after stop returns.
    let mut admitted_reaped = false;
    let mut last_task_status = serde_json::Value::Null;
    let mut last_process = admitted_process.clone();
    let mut last_tasks_empty = false;
    let mut last_process_live = true;
    for _ in 0..300 {
        let status = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["task", "status", "--control", control_str])
            .output()
            .expect("read task status after service stop");
        let json: serde_json::Value =
            serde_json::from_slice(&status.stdout).expect("task status is JSON");
        last_tasks_empty = json["tasks"].as_array().unwrap().is_empty();
        last_process = process_observation(admitted_pid);
        last_process_live = process_is_live(admitted_pid);
        last_task_status = json;
        if last_tasks_empty && !last_process_live {
            admitted_reaped = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        admitted_reaped,
        "service stop must remove the admitted task and stop its process; \
         task_records_empty={last_tasks_empty} (task-record half); \
         process_dead={} (process half); admitted_pid={admitted_pid}; \
         initial_process={admitted_process:?}; last_process={last_process:?}; \
         initial_state={:?}; last_state={:?}; \
         initial_start_key={:?}; last_start_key={:?}; \
         last_task_status={last_task_status}",
        !last_process_live,
        admitted_process.state,
        last_process.state,
        admitted_process.start_key,
        last_process.start_key
    );

    let second_inbox = root.path.join("second-session-inbox");
    let second_outbox = root.path.join("second-session-outbox");
    let second_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            second_inbox.to_str().unwrap(),
            "--outbox",
            second_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; printf ready",
        ])
        .output()
        .expect("run second service start");
    assert!(
        second_start.status.success(),
        "second service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&second_start.stderr)
    );
    let second_session = String::from_utf8_lossy(&second_start.stdout)
        .trim()
        .to_string();
    assert!(
        !second_session.is_empty(),
        "second service start prints a session id"
    );

    let teardown_task = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &second_session,
            "--command",
            "sleep",
            "--arg",
            "30",
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("start task for teardown cleanup");
    assert!(
        teardown_task.status.success(),
        "task start under second live owner should succeed; stderr: {}",
        String::from_utf8_lossy(&teardown_task.stderr)
    );
    let teardown_task_id = String::from_utf8_lossy(&teardown_task.stdout)
        .trim()
        .to_string();
    let teardown_task_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "status",
            "--control",
            control_str,
            "--task",
            &teardown_task_id,
        ])
        .output()
        .expect("read teardown task status");
    let teardown_task_json: serde_json::Value =
        serde_json::from_slice(&teardown_task_status.stdout).expect("teardown task status JSON");
    let teardown_task_pid = teardown_task_json["tasks"][0]["pid"]
        .as_u64()
        .expect("teardown task pid") as u32;

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("run service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");

    let final_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read task status after teardown");
    let final_json: serde_json::Value =
        serde_json::from_slice(&final_status.stdout).expect("final task status is JSON");
    assert!(
        final_json["tasks"].as_array().unwrap().is_empty(),
        "teardown removes the running task record"
    );
    assert!(
        !process_is_live(teardown_task_pid),
        "teardown stops the running task process"
    );
}

/// Issue #119 regression: `service start` resolves relative session paths in
/// the submitting client's working directory before the independent
/// `service run` process reconstructs the child argv. The test also keeps the
/// supervisor and teardown clients in different directories, and bounds
/// teardown below the cooperative-stop grace so a wrong relative inbox would
/// fail rather than passing after process-group escalation.
#[cfg(unix)]
#[test]
fn service_start_resolves_relative_paths_from_submitting_client() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service-relative");
    let supervisor_dir = root.path.join("supervisor");
    let client_dir = root.path.join("client");
    std::fs::create_dir_all(&supervisor_dir).expect("create supervisor directory");
    std::fs::create_dir_all(&client_dir).expect("create client directory");

    let control = root.path.join("control");
    let inbox = client_dir.join("inbox");
    let outbox = client_dir.join("outbox");
    let stub = root.path.join("agent-stub");
    write_reply_stub(&stub, "hello from the agent stub");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.current_dir(&supervisor_dir);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn baton service run");

    let control_str = control.to_str().unwrap();
    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .current_dir(&root.path)
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            "inbox",
            "--outbox",
            "outbox",
            "--poll-ms",
            "20",
            "--agent-cmd",
            stub.to_str().unwrap(),
        ])
        .current_dir(&client_dir)
        .output()
        .expect("run baton service start");
    assert!(
        start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");
    let mut inbox_ready = false;
    for _ in 0..100 {
        if inbox.is_dir() {
            inbox_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(inbox_ready, "the session creates its client-relative inbox");
    assert!(
        inbox.is_dir(),
        "relative inbox is created in the client directory"
    );
    assert!(
        !supervisor_dir.join("inbox").exists(),
        "the supervisor directory must not receive the client-relative inbox"
    );

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str,
            "--session",
            &session_id,
        ])
        .current_dir(&supervisor_dir)
        .output()
        .expect("run baton service status");
    assert!(
        status.status.success(),
        "service status should exit 0; stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    let sessions = status_json["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 1, "status reports the started session");
    assert_eq!(sessions[0]["live"], true, "the session reads as live");
    let expected_inbox = inbox.canonicalize().expect("canonicalize inbox path");
    assert_eq!(
        sessions[0]["inbox"],
        expected_inbox.to_str().expect("inbox path is UTF-8")
    );

    let request = MessageEnvelope::new(
        "svc-relative-m1",
        "conv-svc-relative",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hello",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&inbox, &request).expect("deliver to the client-relative inbox");
    let mut reply = None;
    for _ in 0..100 {
        if let Ok(Some(envelope)) = mailbox::try_claim_response(&outbox, "svc-relative-m1") {
            reply = Some(envelope);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let reply = reply.expect("the session answers through the client-relative outbox");
    assert_eq!(reply.body, "hello from the agent stub");
    assert!(
        outbox.is_dir(),
        "the response uses the client-relative outbox"
    );

    let teardown_started = std::time::Instant::now();
    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .current_dir(&client_dir)
        .output()
        .expect("run baton service teardown");
    let teardown_elapsed = teardown_started.elapsed();
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
    assert!(
        teardown_elapsed < Duration::from_secs(2),
        "teardown should use cooperative stop, not process-group escalation; took {teardown_elapsed:?}"
    );
}

/// Issue #120 regression: teardown closes the supervisor's admission barrier
/// before it starts draining an in-flight session. The mailbox stop sentinel
/// proves that teardown is spending its bounded stop grace on session A; a
/// second start at that point must fail because `service run` has already
/// released the control lock, so session B cannot become unowned.
#[cfg(unix)]
#[test]
fn service_teardown_closes_admission_before_draining_sessions() {
    use baton::mailbox;
    use baton::message::{MessageEnvelope, MessageKind};

    let root = TempMailbox::new("service-teardown-race");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox-a");
    let outbox = root.path.join("outbox-a");
    let racing_inbox = root.path.join("inbox-b");
    let racing_outbox = root.path.join("outbox-b");
    let agent_started = root.path.join("agent-started");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.env_remove("BATON_EVENT_LOG");
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn baton service run");

    let control_str = control.to_str().unwrap();
    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    // The external agent consumes its request, marks the turn as in-flight,
    // then sleeps long enough for teardown's cooperative-stop window to be
    // observable. This avoids provider/network setup while keeping the real
    // `serve` process blocked in its agent request.
    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; touch \"$1\"; sleep 2",
            "--agent-arg",
            "teardown-race-agent",
            "--agent-arg",
            agent_started.to_str().unwrap(),
        ])
        .output()
        .expect("run baton service start");
    assert!(
        start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let request = MessageEnvelope::new(
        "svc-teardown-race-m1",
        "conv-svc-teardown-race",
        "agent-a",
        "agent-b",
        MessageKind::Request,
        "hold this turn",
        1_700_000_000_000,
    );
    mailbox::deliver_to(&inbox, &request).expect("deliver the in-flight session request");
    let mut in_flight = false;
    for _ in 0..100 {
        if agent_started.is_file() {
            in_flight = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        in_flight,
        "session A did not enter its in-flight agent turn"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn baton service teardown");

    // This sentinel marks the beginning of session A's bounded stop grace.
    // The supervisor has already released the control lock by this point, so
    // admission is closed while the session drain continues.
    let session_stop = inbox.join("serve.stop");
    let mut draining = false;
    for _ in 0..250 {
        if session_stop.is_file() {
            draining = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        draining,
        "teardown did not begin draining session A in time"
    );

    let racing_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            racing_inbox.to_str().unwrap(),
            "--outbox",
            racing_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "true",
        ])
        .output()
        .expect("run racing baton service start");
    assert!(
        !racing_start.status.success(),
        "a racing start must be rejected; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&racing_start.stdout),
        String::from_utf8_lossy(&racing_start.stderr)
    );
    assert!(
        String::from_utf8_lossy(&racing_start.stderr).contains("no live baton service"),
        "the racing start explains that admission is closed: {}",
        String::from_utf8_lossy(&racing_start.stderr)
    );
    assert!(
        String::from_utf8_lossy(&racing_start.stdout)
            .trim()
            .is_empty(),
        "a rejected start prints no session id: {}",
        String::from_utf8_lossy(&racing_start.stdout)
    );

    let teardown_output = teardown
        .wait_with_output()
        .expect("wait for baton service teardown");
    assert!(
        teardown_output.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown_output.stderr)
    );
    let run_status = run_child.wait().expect("service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "status", "--control", control_str])
        .output()
        .expect("run baton service status after teardown");
    assert!(
        status.status.success(),
        "service status should exit 0; stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    assert_eq!(
        status_json["service_running"], false,
        "teardown leaves no live service"
    );
    assert_eq!(
        status_json["sessions"].as_array().unwrap().len(),
        0,
        "teardown leaves no managed sessions"
    );
    let session_records = std::fs::read_dir(control.join("sessions"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    entry.path().extension().and_then(|ext| ext.to_str()) == Some("json")
                })
                .count()
        })
        .unwrap_or(0);
    assert_eq!(session_records, 0, "teardown removes every session record");
}

/// Issue #110 AC #1 (task ownership/survival regression): a task started
/// through `baton task start` is spawned as a direct child of the long-lived
/// `baton service run`, not of the short-lived `task start` client that
/// submitted it (which has already exited by the time this test observes the
/// task) — so the service remains the owner and can report the task by id
/// long after the submitting client is gone. Uses trivial real thresholds
/// with no `sleep()` in the test's own assertions: milestone/terminal
/// delivery is awaited via bounded polling, matching every other live-`serve`
/// regression in this file. Unix-only: the parentage proof uses `ps`.
#[cfg(unix)]
#[test]
fn service_task_survives_submitting_client_and_is_owned_by_run() {
    use baton::mailbox;

    let root = TempMailbox::new("task");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::piped());
    let mut run_child = run.spawn().expect("spawn baton service run");
    let run_pid = run_child.id();

    let control_str = control.to_str().unwrap();

    // Wait for `Run` to acquire its control lock: `task start` fails fast
    // rather than waiting when no live service is found yet.
    let mut live = false;
    for _ in 0..200 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !live {
        let _ = run_child.kill();
        let output = run_child
            .wait_with_output()
            .expect("collect failed service run output");
        panic!(
            "baton service run did not report live in time; status={:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Task ownership is tied to an actual managed session, not an arbitrary
    // caller-supplied label. Keep the session alive while the task runs.
    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; printf ready",
        ])
        .output()
        .expect("run baton service start for task owner");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    // The task runs until the test drops this file, so it cannot exit before
    // the structural PPid check below, however slow the machine is.
    let task_release = root.path.join("task-release");

    // The short-lived submitting client: `task start` waits for `Run` to
    // spawn and record the task, then exits — there is no lingering process
    // tree behind it to kill.
    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "sh",
            "--arg",
            "-c",
            "--arg",
            &format!(
                "while [ ! -e '{}' ]; do sleep 0.05; done; echo hello",
                task_release.display()
            ),
            "--milestone-ms",
            "1",
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("run baton task start");
    assert!(
        start.status.success(),
        "task start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let task_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!task_id.is_empty(), "task start prints a task id");

    // Structural proof: the task's real PID's parent is `service run`, never
    // the already-exited `task start` client.
    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "status",
            "--control",
            control_str,
            "--task",
            &task_id,
        ])
        .output()
        .expect("run baton task status");
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("status is JSON");
    let tasks = status_json["tasks"].as_array().expect("tasks array");
    assert_eq!(tasks.len(), 1, "status reports the started task");
    let task_pid = tasks[0]["pid"].as_u64().expect("pid") as u32;
    assert_eq!(tasks[0]["command"], "sh");
    let stdout_path = PathBuf::from(
        tasks[0]["stdout_path"]
            .as_str()
            .expect("running task stdout path"),
    );
    let stderr_path = PathBuf::from(
        tasks[0]["stderr_path"]
            .as_str()
            .expect("running task stderr path"),
    );
    assert!(stdout_path.is_file(), "running task stdout log exists");
    assert!(stderr_path.is_file(), "running task stderr log exists");
    let ppid = read_ppid(task_pid).expect("the task has a PPid");
    assert_eq!(
        ppid, run_pid,
        "the task's parent is the live `service run`, not the exited submitter"
    );
    std::fs::write(&task_release, b"").expect("release the task");

    // Functional proof: the still-running service delivers both the
    // milestone and terminal lifecycle events to the callback mailbox, with
    // no polling loop on the consumer's part beyond claiming what is already
    // there — the events arrive on the service's own tick, driven by its
    // real (not injectable, in this live-subprocess path) clock, but the
    // test performs no `sleep()` of its own beyond bounded polling for the
    // mailbox to receive them.
    let callback_mailbox = mailbox::Mailbox::open(&callback_inbox).expect("open callback mailbox");
    let mut seen = Vec::new();
    let terminal_key = format!("{task_id}-terminal");
    'poll: for _ in 0..200 {
        // Both events can land in `pending/` together (the same tick both
        // fires the milestone and reaps the already-exited command), and
        // `claim_next` makes no ordering guarantee across distinct ids — so
        // fully drain what is pending each iteration before checking whether
        // the terminal event has been seen, rather than stopping the instant
        // one claim happens to be the terminal one.
        while let Ok(Some(claimed)) = callback_mailbox.claim_next() {
            seen.push(claimed.key.clone());
            callback_mailbox
                .complete(claimed)
                .expect("complete claimed event");
        }
        if seen.contains(&terminal_key) {
            break 'poll;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        seen.contains(&format!("{task_id}-milestone-0")),
        "the configured milestone was delivered to the callback mailbox: {seen:?}"
    );
    assert!(
        seen.contains(&format!("{task_id}-terminal")),
        "the terminal event was delivered to the callback mailbox: {seen:?}"
    );

    // `baton task status` reports the task by id long after the submitting
    // client exited, without a live `Run` loop being required for status.
    let final_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "status",
            "--control",
            control_str,
            "--task",
            &task_id,
        ])
        .output()
        .expect("run baton task status");
    let final_json: serde_json::Value =
        serde_json::from_slice(&final_status.stdout).expect("status is JSON");
    let final_task = &final_json["tasks"][0];
    assert_eq!(final_task["state"], "completed");
    assert_eq!(final_task["command"], "sh");
    assert_eq!(
        final_task["stdout_path"].as_str(),
        stdout_path.to_str(),
        "terminal status preserves stdout path"
    );
    assert_eq!(
        final_task["stderr_path"].as_str(),
        stderr_path.to_str(),
        "terminal status preserves stderr path"
    );
    assert!(stdout_path.is_file(), "terminal task stdout log exists");
    assert!(stderr_path.is_file(), "terminal task stderr log exists");

    // Teardown reaps the task and stops `Run` cooperatively; wait it out.
    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Issue #135 regression: relative task paths are resolved by the submitting
/// client before the task spec reaches the long-lived service. The service
/// runs from `supervisor/`, while `task start` runs from `client/`; matching
/// `work/` and `callback/` names in both directories make either wrong base
/// directory observable.
#[cfg(unix)]
#[test]
fn service_task_resolves_relative_paths_from_submitting_client() {
    use baton::mailbox;

    let root = TempMailbox::new("task-relative");
    let supervisor_dir = root.path.join("supervisor");
    let client_dir = root.path.join("client");
    let supervisor_work = supervisor_dir.join("work");
    let client_work = client_dir.join("work");
    let supervisor_callback = supervisor_dir.join("callback");
    let callback_inbox = client_dir.join("callback");
    std::fs::create_dir_all(&supervisor_work).expect("create supervisor work directory");
    std::fs::create_dir_all(&client_work).expect("create client work directory");

    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let control_str = control.to_str().unwrap();

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    run.current_dir(&supervisor_dir);
    run.stdout(Stdio::null());
    run.stderr(Stdio::null());
    let mut run_child = run.spawn().expect("spawn baton service run");

    let mut live = false;
    for _ in 0..200 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .current_dir(&root.path)
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(live, "baton service run did not report live in time");

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; printf ready",
        ])
        .current_dir(&supervisor_dir)
        .output()
        .expect("run baton service start");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let callback_mailbox = mailbox::Mailbox::open(&callback_inbox).expect("open callback mailbox");
    let task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "sh",
            "--arg",
            "-c",
            "--arg",
            "pwd; sleep 0.3",
            "--cwd",
            "work",
            "--milestone-ms",
            "1",
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            "callback",
        ])
        .current_dir(&client_dir)
        .output()
        .expect("run baton task start");
    assert!(
        task_start.status.success(),
        "task start should exit 0; stderr: {}",
        String::from_utf8_lossy(&task_start.stderr)
    );
    let task_id = String::from_utf8_lossy(&task_start.stdout)
        .trim()
        .to_string();
    assert!(!task_id.is_empty(), "task start prints a task id");

    let status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "status",
            "--control",
            control_str,
            "--task",
            &task_id,
        ])
        .current_dir(&supervisor_dir)
        .output()
        .expect("run baton task status");
    assert!(
        status.status.success(),
        "task status should exit 0; stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_json: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("task status is JSON");
    let task = &status_json["tasks"][0];
    let stdout_path = PathBuf::from(task["stdout_path"].as_str().expect("task stdout path"));

    let mut seen = Vec::new();
    let terminal_key = format!("{task_id}-terminal");
    for _ in 0..200 {
        while let Some(claimed) = callback_mailbox.claim_next().expect("claim callback event") {
            seen.push(claimed.key.clone());
            callback_mailbox
                .complete(claimed)
                .expect("complete callback event");
        }
        if seen.contains(&terminal_key) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        seen.contains(&format!("{task_id}-milestone-0")),
        "the configured milestone was delivered to the client-relative callback mailbox: {seen:?}"
    );
    assert!(
        seen.contains(&terminal_key),
        "the terminal event was delivered to the client-relative callback mailbox: {seen:?}"
    );

    let stdout = std::fs::read_to_string(&stdout_path).expect("read task stdout");
    let expected_client_work = client_work
        .canonicalize()
        .expect("canonicalize client work path");
    assert_eq!(
        stdout.trim(),
        expected_client_work.to_str().unwrap(),
        "task command runs from the client-relative cwd"
    );
    assert!(callback_inbox.is_dir(), "client callback mailbox exists");
    assert!(
        !supervisor_callback.exists(),
        "the supervisor directory must not receive the relative callback mailbox"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .current_dir(&client_dir)
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Issue #132 regression: durable running tasks are reconciled when the
/// supervisor is restarted. The live task keeps its milestone schedule under
/// the new PID-based tracker; the task that exits while `Run` is down becomes
/// a terminal failure with no guessed exit code, while timeout escalation
/// remains `timeout` across both graceful and forced termination. All terminal
/// events use the task's deterministic ids, so replay is deduplicable and
/// teardown removes the durable records.
#[cfg(unix)]
#[test]
fn service_tasks_reconcile_after_run_restart() {
    use baton::mailbox;
    use baton::task::{TaskEventBody, TaskState};

    let root = TempMailbox::new("task-restart");
    let control = root.path.join("control");
    let session_inbox = root.path.join("session-inbox");
    let session_outbox = root.path.join("session-outbox");
    let callback_inbox = root.path.join("callback");
    let control_str = control.to_str().unwrap();

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control_str]);
    // Linux liveness probes are PATH-independent, so this isolates the
    // signal path from the host's `kill` binary. macOS probes still resolve
    // `ps` through PATH and retain the normal environment here.
    #[cfg(target_os = "linux")]
    run.env("PATH", "/nonexistent");
    run.stdout(Stdio::null());
    // Captured, like the restart below: a supervisor that exits during
    // startup otherwise shows up only as an opaque liveness timeout.
    run.stderr(Stdio::piped());
    let mut run_child = run.spawn().expect("spawn initial baton service run");

    let mut live = false;
    for _ in 0..200 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !live {
        let _ = run_child.kill();
        let output = run_child
            .wait_with_output()
            .expect("collect initial service stderr");
        panic!(
            "initial baton service run did not report live in time; status={:?}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let session_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            session_inbox.to_str().unwrap(),
            "--outbox",
            session_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "/bin/sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "/bin/cat >/dev/null; printf ready",
        ])
        .output()
        .expect("start task owner session");
    assert!(
        session_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&session_start.stderr)
    );
    let session_id = String::from_utf8_lossy(&session_start.stdout)
        .trim()
        .to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let live_task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "/bin/sleep",
            "--arg",
            "2",
            "--milestone-ms",
            "400",
            "--max-duration-ms",
            "10000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("start live-across-restart task");
    assert!(
        live_task_start.status.success(),
        "live task start should exit 0; stderr: {}",
        String::from_utf8_lossy(&live_task_start.stderr)
    );
    let live_task_id = String::from_utf8_lossy(&live_task_start.stdout)
        .trim()
        .to_string();
    assert!(!live_task_id.is_empty(), "live task start prints a task id");

    // This task must outlive the supervisor and exit only once it is gone —
    // that ordering *is* the case under test, so it waits on a sentinel the
    // test drops after the kill rather than on a wall-clock sleep the
    // supervisor could outlast on a loaded machine (it would then reap the
    // task itself, and the case would never be exercised).
    let finished_release = root.path.join("finished-release");
    let finished_task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "/bin/sh",
            "--arg",
            "-c",
            "--arg",
            &format!(
                "while [ ! -e '{}' ]; do /bin/sleep 0.05; done",
                finished_release.display()
            ),
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("start task that finishes while service is down");
    assert!(
        finished_task_start.status.success(),
        "finished task start should exit 0; stderr: {}",
        String::from_utf8_lossy(&finished_task_start.stderr)
    );
    let finished_task_id = String::from_utf8_lossy(&finished_task_start.stdout)
        .trim()
        .to_string();
    assert!(
        !finished_task_id.is_empty(),
        "finished task start prints a task id"
    );

    let sigterm_timeout_task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "/bin/sh",
            "--arg",
            "-c",
            "--arg",
            "trap 'exit 0' TERM; /bin/sleep 30",
            "--max-duration-ms",
            "2000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("start task that exits after timeout SIGTERM");
    assert!(
        sigterm_timeout_task_start.status.success(),
        "SIGTERM timeout task start should exit 0; stderr: {}",
        String::from_utf8_lossy(&sigterm_timeout_task_start.stderr)
    );
    let sigterm_timeout_task_id = String::from_utf8_lossy(&sigterm_timeout_task_start.stdout)
        .trim()
        .to_string();
    assert!(
        !sigterm_timeout_task_id.is_empty(),
        "SIGTERM timeout task start prints a task id"
    );

    let kill_timeout_task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            "/bin/sh",
            "--arg",
            "-c",
            "--arg",
            "trap '' TERM; exec /bin/sleep 30",
            "--max-duration-ms",
            "2000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("start task that requires timeout SIGKILL");
    assert!(
        kill_timeout_task_start.status.success(),
        "SIGKILL timeout task start should exit 0; stderr: {}",
        String::from_utf8_lossy(&kill_timeout_task_start.stderr)
    );
    let kill_timeout_task_id = String::from_utf8_lossy(&kill_timeout_task_start.stdout)
        .trim()
        .to_string();
    assert!(
        !kill_timeout_task_id.is_empty(),
        "SIGKILL timeout task start prints a task id"
    );

    // Kill only the supervisor. Its task children are reparented and remain
    // available for the restarted supervisor's PID-based reconciliation.
    run_child.kill().expect("interrupt initial service run");
    let run_status = run_child.wait().expect("initial service run exits");
    assert!(
        !run_status.success(),
        "the initial service run was interrupted"
    );

    // The supervisor is now provably gone, so releasing the task here is what
    // makes "finished while the service was down" a fact rather than a race.
    std::fs::write(&finished_release, b"").expect("release the finished task");

    let mut finished_while_down = false;
    let mut last_finished_status = serde_json::Value::Null;
    for _ in 0..200 {
        let status = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args([
                "task",
                "status",
                "--control",
                control_str,
                "--task",
                &finished_task_id,
            ])
            .output()
            .expect("read task status while service is down");
        let json: serde_json::Value =
            serde_json::from_slice(&status.stdout).expect("task status is JSON");
        if json["tasks"][0]["state"] == "running" && json["tasks"][0]["live"] == false {
            finished_while_down = true;
            break;
        }
        last_finished_status = json;
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        finished_while_down,
        "the finished task remains durable and running until restart reconciliation; \
         last status: {last_finished_status}"
    );

    let callback_mailbox = mailbox::Mailbox::open(&callback_inbox).expect("open callback mailbox");

    let mut restarted_run = Command::new(env!("CARGO_BIN_EXE_baton"));
    restarted_run.args(["service", "run", "--control", control_str]);
    #[cfg(target_os = "linux")]
    restarted_run.env("PATH", "/nonexistent");
    restarted_run.stdout(Stdio::null());
    restarted_run.stderr(Stdio::piped());
    let mut restarted_child = restarted_run.spawn().expect("spawn restarted service run");

    let mut restarted_live = false;
    for _ in 0..200 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            restarted_live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !restarted_live {
        let _ = restarted_child.kill();
        let output = restarted_child
            .wait_with_output()
            .expect("collect restarted service stderr");
        panic!(
            "restarted baton service run did not report live in time; status={:?}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let mut seen = Vec::new();
    let mut terminal_events = std::collections::HashMap::new();
    for _ in 0..500 {
        while let Some(claimed) = callback_mailbox.claim_next().expect("claim callback event") {
            let body: TaskEventBody =
                serde_json::from_str(&claimed.request.body).expect("task event body");
            if body.kind == "terminal" {
                terminal_events.insert(body.task_id.clone(), body);
            }
            seen.push(claimed.key.clone());
            callback_mailbox
                .complete(claimed)
                .expect("complete callback event");
        }
        if seen.contains(&format!("{live_task_id}-milestone-0"))
            && seen.contains(&format!("{finished_task_id}-terminal"))
            && seen.contains(&format!("{sigterm_timeout_task_id}-terminal"))
            && seen.contains(&format!("{kill_timeout_task_id}-terminal"))
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        seen.contains(&format!("{live_task_id}-milestone-0")),
        "rehydrated live task delivered its milestone: {seen:?}"
    );
    assert!(
        seen.contains(&format!("{finished_task_id}-terminal")),
        "task finished during downtime received a terminal event: {seen:?}"
    );
    assert!(
        seen.contains(&format!("{sigterm_timeout_task_id}-terminal")),
        "SIGTERM timeout task received a terminal event: {seen:?}"
    );
    assert!(
        seen.contains(&format!("{kill_timeout_task_id}-terminal")),
        "SIGKILL timeout task received a terminal event: {seen:?}"
    );

    let task_status = |task_id: &str| -> serde_json::Value {
        let output = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args([
                "task",
                "status",
                "--control",
                control_str,
                "--task",
                task_id,
            ])
            .output()
            .expect("read task status");
        serde_json::from_slice(&output.stdout).expect("task status is JSON")
    };
    let finished_status = task_status(&finished_task_id);
    assert_eq!(finished_status["tasks"][0]["state"], "failed");
    assert_eq!(
        finished_status["tasks"][0]["exit_code"],
        serde_json::Value::Null
    );
    assert_eq!(finished_status["tasks"][0]["live"], false);

    for task_id in [&sigterm_timeout_task_id, &kill_timeout_task_id] {
        let status = task_status(task_id);
        assert_eq!(status["tasks"][0]["state"], "timeout");
        assert_eq!(status["tasks"][0]["exit_code"], serde_json::Value::Null);
        assert_eq!(status["tasks"][0]["live"], false);

        let event = terminal_events
            .get(task_id)
            .expect("timeout terminal event body");
        assert_eq!(event.state, Some(TaskState::Timeout));
        assert_eq!(event.exit_code, None);
    }

    // The live task must remain tracked after the first restart long enough
    // for its post-restart terminal event to arrive. Its exit status is
    // intentionally unknown because the new supervisor cannot wait on an
    // adopted PID.
    for _ in 0..500 {
        while let Some(claimed) = callback_mailbox.claim_next().expect("claim callback event") {
            seen.push(claimed.key.clone());
            callback_mailbox
                .complete(claimed)
                .expect("complete callback event");
        }
        if seen.contains(&format!("{live_task_id}-terminal")) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        seen.contains(&format!("{live_task_id}-terminal")),
        "rehydrated live task received its terminal event: {seen:?}"
    );
    let live_status = task_status(&live_task_id);
    assert_eq!(live_status["tasks"][0]["state"], "failed");
    assert_eq!(
        live_status["tasks"][0]["exit_code"],
        serde_json::Value::Null
    );
    assert_eq!(live_status["tasks"][0]["live"], false);

    let all_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read all task status");
    let all_json: serde_json::Value =
        serde_json::from_slice(&all_status.stdout).expect("all task status is JSON");
    assert_eq!(
        all_json["tasks"].as_array().unwrap().len(),
        4,
        "restart reconciliation keeps one durable record per task"
    );
    for task_id in [
        &finished_task_id,
        &live_task_id,
        &sigterm_timeout_task_id,
        &kill_timeout_task_id,
    ] {
        assert_eq!(
            seen.iter()
                .filter(|key| key.as_str() == format!("{task_id}-terminal"))
                .count(),
            1,
            "task terminal delivery is deduplicable"
        );
    }

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("tear down restarted service");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let restarted_status = restarted_child.wait().expect("restarted service run exits");
    assert!(
        restarted_status.success(),
        "restarted service exits cleanly"
    );

    let final_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read task status after teardown");
    let final_json: serde_json::Value =
        serde_json::from_slice(&final_status.stdout).expect("final task status is JSON");
    assert!(
        final_json["tasks"].as_array().unwrap().is_empty(),
        "teardown removes reconciled task records"
    );
}

/// Issue #191 regression: a task command the service cannot spawn is answered
/// through the task-start response with its real reason, rather than leaving
/// the client to wait out the ten-second await bound and report a timeout.
#[cfg(unix)]
#[test]
fn service_task_start_spawn_failure_reports_the_reason_before_the_await_bound() {
    let root = TempMailbox::new("task-spawn-failure");
    let control = root.path.join("control");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let callback_inbox = root.path.join("callback");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::piped());
    let mut run_child = run.spawn().expect("spawn baton service run");
    let control_str = control.to_str().unwrap();

    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !live {
        let _ = run_child.kill();
        let output = run_child
            .wait_with_output()
            .expect("collect failed service run stderr");
        panic!(
            "baton service run did not report live in time; status={:?}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            inbox.to_str().unwrap(),
            "--outbox",
            outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; printf ready",
        ])
        .output()
        .expect("run baton service start");
    assert!(
        start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let session_id = String::from_utf8_lossy(&start.stdout).trim().to_string();
    assert!(!session_id.is_empty(), "service start prints a session id");

    let unspawnable = root.path.join("no-such-binary");
    let began = std::time::Instant::now();
    let task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "start",
            "--control",
            control_str,
            "--session",
            &session_id,
            "--command",
            unspawnable.to_str().unwrap(),
            "--max-duration-ms",
            "60000",
            "--callback-inbox",
            callback_inbox.to_str().unwrap(),
        ])
        .output()
        .expect("run baton task start with an unspawnable command");
    let elapsed = began.elapsed();

    assert!(
        !task_start.status.success(),
        "an unspawnable command must fail the start; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&task_start.stdout),
        String::from_utf8_lossy(&task_start.stderr)
    );
    let stderr = String::from_utf8_lossy(&task_start.stderr);
    assert!(
        stderr.contains("could not spawn task command")
            && stderr.contains(unspawnable.to_str().unwrap()),
        "the client error names the spawn failure: {stderr}"
    );
    assert!(
        !stderr.contains("timed out waiting"),
        "the spawn failure must not surface as the generic await timeout: {stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the spawn failure must be reported well inside the 10s await bound, took {elapsed:?}"
    );
    assert!(
        task_start.stdout.is_empty(),
        "a failed task start prints no task id"
    );

    let task_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str])
        .output()
        .expect("read task status after the spawn failure");
    let task_json: serde_json::Value =
        serde_json::from_slice(&task_status.stdout).expect("task status is JSON");
    assert_eq!(
        task_json["tasks"].as_array().unwrap().len(),
        0,
        "a failed spawn leaves no durable task record"
    );

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

/// Issue #123 regression: task admission rejects both an absent owner record
/// and a record whose session process is already dead, before it creates a
/// child or durable task record.
#[cfg(unix)]
#[test]
fn service_task_rejects_missing_and_stale_owners_before_spawn() {
    let root = TempMailbox::new("task-owner-rejection");
    let control = root.path.join("control");
    let stale_inbox = root.path.join("stale-inbox");
    let stale_outbox = root.path.join("stale-outbox");
    let callback_inbox = root.path.join("callback");

    let mut run = Command::new(env!("CARGO_BIN_EXE_baton"));
    run.args(["service", "run", "--control", control.to_str().unwrap()]);
    run.stdout(Stdio::null());
    run.stderr(Stdio::piped());
    let mut run_child = run.spawn().expect("spawn baton service run");
    let control_str = control.to_str().unwrap();

    let mut live = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["service", "status", "--control", control_str])
            .output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout).contains("\"service_running\":true")
        {
            live = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !live {
        let _ = run_child.kill();
        let output = run_child
            .wait_with_output()
            .expect("collect failed service run stderr");
        panic!(
            "baton service run did not report live in time; status={:?}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stale_start = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "start",
            "--control",
            control_str,
            "--inbox",
            stale_inbox.to_str().unwrap(),
            "--outbox",
            stale_outbox.to_str().unwrap(),
            "--poll-ms",
            "20",
            "--agent-cmd",
            "sh",
            "--agent-arg",
            "-c",
            "--agent-arg",
            "cat >/dev/null; printf ready",
        ])
        .output()
        .expect("run baton service start for stale owner");
    assert!(
        stale_start.status.success(),
        "service start should exit 0; stderr: {}",
        String::from_utf8_lossy(&stale_start.stderr)
    );
    let stale_session = String::from_utf8_lossy(&stale_start.stdout)
        .trim()
        .to_string();
    assert!(
        !stale_session.is_empty(),
        "service start prints a session id"
    );

    let stale_status = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str,
            "--session",
            &stale_session,
        ])
        .output()
        .expect("read stale owner status");
    let stale_json: serde_json::Value =
        serde_json::from_slice(&stale_status.stdout).expect("stale owner status is JSON");
    let stale_pid = stale_json["sessions"][0]["pid"]
        .as_u64()
        .expect("stale owner pid") as u32;
    let stale_group = format!("-{stale_pid}");
    let kill = Command::new("kill")
        .args(["-KILL", "--", stale_group.as_str()])
        .status()
        .expect("kill stale owner process group");
    assert!(
        kill.success(),
        "stale owner process group should be killable"
    );

    let mut stale = false;
    for _ in 0..100 {
        if let Ok(out) = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args([
                "service",
                "status",
                "--control",
                control_str,
                "--session",
                &stale_session,
            ])
            .output()
            && out.status.success()
        {
            let json: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("stale status is JSON");
            stale = json["sessions"]
                .as_array()
                .map(|sessions| sessions.is_empty() || sessions[0]["live"] == false)
                .unwrap_or(true);
            if stale {
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        stale,
        "the killed session should be stale before task admission"
    );

    let cases = [
        (
            "missing-owner".to_string(),
            root.path.join("missing-marker"),
        ),
        (stale_session.clone(), root.path.join("stale-marker")),
    ];
    for (owner, marker) in cases {
        let task_start = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args([
                "task",
                "start",
                "--control",
                control_str,
                "--session",
                owner.as_str(),
                "--command",
                "sh",
                "--arg",
                "-c",
                "--arg",
                "touch \"$1\"; sleep 30",
                "--arg",
                "task-owner",
                "--arg",
                marker.to_str().unwrap(),
                "--max-duration-ms",
                "60000",
                "--callback-inbox",
                callback_inbox.to_str().unwrap(),
            ])
            .output()
            .expect("run baton task start with stale owner");
        assert!(
            !task_start.status.success(),
            "stale owner must be rejected; stdout: {}; stderr: {}",
            String::from_utf8_lossy(&task_start.stdout),
            String::from_utf8_lossy(&task_start.stderr)
        );
        assert!(
            String::from_utf8_lossy(&task_start.stderr)
                .contains("does not name a live managed session"),
            "owner rejection should explain the live-session requirement: {}",
            String::from_utf8_lossy(&task_start.stderr)
        );
        assert!(
            task_start.stdout.is_empty(),
            "rejected task start prints no task id"
        );
        assert!(!marker.exists(), "rejected task must not spawn its command");

        let task_status = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(["task", "status", "--control", control_str])
            .output()
            .expect("read task status after owner rejection");
        let task_json: serde_json::Value =
            serde_json::from_slice(&task_status.stdout).expect("task status is JSON");
        assert_eq!(
            task_json["tasks"].as_array().unwrap().len(),
            0,
            "owner rejection leaves no durable task record"
        );
    }

    let teardown = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "teardown", "--control", control_str])
        .output()
        .expect("run baton service teardown");
    assert!(
        teardown.status.success(),
        "teardown should exit 0; stderr: {}",
        String::from_utf8_lossy(&teardown.stderr)
    );
    let run_status = run_child.wait().expect("baton service run exits");
    assert!(run_status.success(), "service run exits 0 on teardown");
}

// -----------------------------------------------------------------------------
// `baton log merge` end-to-end (issue #208)
//
// The merge command's glue — trail discovery (`trail_files_at` directory
// expansion + stat errors) and the stderr-warning surfacing in
// `read_message_trails` — has no coverage: `merge_conversation` and the CLI
// parser are each tested in isolation, but nothing drives the binary across the
// seam. These tests do, each against temp `baton.message/v1` trail files.
// -----------------------------------------------------------------------------

/// A temp directory for trail-file fixtures, removed on drop. Named by pid + a
/// per-test tag so concurrent tests never collide (mirrors `TempEventLog`).
struct TempTrailDir {
    dir: PathBuf,
}

impl TempTrailDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("baton-merge-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp trail dir");
        Self { dir }
    }

    /// Writes `lines` as a newline-terminated trail file and returns its path.
    fn write(&self, name: &str, lines: &[String]) -> PathBuf {
        let path = self.dir.join(name);
        let mut content = lines.join("\n");
        content.push('\n');
        std::fs::write(&path, content).expect("write trail file");
        path
    }

    /// Creates (empty) a fresh subdirectory and returns its path.
    fn subdir(&self, name: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::create_dir_all(&path).expect("create trail subdir");
        path
    }
}

impl Drop for TempTrailDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Serializes one `baton.message/v1` envelope line for a trail fixture.
fn trail_line(id: &str, convo: &str, reply_to: Option<&str>, ts_ms: u64, body: &str) -> String {
    let mut envelope =
        MessageEnvelope::new(id, convo, "alice", "bob", MessageKind::Request, body, ts_ms);
    envelope.in_reply_to = reply_to.map(String::from);
    serde_json::to_string(&envelope).expect("serialize envelope")
}

/// Runs `baton log merge --conversation <convo> <paths>...`.
fn run_log_merge(convo: &str, paths: &[&Path]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_baton"));
    cmd.args(["log", "merge", "--conversation", convo]);
    for path in paths {
        cmd.arg(path);
    }
    cmd.output().expect("run baton log merge")
}

/// Two trails hold one conversation's envelopes out of causal order; the merge
/// emits them in reply-chain order (m1 → m2 → m3), not file/concatenation order.
#[test]
fn log_merge_orders_by_reply_chain_across_files() {
    let tmp = TempTrailDir::new("causal");
    let convo = "c-208-causal";
    let m1 = trail_line("m1", convo, None, 1000, "first");
    let m2 = trail_line("m2", convo, Some("m1"), 2000, "second");
    let m3 = trail_line("m3", convo, Some("m2"), 3000, "third");
    // File a.jsonl concatenates as [m3, m1]; b.jsonl holds [m2]. Read order is
    // therefore m3, m1, m2 — deliberately not the causal order.
    let a = tmp.write("a.jsonl", &[m3, m1]);
    let b = tmp.write("b.jsonl", &[m2]);

    let out = run_log_merge(convo, &[&a, &b]);
    assert!(
        out.status.success(),
        "merge exits 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");

    let p_first = stdout.find("body: first").expect("m1 body present");
    let p_second = stdout.find("body: second").expect("m2 body present");
    let p_third = stdout.find("body: third").expect("m3 body present");
    assert!(
        p_first < p_second && p_second < p_third,
        "reply-chain order (first < second < third), not file order; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("#1  "),
        "blocks are numbered from #1; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("in_reply_to: —"),
        "root envelope renders an em-dash reply link; stdout:\n{stdout}"
    );
}

/// A directory argument expands to its sorted file entries, so envelopes split
/// across files inside it all appear in the merged output.
#[test]
fn log_merge_expands_directory_argument() {
    let tmp = TempTrailDir::new("dir");
    let convo = "c-208-dir";
    let dir = tmp.subdir("trails");
    let m1 = trail_line("d1", convo, None, 1000, "alpha");
    let m2 = trail_line("d2", convo, Some("d1"), 2000, "beta");
    std::fs::write(dir.join("a.jsonl"), format!("{m1}\n")).expect("write a.jsonl");
    std::fs::write(dir.join("b.jsonl"), format!("{m2}\n")).expect("write b.jsonl");

    let out = run_log_merge(convo, &[&dir]);
    assert!(
        out.status.success(),
        "merge exits 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert!(
        stdout.contains("body: alpha"),
        "envelope from a.jsonl present; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("body: beta"),
        "envelope from b.jsonl present; stdout:\n{stdout}"
    );
    assert_eq!(
        stdout.matches("in_reply_to:").count(),
        2,
        "both directory envelopes rendered; stdout:\n{stdout}"
    );
}

/// A malformed line in one trail surfaces a `warning:` on stderr naming that
/// file, while the merge still succeeds and prints the good envelopes.
#[test]
fn log_merge_warns_on_malformed_line_but_still_merges() {
    let tmp = TempTrailDir::new("malformed");
    let convo = "c-208-malformed";
    let good1 = trail_line("g1", convo, None, 1000, "good-one");
    let good2 = trail_line("g2", convo, Some("g1"), 2000, "good-two");
    // a.jsonl holds a valid envelope followed by a line that is not JSON.
    let a = tmp.write("a.jsonl", &[good1, "this is not json".to_string()]);
    let b = tmp.write("b.jsonl", &[good2]);

    let out = run_log_merge(convo, &[&a, &b]);
    assert!(
        out.status.success(),
        "a malformed line is non-fatal; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert!(
        stdout.contains("body: good-one") && stdout.contains("body: good-two"),
        "good envelopes still merged; stdout:\n{stdout}"
    );
    let stderr = String::from_utf8(out.stderr).expect("utf8 stderr");
    assert!(
        stderr.contains("warning:"),
        "warning surfaced; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("a.jsonl"),
        "warning names the offending file; stderr:\n{stderr}"
    );
}

/// A nonexistent merge argument exits non-zero with the `failed to stat`
/// message.
#[test]
fn log_merge_nonexistent_path_is_stat_error() {
    let tmp = TempTrailDir::new("missing");
    let convo = "c-208-missing";
    let missing = tmp.dir.join("does-not-exist.jsonl");

    let out = run_log_merge(convo, &[&missing]);
    assert!(!out.status.success(), "a missing path exits non-zero");
    let stderr = String::from_utf8(out.stderr).expect("utf8 stderr");
    assert!(
        stderr.contains("failed to stat"),
        "stat error surfaced; stderr:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// `serve --role` end-to-end (#209)
//
// The role-host workflow documented in docs/mailbox.md and docs/external-agent.md
// composes several separately-tested pieces: role-home identity resolution, the
// role-supplied `--agent-cwd` fallback, the two participant backings, the
// per-role seat-session recorder (#82), and the drain loop. These tests drive the
// real binary against a temp `BATON_HOME` so a regression in the *composition*
// fails here rather than shipping silently.
// ---------------------------------------------------------------------------

/// A unique self-cleaning temp `BATON_HOME` root, keyed by pid + tag. Only the
/// Unix external-agent and local-mode `--role` tests use it.
#[cfg(any(unix, feature = "local"))]
struct TempHome {
    path: PathBuf,
}

#[cfg(any(unix, feature = "local"))]
impl TempHome {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("baton-home-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp baton home");
        Self { path }
    }

    /// Writes `roles/<role>/config.json`, creating the role home on the way.
    fn write_role_config(&self, role: &str, config: &str) {
        let dir = self.path.join("roles").join(role);
        std::fs::create_dir_all(&dir).expect("create role home");
        std::fs::write(dir.join("config.json"), config).expect("write role config");
    }

    /// The `roles/<role>/sessions/<conversation>.jsonl` seat trail. Only the
    /// Unix-gated external-agent test reads a recorded seat session.
    #[cfg(unix)]
    fn session_path(&self, role: &str, conversation: &str) -> PathBuf {
        self.path
            .join("roles")
            .join(role)
            .join("sessions")
            .join(format!("{conversation}.jsonl"))
    }
}

#[cfg(any(unix, feature = "local"))]
impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A repeating loopback provider that answers every connection with
/// `SUCCESS_BODY` and records each raw request, so a test can assert *which*
/// model reached the provider. Returns the base URL and the shared capture.
#[cfg(feature = "local")]
fn spawn_recording_provider() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::sync::{Arc, Mutex};

    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_for_thread = Arc::clone(&captured);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind recording provider");
    let addr = listener.local_addr().expect("read local_addr");
    let base_url = format!("http://{addr}");

    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { break };
            let buf = drain_request(&mut stream);
            captured_for_thread
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).into_owned());

            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 content-type: application/json\r\n\
                 content-length: {}\r\n\
                 connection: close\r\n\
                 \r\n\
                 {SUCCESS_BODY}",
                SUCCESS_BODY.len(),
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    (base_url, captured)
}

/// Strips every provider setting Baton reads from the environment, so a
/// `serve --role` run resolves them from the role layer alone and can only reach
/// the loopback mock. A full `env_clear()` is not usable here: on Windows a
/// process without `SystemRoot` cannot initialise networking, so the host
/// environment is kept and only the variables under test are removed. The caller
/// sets whatever it wants back afterwards (later `env` calls win).
#[cfg(feature = "local")]
fn strip_provider_env(cmd: &mut Command) -> &mut Command {
    for var in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "BATON_MODEL",
        "BATON_SYSTEM_PROMPT",
        "BATON_TIMEOUT_SECS",
        "BATON_MAX_TOKENS",
        "BATON_EVENT_LOG",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// Writes an executable `/bin/sh` stub that records its working directory, then
/// answers with a fixed body — the `--agent-cmd` under test.
#[cfg(unix)]
fn write_cwd_recording_stub(path: &Path, reply: &str) {
    std::fs::write(
        path,
        format!(
            r#"#!/bin/sh
set -eu
cat > /dev/null
pwd > "$BATON_TEST_CWD"
printf '%s' '{reply}'
"#
        ),
    )
    .expect("write agent stub");
    let mut permissions = std::fs::metadata(path)
        .expect("stat agent stub")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("make agent stub executable");
}

/// Sends one request into `inbox` and awaits its reply from `outbox`, with a
/// hermetic (cleared) environment — `send` needs no provider configuration.
#[cfg(any(unix, feature = "local"))]
fn send_awaiting_reply(
    inbox: &Path,
    outbox: &Path,
    conversation: &str,
    body: &str,
) -> std::process::Output {
    let mut send = Command::new(env!("CARGO_BIN_EXE_baton"));
    send.args([
        "send",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--await",
        "--timeout-ms",
        "15000",
        "--to",
        "worker",
        "--conversation",
        conversation,
        "--body",
        body,
    ]);
    send.env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    send.output().expect("send mailbox request")
}

/// Stops a live `serve` daemon and reaps it, returning both outputs. Called
/// before any assertion so a failure cannot leave a daemon behind.
#[cfg(any(unix, feature = "local"))]
fn stop_and_reap(
    inbox: &Path,
    serve_child: std::process::Child,
) -> (std::process::Output, std::process::Output) {
    let stop = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["serve", "--stop", "--inbox", inbox.to_str().unwrap()])
        .env_clear()
        .output()
        .expect("stop serve");
    let served = serve_child.wait_with_output().expect("reap serve");
    (stop, served)
}

/// The full external-agent role host: a `--role` resolves its home, the role
/// config's `cwd` fills the unpassed `--agent-cwd`, the agent's reply is
/// delivered to the outbox, and the exchange is recorded as this role's seat
/// session under `roles/<r>/sessions/<conversation>.jsonl`.
#[cfg(unix)]
#[test]
fn serve_role_external_agent_uses_role_cwd_and_records_seat_session() {
    let home = TempHome::new("role-agent");
    let root = TempMailbox::new("role-agent");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    let captured_cwd = root.path.join("agent-cwd.txt");
    let role_cwd = root.path.join("role-workdir");
    std::fs::create_dir_all(&role_cwd).expect("create role cwd");

    write_cwd_recording_stub(&stub, "role agent reply");
    home.write_role_config(
        "worker",
        &format!(r#"{{"cwd": "{}"}}"#, role_cwd.to_str().unwrap()),
    );

    let conversation = "c-209-agent";
    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--role",
        "worker",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "10",
        "--agent-cmd",
        stub.to_str().unwrap(),
    ]);
    // Hermetic: only the home and the stub's capture path are inherited, so the
    // role home is the only source of `cwd` and no host provider config leaks in.
    serve
        .env_clear()
        .env("BATON_HOME", &home.path)
        .env("BATON_TEST_CWD", &captured_cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let serve_child = serve.spawn().expect("spawn role external-agent serve");

    let send_output = send_awaiting_reply(&inbox, &outbox, conversation, "hello role host");
    let (stop, served) = stop_and_reap(&inbox, serve_child);

    assert!(
        stop.status.success(),
        "serve stop should succeed; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(
        served.status.success(),
        "role serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&served.stderr)
    );
    assert!(
        send_output.status.success(),
        "send should receive a response; stderr: {}",
        String::from_utf8_lossy(&send_output.stderr)
    );

    let response: serde_json::Value =
        serde_json::from_slice(&send_output.stdout).expect("awaited response is JSON");
    assert_eq!(response["kind"], "response");
    assert_eq!(response["body"], "role agent reply");

    // The role config's `cwd` reached the agent process, with no `--agent-cwd`.
    let observed = std::fs::read_to_string(&captured_cwd).expect("read captured agent cwd");
    assert_eq!(
        std::fs::canonicalize(observed.trim()).expect("canonicalize observed cwd"),
        std::fs::canonicalize(&role_cwd).expect("canonicalize role cwd"),
        "the agent ran in the role-supplied cwd"
    );

    // The seat session (#82) landed in the role home and parses as one session.
    let session = home.session_path("worker", conversation);
    let report = baton::log::parse_sessions(
        std::fs::File::open(&session).expect("open recorded seat session"),
    )
    .expect("seat session parses");
    assert_eq!(
        report.sessions.len(),
        1,
        "one seat session, keyed on the conversation"
    );
    let recorded = &report.sessions[0];
    assert_eq!(recorded.session_id, conversation);
    assert!(recorded.started, "the opening identity marker was written");
    assert_eq!(recorded.turns.len(), 1, "one answered exchange");
    assert_eq!(recorded.turns[0].request.prompt, "hello role host");
}

/// The local-provider role host: with no `--agent-cmd`, the role's identity
/// feeds `BatonConfig::from_lookup`, so the role's `model` and `base_url` from
/// `config.json` are what the provider actually sees.
#[cfg(feature = "local")]
#[test]
fn serve_role_local_provider_uses_role_model_from_config() {
    let home = TempHome::new("role-provider");
    let root = TempMailbox::new("role-provider");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let (base_url, captured) = spawn_recording_provider();

    home.write_role_config(
        "worker",
        &format!(r#"{{"model": "role-config-model", "base_url": "{base_url}"}}"#),
    );

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--role",
        "worker",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "10",
    ]);
    // Hermetic: every provider setting is stripped and only the credential put
    // back, so the role config is the sole source of model and base_url and the
    // provider stays loopback-only.
    strip_provider_env(&mut serve)
        .env("BATON_HOME", &home.path)
        .env("ANTHROPIC_API_KEY", "test-key")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let serve_child = serve.spawn().expect("spawn role local-provider serve");

    let send_output = send_awaiting_reply(&inbox, &outbox, "c-209-provider", "ask the provider");
    let (stop, served) = stop_and_reap(&inbox, serve_child);

    assert!(
        stop.status.success(),
        "serve stop should succeed; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(
        served.status.success(),
        "role serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&served.stderr)
    );
    assert!(
        send_output.status.success(),
        "send should receive a response; stderr: {}",
        String::from_utf8_lossy(&send_output.stderr)
    );

    let response: serde_json::Value =
        serde_json::from_slice(&send_output.stdout).expect("awaited response is JSON");
    assert_eq!(response["kind"], "response");
    assert_eq!(response["body"], "hello from the mock server");

    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "one provider call for one message");
    assert!(
        requests[0].contains(r#""model":"role-config-model""#),
        "the role's model reached the provider; request: {}",
        requests[0]
    );
}

/// Precedence over the role layer: an explicit `--agent-cwd` beats the role
/// config's `cwd` (flag over role).
#[cfg(unix)]
#[test]
fn serve_role_agent_cwd_flag_overrides_role_config_cwd() {
    let home = TempHome::new("role-cwd-flag");
    let root = TempMailbox::new("role-cwd-flag");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let stub = root.path.join("agent-stub");
    let captured_cwd = root.path.join("agent-cwd.txt");
    let role_cwd = root.path.join("role-workdir");
    let flag_cwd = root.path.join("flag-workdir");
    std::fs::create_dir_all(&role_cwd).expect("create role cwd");
    std::fs::create_dir_all(&flag_cwd).expect("create flag cwd");

    write_cwd_recording_stub(&stub, "flag cwd reply");
    home.write_role_config(
        "worker",
        &format!(r#"{{"cwd": "{}"}}"#, role_cwd.to_str().unwrap()),
    );

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--role",
        "worker",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "10",
        "--agent-cwd",
        flag_cwd.to_str().unwrap(),
        "--agent-cmd",
        stub.to_str().unwrap(),
    ]);
    serve
        .env_clear()
        .env("BATON_HOME", &home.path)
        .env("BATON_TEST_CWD", &captured_cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let serve_child = serve.spawn().expect("spawn role serve with --agent-cwd");

    let send_output = send_awaiting_reply(&inbox, &outbox, "c-209-cwd-flag", "which cwd?");
    let (stop, served) = stop_and_reap(&inbox, serve_child);

    assert!(
        stop.status.success(),
        "serve stop should succeed; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(
        served.status.success(),
        "role serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&served.stderr)
    );
    assert!(
        send_output.status.success(),
        "send should receive a response; stderr: {}",
        String::from_utf8_lossy(&send_output.stderr)
    );

    let observed = std::fs::read_to_string(&captured_cwd).expect("read captured agent cwd");
    let observed = std::fs::canonicalize(observed.trim()).expect("canonicalize observed cwd");
    assert_eq!(
        observed,
        std::fs::canonicalize(&flag_cwd).expect("canonicalize flag cwd"),
        "the explicit --agent-cwd wins over the role config"
    );
    assert_ne!(
        observed,
        std::fs::canonicalize(&role_cwd).expect("canonicalize role cwd"),
        "the role config's cwd was not used"
    );
}

/// Precedence over the role layer: `BATON_MODEL` in the environment beats the
/// role config's `model` (env over role), the layered lookup's own contract seen
/// end-to-end through `serve --role`.
#[cfg(feature = "local")]
#[test]
fn serve_role_env_model_overrides_role_config_model() {
    let home = TempHome::new("role-model-env");
    let root = TempMailbox::new("role-model-env");
    let inbox = root.path.join("inbox");
    let outbox = root.path.join("outbox");
    let (base_url, captured) = spawn_recording_provider();

    home.write_role_config(
        "worker",
        &format!(r#"{{"model": "role-config-model", "base_url": "{base_url}"}}"#),
    );

    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--role",
        "worker",
        "--inbox",
        inbox.to_str().unwrap(),
        "--outbox",
        outbox.to_str().unwrap(),
        "--poll-ms",
        "10",
    ]);
    strip_provider_env(&mut serve)
        .env("BATON_HOME", &home.path)
        .env("ANTHROPIC_API_KEY", "test-key")
        .env("BATON_MODEL", "env-model")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let serve_child = serve.spawn().expect("spawn role serve with BATON_MODEL");

    let send_output = send_awaiting_reply(&inbox, &outbox, "c-209-model-env", "which model?");
    let (stop, served) = stop_and_reap(&inbox, serve_child);

    assert!(
        stop.status.success(),
        "serve stop should succeed; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(
        served.status.success(),
        "role serve should exit 0; stderr: {}",
        String::from_utf8_lossy(&served.stderr)
    );
    assert!(
        send_output.status.success(),
        "send should receive a response; stderr: {}",
        String::from_utf8_lossy(&send_output.stderr)
    );

    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "one provider call for one message");
    assert!(
        requests[0].contains(r#""model":"env-model""#),
        "the environment's model wins over the role config; request: {}",
        requests[0]
    );
    assert!(
        !requests[0].contains("role-config-model"),
        "the role config's model was not used; request: {}",
        requests[0]
    );
}

// ---------------------------------------------------------------------------
// `--pretty` global flag (issue #370).
//
// Every user-facing JSON output renders multi-line 2-space-indented under
// `--pretty` and stays byte-identical without it. Each command surface below
// runs the real binary twice — once without the flag, once with — and the two
// parsed outputs must be equal; where the response envelope is minted fresh
// per run (exchange), the per-run volatile fields are normalized first.
// ---------------------------------------------------------------------------

/// Replaces the per-run volatile fields (fresh ids and timings the response
/// construction mints per invocation, plus the mock server's ephemeral port
/// echoed into the in-band request record) with a constant, so two separate
/// runs of the same command compare equal regardless of wall-clock.
#[cfg(feature = "local")]
fn normalize_volatile_fields(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if matches!(
                    key.as_str(),
                    "message_id" | "ts_ms" | "duration_ms" | "base_url"
                ) {
                    *val = serde_json::Value::String("<volatile>".to_string());
                } else {
                    normalize_volatile_fields(val);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                normalize_volatile_fields(item);
            }
        }
        _ => {}
    }
}

#[test]
fn service_status_pretty_round_trips_the_compact_form() {
    let root = TempMailbox::new("service-status-pretty");
    let control = root.path.join("control");
    let control_str = control.to_str().unwrap().to_string();

    let plain = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["service", "status", "--control", control_str.as_str()])
        .env_clear()
        .output()
        .expect("service status runs");
    let pretty = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "service",
            "status",
            "--control",
            control_str.as_str(),
            "--pretty",
        ])
        .env_clear()
        .output()
        .expect("service status --pretty runs");
    assert!(
        plain.status.success() && pretty.status.success(),
        "both status forms exit 0; plain stderr: {}; pretty stderr: {}",
        String::from_utf8_lossy(&plain.stderr),
        String::from_utf8_lossy(&pretty.stderr)
    );

    let plain_text = String::from_utf8_lossy(&plain.stdout);
    let pretty_text = String::from_utf8_lossy(&pretty.stdout);
    assert!(
        pretty_text.trim().contains('\n'),
        "pretty output is multi-line: {pretty_text}"
    );
    let plain_json: serde_json::Value =
        serde_json::from_str(plain_text.trim()).expect("plain output is JSON");
    let pretty_json: serde_json::Value =
        serde_json::from_str(pretty_text.trim()).expect("pretty output is JSON");
    assert_eq!(plain_json, pretty_json, "same status, either formatting");
}

#[test]
fn task_status_pretty_round_trips_the_compact_form() {
    let root = TempMailbox::new("task-status-pretty");
    let control = root.path.join("control");
    let control_str = control.to_str().unwrap().to_string();

    let plain = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["task", "status", "--control", control_str.as_str()])
        .env_clear()
        .output()
        .expect("task status runs");
    let pretty = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "task",
            "status",
            "--control",
            control_str.as_str(),
            "--pretty",
        ])
        .env_clear()
        .output()
        .expect("task status --pretty runs");
    assert!(
        plain.status.success() && pretty.status.success(),
        "both status forms exit 0; plain stderr: {}; pretty stderr: {}",
        String::from_utf8_lossy(&plain.stderr),
        String::from_utf8_lossy(&pretty.stderr)
    );

    let plain_text = String::from_utf8_lossy(&plain.stdout);
    let pretty_text = String::from_utf8_lossy(&pretty.stdout);
    assert!(
        pretty_text.trim().contains('\n'),
        "pretty output is multi-line: {pretty_text}"
    );
    let plain_json: serde_json::Value =
        serde_json::from_str(plain_text.trim()).expect("plain output is JSON");
    let pretty_json: serde_json::Value =
        serde_json::from_str(pretty_text.trim()).expect("pretty output is JSON");
    assert_eq!(plain_json, pretty_json, "same status, either formatting");
}

/// A fixed reply correlated with [`REQUEST_ENVELOPE`]'s `m-1`, seeded into the
/// outbox so `send --await` claims it deterministically — no daemon, no fresh
/// ids, so the pretty and plain runs compare literally.
#[cfg(feature = "local")]
const PRETTY_AWAIT_REPLY: &str = r#"{
    "schema": "baton.message/v1",
    "message_id": "m-1-reply",
    "conversation_id": "conv-1",
    "from": "agent-b",
    "to": "agent-a",
    "in_reply_to": "m-1",
    "kind": "response",
    "body": "pong",
    "ts_ms": 1700000000001,
    "exchange": null
}"#;

#[cfg(feature = "local")]
#[test]
fn send_pretty_await_round_trips_a_seeded_reply() {
    let plain_root = TempMailbox::new("send-pretty-plain");
    let pretty_root = TempMailbox::new("send-pretty-indented");
    let mut stdout_by_form = Vec::new();

    for (root, pretty) in [(&plain_root, false), (&pretty_root, true)] {
        let inbox = root.path.join("inbox");
        let outbox = root.path.join("outbox");
        std::fs::create_dir_all(&outbox).expect("create outbox");
        std::fs::write(outbox.join("m-1.json"), PRETTY_AWAIT_REPLY).expect("seed reply");
        let request_path = root.path.join("request.json");
        std::fs::write(&request_path, REQUEST_ENVELOPE).expect("write request envelope");

        let mut args = vec![
            "send",
            "--in",
            request_path.to_str().unwrap(),
            "--inbox",
            inbox.to_str().unwrap(),
            "--await",
            "--outbox",
            outbox.to_str().unwrap(),
            "--timeout-ms",
            "5000",
        ];
        if pretty {
            args.push("--pretty");
        }
        let out = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(&args)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("send runs");
        assert!(
            out.status.success(),
            "send --await exits 0 (pretty: {pretty}); stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout_by_form.push(String::from_utf8_lossy(&out.stdout).to_string());
    }

    let (plain_text, pretty_text) = (&stdout_by_form[0], &stdout_by_form[1]);
    assert!(
        pretty_text.trim().contains('\n'),
        "pretty reply is multi-line: {pretty_text}"
    );
    let plain_json: serde_json::Value =
        serde_json::from_str(plain_text.trim()).expect("plain reply is JSON");
    let pretty_json: serde_json::Value =
        serde_json::from_str(pretty_text.trim()).expect("pretty reply is JSON");
    assert_eq!(plain_json, pretty_json, "same reply, either formatting");
    assert_eq!(pretty_json["in_reply_to"], "m-1");
}

#[cfg(feature = "local")]
#[test]
fn exchange_pretty_round_trips_the_compact_form_normalized() {
    let plain_server = MockServer::spawn(200, SUCCESS_BODY);
    let plain = run_baton_exchange(plain_server.base_url(), REQUEST_ENVELOPE);
    assert!(
        plain.status.success(),
        "plain exchange exits 0; stderr: {}",
        String::from_utf8_lossy(&plain.stderr)
    );

    let pretty_server = MockServer::spawn(200, SUCCESS_BODY);
    let pretty = run_baton_exchange_args(pretty_server.base_url(), REQUEST_ENVELOPE, &["--pretty"]);
    assert!(
        pretty.status.success(),
        "pretty exchange exits 0; stderr: {}",
        String::from_utf8_lossy(&pretty.stderr)
    );

    let plain_text = String::from_utf8_lossy(&plain.stdout);
    let pretty_text = String::from_utf8_lossy(&pretty.stdout);
    assert!(
        pretty_text.trim().contains('\n'),
        "pretty response is multi-line: {pretty_text}"
    );
    // The response envelope is minted fresh per run (message_id, ts_ms,
    // outcome duration), so compare after normalizing the volatile fields.
    let mut plain_json: serde_json::Value =
        serde_json::from_str(plain_text.trim()).expect("plain output is JSON");
    let mut pretty_json: serde_json::Value =
        serde_json::from_str(pretty_text.trim()).expect("pretty output is JSON");
    normalize_volatile_fields(&mut plain_json);
    normalize_volatile_fields(&mut pretty_json);
    assert_eq!(plain_json, pretty_json, "same response, either formatting");
    assert_eq!(pretty_json["kind"], "response");
    assert_eq!(
        pretty_json["exchange"]["schema"], "baton.exchange/v1",
        "the in-band exchange wrapper survives pretty-printing"
    );
}

/// `baton serve` zeroes a pre-seeded outcome summary **at the readiness
/// barrier**: a launcher that observes the flushed `baton serve: ready` line
/// can read `<inbox>/serve-outcome.json` and must see the fresh state, never
/// the prior lifetime's streak (#391). The summary is captured while the
/// daemon is still live, so the assertion pins the reset to startup —
/// through the real serve path — and not to some later point before exit.
/// Every assert runs after the daemon is reaped, so a failed assertion never
/// leaks a live serve.
#[test]
fn serve_resets_a_seeded_outcome_summary_before_the_readiness_barrier() {
    let root = std::env::temp_dir().join(format!(
        "baton-serve-reset-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is past the epoch")
            .as_nanos(),
    ));
    let inbox = root.join("inbox");
    let outbox = root.join("outbox");
    std::fs::create_dir_all(&inbox).expect("create inbox");
    std::fs::create_dir_all(&outbox).expect("create outbox");

    // A prior lifetime's summary: streak 5 on one identical error.
    let seeded = serde_json::json!({
        "schema": "baton.serve-outcome/v1",
        "last_outcome": "error",
        "last_ts_ms": 1_000u64,
        "error_streak": 5u64,
        "last_error_hash": "sha256:seeded",
        "identical_error_count": 5u64,
        "last_error_diagnostic": "seeded failure",
        "updated_at_ms": 1_000u64,
    });
    std::fs::write(inbox.join("serve-outcome.json"), seeded.to_string())
        .expect("seed the prior lifetime's summary");

    // The inbox holds no pending messages, so the drain idles: the agent
    // command never runs, and the binary answering `--version` is a harmless
    // stand-in for it.
    let mut serve = Command::new(env!("CARGO_BIN_EXE_baton"));
    serve.args([
        "serve",
        "--inbox",
        inbox.to_str().expect("utf-8 inbox path"),
        "--outbox",
        outbox.to_str().expect("utf-8 outbox path"),
        "--poll-ms",
        "20",
        "--agent-cmd",
        env!("CARGO_BIN_EXE_baton"),
        "--agent-arg",
        "--version",
    ]);
    serve
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    serve.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut serve_child = serve.spawn().expect("spawn baton serve");

    // Read the daemon's stdout on a thread: `lines()` blocks, and the
    // readiness wait below needs a deadline, not an unbounded read.
    let stdout = serve_child.stdout.take().expect("piped serve stdout");
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufRead::lines(std::io::BufReader::new(stdout))
            .map_while(std::result::Result::ok)
        {
            if line_tx.send(line).is_err() {
                break; // the test gave up on readiness; nothing left to feed
            }
        }
    });

    // Wait out the readiness barrier the way a launcher does: the flushed
    // `baton serve: ready` line.
    let deadline = std::time::Instant::now() + integration_test_deadline_duration(None);
    let mut reached_barrier = false;
    while std::time::Instant::now() < deadline {
        if let Some(status) = serve_child.try_wait().expect("probe serve liveness") {
            panic!("serve exited before reaching readiness: {status}");
        }
        match line_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok(line) if line.contains("baton serve: ready") => {
                reached_barrier = true;
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Capture the summary while the daemon is still live, so what gets
    // asserted is the state at the barrier.
    let at_barrier = if reached_barrier {
        Some(
            std::fs::read_to_string(inbox.join("serve-outcome.json"))
                .expect("read the summary at the readiness barrier"),
        )
    } else {
        None
    };

    // Cooperative teardown, reaped before asserting on any capture, so a
    // failed assertion cannot leave a live serve behind.
    let stop = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["serve", "--stop", "--inbox", inbox.to_str().unwrap()])
        .output()
        .expect("run baton serve --stop");
    let stop_ok = stop.status.success();
    let served = serve_child.wait_with_output().expect("reap baton serve");
    let stderr = String::from_utf8_lossy(&served.stderr);

    assert!(
        reached_barrier,
        "serve never announced readiness within the deadline"
    );
    assert!(
        stop_ok,
        "cooperative stop succeeds; stderr: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(
        served.status.success(),
        "serve exits 0 on cooperative stop; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("could not reset the serve outcome summary"),
        "a clean startup emits no reset warning; stderr: {stderr}"
    );

    // The barrier-time capture: the seeded streak is already gone from disk.
    let reset: serde_json::Value = serde_json::from_str(
        at_barrier
            .as_deref()
            .expect("read the summary at the barrier"),
    )
    .expect("the reset summary is JSON");
    assert_eq!(reset["schema"], "baton.serve-outcome/v1");
    assert_eq!(reset["last_outcome"], serde_json::Value::Null);
    assert_eq!(reset["last_ts_ms"], serde_json::Value::Null);
    assert_eq!(reset["error_streak"], 0);
    assert_eq!(reset["identical_error_count"], 0);
    assert_eq!(reset["last_error_hash"], serde_json::Value::Null);
    assert_eq!(reset["last_error_diagnostic"], serde_json::Value::Null);
    assert!(
        reset["updated_at_ms"].as_u64().expect("updated_at_ms") > 1_000,
        "the reset write is stamped with the fresh startup time"
    );

    let _ = std::fs::remove_dir_all(&root);
}
