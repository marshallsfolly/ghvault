//! Vault format, encryption and GitHub access, with no UI dependencies.
//!
//! The format is specified in `docs/vault-format.md`.

mod error;
pub mod header;
mod hex;
pub mod keys;
pub mod layout;
pub mod object;

pub use error::{Error, Result};
