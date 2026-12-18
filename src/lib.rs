//! Eucli CLI release protocol tool.
//!
//! Owns all Eucli CLI channel domain rules — strict `eucli-cli.json`
//! validation, standardized single- or multi-platform bundle packaging
//! (`windows-x86_64`, `linux-x86_64`, `linux-aarch64` archives + standalone
//! executables + unified `SHA256SUMS.txt`), offline verification (including
//! host-platform executable version probing), and catalog entry generation —
//! while delegating repository lookup and build/cleanup actions to `eucli-run`
//! and transactional GitHub Release publishing to `eucli-release`.

pub mod catalog;
pub mod cli;
pub mod common;
pub mod config;
pub mod error;
pub mod manifest;
pub mod packager;
pub mod runner;
pub mod verify;
