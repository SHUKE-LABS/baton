//! Baton: an AI-to-AI harness focused on structured agent communication.
//!
//! This phase establishes stable module boundaries for the single-turn
//! first-prompt / first-reply path. Each module is intentionally thin so later
//! tickets extend it rather than rework it:
//!
//! - [`config`] — environment-backed runtime configuration.
//! - [`converse`] — the governed two-participant conversation driver.
//! - [`model`] — typed prompt/reply structures.
//! - [`transport`] — the provider transport boundary.
//! - [`events`] — structured JSONL recording of each exchange.
//! - [`log`] — reading and rendering the recorded exchange trail.
//! - [`mailbox`] — the crash-safe file-mailbox backing `baton serve`.
//! - `mat` (feature `mat`) — the isolated mat adapter behind `baton mat send`;
//!   core modules never import it.
//! - [`message`] — the `baton.message/v1` A2A peer-message envelope.
//! - [`participant`] — the envelope-in / envelope-out participant seam.
//! - [`roles`] — per-role home directories and layered identity resolution.
//! - [`session`] — the generic `baton.session/v1` manifest behind `send --session`.
//! - [`service`] — the host-owned supervisor for `baton serve` sessions.
//! - [`task`] — the service-owned asynchronous job contract.
//! - [`upgrade`] — `baton upgrade`, the release-archive self-upgrade.
//! - [`error`] — shared error and result types.
//! - [`cli`] — the command-line entry surface.

mod child_output;
pub mod cli;
pub mod config;
pub mod converse;
pub mod error;
pub mod events;
mod identity;
pub mod log;
pub mod mailbox;
#[cfg(feature = "mat")]
pub mod mat;
pub mod message;
pub mod model;
pub mod outcome;
pub mod participant;
pub mod pick;
mod process_tree;
pub mod registry;
pub mod roles;
pub mod service;
pub mod session;
pub mod task;
#[cfg(test)]
mod test_support;
#[cfg(feature = "local")]
pub mod transport;
pub mod upgrade;
