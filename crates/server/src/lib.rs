//! The nix3code server: `engine` turns commands into events and runs provider sessions;
//! `listener` serves clients over the tailnet; `tailnet` asks Tailscale who they are.

mod admissions;
pub mod config_file;
pub mod confinement;
pub mod devshell;
pub mod domain;
pub mod engine;
pub mod evidence;
pub mod git;
pub mod import;
pub mod listener;
pub mod mcp;
pub mod provable_ops;
pub mod tailnet;
pub mod testkit;

pub use engine::{Config, ConfinementMode, Engine, Error, Launcher, ProcessLauncher, Push};
