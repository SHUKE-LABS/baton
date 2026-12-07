//! Process identity helpers shared by durable ids and temporary filenames.
//!
//! Linux PID namespaces deliberately reuse small local PIDs (each session's
//! `serve` is PID 1). A PID alone is therefore not a process identity for
//! anything written to a shared filesystem. The numeric scope below combines
//! the kernel PID-namespace inode with the local PID while preserving the
//! existing digits-only id shape on every platform.

use std::process;

/// Reads Linux's numeric PID-namespace identity from `/proc`.
#[cfg(target_os = "linux")]
pub(crate) fn pid_namespace_id() -> Option<u64> {
    let link = std::fs::read_link("/proc/self/ns/pid").ok()?;
    let name = link.file_name()?.to_str()?;
    parse_pid_namespace_id(name)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn pid_namespace_id() -> Option<u64> {
    None
}

/// Returns one numeric scope value suitable for ids and filenames.
pub(crate) fn process_scope_id() -> u128 {
    scoped_process_id(pid_namespace_id(), process::id())
}

fn scoped_process_id(namespace: Option<u64>, pid: u32) -> u128 {
    #[cfg(target_os = "linux")]
    if let Some(namespace) = namespace {
        // PIDs are u32 values, so the lower 32 bits are lossless and the
        // namespace identity cannot collide with another namespace's PID.
        return (u128::from(namespace) << 32) | u128::from(pid);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = namespace;
    u128::from(pid)
}

#[cfg(target_os = "linux")]
fn parse_pid_namespace_id(name: &str) -> Option<u64> {
    let value = name.strip_prefix("pid:[")?.strip_suffix(']')?;
    value.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn pid_namespace_link_parser_reads_numeric_identity() {
        assert_eq!(
            parse_pid_namespace_id("pid:[4026531836]"),
            Some(4_026_531_836)
        );
        assert_eq!(parse_pid_namespace_id("pid:[not-a-number]"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn distinct_namespace_scopes_do_not_share_a_local_pid() {
        let local_pid = 1u128;
        let first = scoped_process_id(Some(100), local_pid as u32);
        let second = scoped_process_id(Some(200), local_pid as u32);
        assert_ne!(first, second);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_scope_falls_back_to_the_local_pid() {
        assert_eq!(scoped_process_id(Some(100), 7), 7);
        assert_eq!(scoped_process_id(Some(200), 7), 7);
    }

    #[test]
    fn current_scope_is_numeric() {
        let rendered = process_scope_id().to_string();
        assert!(!rendered.is_empty());
        assert!(rendered.bytes().all(|byte| byte.is_ascii_digit()));
    }
}
