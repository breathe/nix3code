//! Claude Code adapter: one `claude` child process per live session, speaking the CLI's
//! stream-json control protocol. See `spikes/claude-stream/README.md` for the protocol as
//! observed, and `docs/decisions.md` for the choices.

/// The `claude` version this adapter is tested against; `nix/claude-manifest.json` pins it.
pub const PINNED_VERSION: &str = "2.1.331";
