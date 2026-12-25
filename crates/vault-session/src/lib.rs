//! What the desktop app and the command line have in common: everything between
//! the user and a vault, apart from how it is shown.
//!
//! `flow` carries out commands and says which screen follows, without drawing
//! anything.

pub mod flow;
pub mod local;
pub mod passphrase;
pub mod storage;
pub mod text;
pub mod transfer;
