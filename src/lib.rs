//! Eucli CLI release protocol tool.
//!
//! Owns all Eucli CLI channel domain rules — strict `eucli-cli.json`
//! validation, standardized 3-asset Windows x86_64 bundle packaging
//! (`<exe>`, `<id>-v<version>-windows-x86_64.zip`, `SHA256SUMS.txt`), offline
//! verification (including executable version probing), and catalog entry
//! generation — while delegating repository lookup and build/cleanup actions
//! to `eucli-run` and transactional GitHub Release publishing to
//! `eucli-release`.

pub mod catalog;
pub mod cli;
pub mod common;
pub mod config;
pub mod error;
pub mod manifest;
pub mod packager;
pub mod runner;
pub mod verify;
