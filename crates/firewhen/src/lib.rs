//! Wiring: builds the service from its components (SPEC.md).
//!
//! [`Service::start`] opens the history store, loads the config, and starts the action runner,
//! rule engine, triggers, config watcher, self-sampler and HTTP server; [`Service::shutdown`]
//! stops them again. The CLI's local commands ([`validate`], [`vacuum`]), the example seeding
//! and the HTTP [`Client`] used by the other commands live here too, so `main.rs` only parses
//! arguments.

mod client;
mod commands;
mod control;
mod lock;
mod sampler;
mod seed;
mod service;

pub use client::Client;
pub use commands::{Vacuumed, vacuum, validate};
pub use seed::seed_config;
pub use service::{ServeOptions, Service};

/// History database file name inside the data directory (SPEC.md §2).
pub const DB_FILE: &str = "firewhen.db";

/// Config directory name inside the data directory (the `--config` default).
pub const CONFIG_DIR: &str = "config";
