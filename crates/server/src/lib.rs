//! The nix-code server: `engine` turns commands into events and runs provider sessions;
//! `listener` serves clients over the tailnet; `tailnet` asks Tailscale who they are.

pub mod engine;
pub mod listener;
pub mod tailnet;

pub use engine::{Config, Engine, Error, Launcher, ProcessLauncher, Push};
