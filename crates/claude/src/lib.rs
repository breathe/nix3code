//! Claude Code adapter: one `claude` child process per live session, speaking the CLI's
//! stream-json control protocol. See `spikes/claude-stream/README.md` for the protocol as
//! observed, and `docs/decisions.md` for the choices.

mod assemble;
pub mod auth;
pub mod catalog;
pub mod events;
mod provider;
mod session;
mod spawn;
pub mod testkit;
pub mod wire;

pub use events::{Block, BlockKey, DeltaKind, Event, Outcome, PermissionRequest, TurnEnd};
pub use provider::ClaudeProvider;
pub use session::{Decision, Dir, Error, Session, Tap, Transport};
pub use spawn::{SpawnConfig, Start, child_env};

/// The `claude` version this adapter is tested against; `nix/agents/claude/manifest.json` pins it.
pub const PINNED_VERSION: &str = "2.1.353";

#[cfg(test)]
mod tests {
    #[test]
    fn pin_matches_the_nix_manifest() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../nix/agents/claude/manifest.json")).unwrap();
        assert_eq!(manifest["version"], super::PINNED_VERSION);
    }
}
