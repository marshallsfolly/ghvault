//! Vault format, encryption and GitHub access, with no UI dependencies.
//!
//! The format is specified in `docs/vault-format.md`.

pub mod batch;
pub mod compact;
pub mod download;
mod error;
pub mod github;
pub mod header;
mod hex;
pub mod index;
pub mod keys;
pub mod layout;
pub mod login;
pub mod object;
pub mod read;
mod remote;
pub mod segment;
pub mod storage;
pub mod vault;

pub use error::{Error, Result};
