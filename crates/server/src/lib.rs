//! The nix-code server. `engine` turns commands into events and runs provider sessions.

pub mod engine;

pub use engine::{Config, Engine, Error, Launcher, ProcessLauncher};
