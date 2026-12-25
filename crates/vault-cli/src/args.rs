//! The command line.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use vault_core::storage::{MAX_LIMIT, MAX_PER_RELEASE};

/// Encrypted cold storage in your own private GitHub repositories
///
/// Exit codes: 0 when everything worked, 1 when it did not, 2 for a mistake in
/// the arguments, and 3 when it finished but left out some files.
#[derive(Debug, Parser)]
#[command(name = "ghvault-cli", version, max_term_width = 90)]
pub struct Args {
    /// Read the passphrase from the first line of this file, or from standard
    /// input if it is `-`. Anyone who can read it can open the vault
    #[arg(
        long,
        global = true,
        value_name = "FILE",
        env = "GHVAULT_PASSPHRASE_FILE",
        conflicts_with = "passphrase_command"
    )]
    pub passphrase_file: Option<PathBuf>,

    /// Read the passphrase from the first line that this command prints, such
    /// as `pass show ghvault`
    #[arg(
        long,
        global = true,
        value_name = "COMMAND",
        env = "GHVAULT_PASSPHRASE_COMMAND"
    )]
    pub passphrase_command: Option<String>,

    /// Unlock with the recovery key. The options above then give that instead
    #[arg(long, global = true)]
    pub recovery_key: bool,

    /// Print results as JSON
    #[arg(long, global = true)]
    pub json: bool,

    /// If GHVault is busy elsewhere on this computer, wait for it
    #[arg(long, global = true)]
    pub wait: bool,

    #[command(subcommand)]
    pub action: Action,
}

#[derive(Debug, Subcommand)]
pub enum Action {
    /// Sign in to GitHub and open a vault, which later commands then use
    Login {
        /// Such as `you/my-vault`. Needed if there are several
        repo: Option<String>,
        /// Make this the main repository if the vault has lost that
        #[arg(long)]
        restore: bool,
    },
    /// Sign in to GitHub and make a vault in a private repository
    Create {
        /// Such as `you/my-vault`
        repo: String,
    },
    /// Forget the GitHub login on this computer
    Logout,
    /// List files and folders
    Ls {
        #[arg(default_value = "")]
        folder: String,
        /// Everything in the folders too
        #[arg(short, long)]
        all: bool,
    },
    /// Show how much is stored, and where
    Status,
    /// Encrypt and store files and folders
    ///
    /// Files that are in the vault already, with the same name, size and time,
    /// are left out, so the same command also carries on with an upload that
    /// stopped. Nothing is replaced: a file that has changed is added next to
    /// the old one, as `name (2)`.
    Add {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Folder in the vault to put them in
        #[arg(long, value_name = "FOLDER", default_value = "")]
        to: String,
    },
    /// Download files and folders. Nothing on this computer is replaced
    Get {
        #[arg(required = true)]
        paths: Vec<String>,
        /// Folder on this computer to put them in
        #[arg(long, value_name = "FOLDER", default_value = ".")]
        to: PathBuf,
    },
    /// Delete files and folders for good
    Rm {
        #[arg(required = true)]
        paths: Vec<String>,
        /// Do not ask first
        #[arg(short, long)]
        yes: bool,
    },
    /// Rename something, or move things into a folder
    Mv {
        #[arg(required = true)]
        from: Vec<String>,
        /// A new path, or a folder. End it with `/` to make a new folder
        to: String,
    },
    /// Free the space that deleted files left behind
    Compact,
    /// Change which repositories the vault uses, and how
    Repo {
        #[command(subcommand)]
        action: RepoAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum RepoAction {
    /// Store files in another private repository too
    Add {
        name: String,
        /// Most to store in it, such as `500GiB` or `2TiB` [default: 500GiB]
        #[arg(long, value_parser = limit)]
        limit: Option<u64>,
    },
    /// Move everything out of a repository and stop using it
    Remove {
        name: String,
        /// Do not ask first
        #[arg(short, long)]
        yes: bool,
    },
    /// Change how much a repository may hold
    Limit {
        name: String,
        /// Such as `500GiB` or `2TiB`, which is the most. 0 keeps new files out
        #[arg(value_parser = limit)]
        limit: u64,
    },
    /// Change how new files are spread out
    #[command(arg_required_else_help = true)]
    Split {
        /// Fill repositories one at a time, or evenly
        #[arg(long)]
        fill: Option<FillChoice>,
        /// Assets to put in a release before starting another
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PER_RELEASE)))]
        per_release: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FillChoice {
    InOrder,
    Evenly,
}

/// Reads a limit in whole GiB or TiB.
fn limit(text: &str) -> Result<u64, String> {
    let lower = text.trim().to_lowercase();
    let digits = lower.trim_end_matches(|c: char| !c.is_ascii_digit());
    let shift = match lower[digits.len()..].trim() {
        "" if digits == "0" => 30,
        "g" | "gib" => 30,
        "t" | "tib" => 40,
        _ => return Err("write it like 500GiB or 2TiB".into()),
    };
    let number: u64 = digits.parse().map_err(|_| "not a whole number")?;
    let bytes = number.checked_mul(1 << shift);
    bytes
        .filter(|b| *b <= MAX_LIMIT)
        .ok_or_else(|| "the most is 2TiB".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_command_line_is_consistent() {
        Args::command().debug_assert();
    }

    #[test]
    fn limits_need_a_unit() {
        assert_eq!(limit("500GiB"), Ok(500 << 30));
        assert_eq!(limit("2 tib"), Ok(MAX_LIMIT));
        assert_eq!(limit("0"), Ok(0));
        for wrong in [
            "",
            "500",
            "1.5TiB",
            "2049GiB",
            "-1GiB",
            "5GB",
            "99999999999TiB",
        ] {
            assert!(limit(wrong).is_err(), "{wrong}");
        }
    }
}
