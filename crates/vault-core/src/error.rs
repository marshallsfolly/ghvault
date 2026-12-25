use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The passphrase or recovery key is wrong, or `vault.json` was altered.
    WrongKey,
    /// Encrypted data was altered, truncated or put in the wrong place.
    Corrupt,
    /// A header is malformed. The text says which part.
    BadHeader(&'static str),
    /// The vault or object was made by a newer version of the format.
    UnsupportedVersion(u32),
    /// A block or object has a length the format does not allow.
    BadLength,
    /// A path is empty, absolute, or has empty, `.` or `..` parts.
    BadPath,
    /// A change does not fit the current index, for example because the file
    /// it refers to is gone.
    Conflict,
    /// The index is older than one this computer has already seen.
    RolledBack,
    /// Reading or writing failed.
    Io(String),
    /// GitHub could not be reached, or the connection broke.
    Offline(String),
    /// GitHub refused a request.
    Http { status: u16, message: String },
    /// GitHub kept limiting requests for longer than we were willing to wait.
    RateLimited,
    /// The GitHub login has expired or was revoked.
    SignedOut,
    /// The user cancelled.
    Cancelled,
    /// The repository has no vault in it.
    NoVault,
    /// The repository already has a vault in it.
    VaultExists,
    /// The repository gives extra room to a vault in another one.
    StorageRepo,
    /// Every repository is at the limit the user set.
    Full,
    /// The passphrase was changed on another computer, and this is the old one.
    PassphraseChanged,
    /// The operating system could not supply random bytes.
    Random,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongKey => f.write_str("wrong passphrase or recovery key"),
            Self::Corrupt => f.write_str("encrypted data is damaged or was altered"),
            Self::BadHeader(what) => write!(f, "invalid header: {what}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported format version {v}"),
            Self::BadLength => f.write_str("invalid data length"),
            Self::BadPath => f.write_str("invalid file path"),
            Self::Conflict => f.write_str("the change does not fit the current vault"),
            Self::RolledBack => f.write_str("the vault index is older than expected"),
            Self::Io(why) => f.write_str(why),
            Self::Offline(why) => write!(f, "cannot reach GitHub: {why}"),
            Self::Http { status, message } => write!(f, "GitHub error {status}: {message}"),
            Self::RateLimited => f.write_str("GitHub is limiting requests, try again later"),
            Self::SignedOut => f.write_str("signed out of GitHub"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::NoVault => f.write_str("this repository has no vault"),
            Self::VaultExists => f.write_str("this repository already has a vault"),
            Self::StorageRepo => {
                f.write_str("this repository gives extra room to a vault in another one")
            }
            Self::Full => f.write_str("every repository has reached its limit"),
            Self::PassphraseChanged => {
                f.write_str("the passphrase was changed on another computer")
            }
            Self::Random => f.write_str("no secure random numbers available"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}
