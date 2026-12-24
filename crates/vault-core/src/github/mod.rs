//! Talking to GitHub: signing in, pacing requests, and the calls a vault needs.

pub mod auth;
pub mod client;
pub mod pace;
pub mod repo;

/// Public identifier of the GHVault GitHub App. Not a secret.
pub const CLIENT_ID: &str = "Iv23lii2mODbKU3f3YvN";
/// Where a user chooses which repository the app may use.
pub const INSTALL_URL: &str = "https://github.com/apps/ghvault-cold-storage/installations/new";

/// The three hosts involved, so that tests can point them elsewhere.
#[derive(Debug, Clone)]
pub struct Hosts {
    pub web: String,
    pub api: String,
    pub uploads: String,
}

impl Default for Hosts {
    fn default() -> Self {
        Self {
            web: "https://github.com".into(),
            api: "https://api.github.com".into(),
            uploads: "https://uploads.github.com".into(),
        }
    }
}
