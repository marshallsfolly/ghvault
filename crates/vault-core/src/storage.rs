//! How a vault is spread over repositories and releases.

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// The repository that the vault itself is in.
pub const HOME: u64 = 0;
/// How much a repository may hold unless the user says otherwise.
pub const DEFAULT_LIMIT: u64 = 500 << 30;
/// The highest limit that can be chosen for one repository.
pub const MAX_LIMIT: u64 = 2 << 40;
/// GitHub's limit on assets in one release.
pub const MAX_PER_RELEASE: u32 = 1000;

/// Which repository gets the next asset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fill {
    /// The first with room, in the order they were added.
    #[default]
    InOrder,
    /// The one that holds least.
    Evenly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Split {
    /// Assets to put in a release before starting another.
    pub per_release: u32,
    pub fill: Fill,
}

impl Default for Split {
    fn default() -> Self {
        Self {
            per_release: MAX_PER_RELEASE,
            fill: Fill::default(),
        }
    }
}

impl Split {
    pub(crate) fn check(&self) -> Result<()> {
        match self.per_release {
            1..=MAX_PER_RELEASE => Ok(()),
            _ => Err(Error::BadLength),
        }
    }
}

/// A repository that a vault keeps assets in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRepo {
    /// GitHub's number for it, which stays the same if it is renamed, or
    /// [`HOME`].
    pub id: u64,
    /// `owner/name` when it was added. Empty for [`HOME`].
    pub name: String,
    /// Most bytes to put in it.
    pub limit: u64,
}

/// A repository and what is in it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSpace {
    pub id: u64,
    pub name: String,
    pub limit: u64,
    /// Bytes of assets on GitHub.
    pub used: u64,
    pub releases: usize,
    /// Whether GitHub lets us use it at the moment.
    pub reachable: bool,
}

/// Every repository of a vault, the vault's own first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Storage {
    pub repos: Vec<RepoSpace>,
    pub split: Split,
}

impl Storage {
    /// Whether assets of these sizes fit within the limits.
    pub fn fits(&self, sizes: &[u64]) -> bool {
        let mut repos = self.repos.clone();
        sizes
            .iter()
            .all(|size| match pick(&repos, self.split.fill, *size) {
                Some(n) => {
                    repos[n].used += size;
                    true
                }
                None => false,
            })
    }

    /// The repository whose limit could be raised to make room, and the new
    /// limit, which is a multiple of `step` unless that is too high.
    pub fn raise_for(&self, sizes: &[u64], step: u64) -> Option<(u64, u64)> {
        let total: u64 = sizes.iter().sum();
        (0..self.repos.len()).find_map(|n| {
            let mut raised = self.clone();
            let repo = &mut raised.repos[n];
            let needed = repo.used.saturating_add(total);
            repo.limit = needed.next_multiple_of(step).min(MAX_LIMIT);
            let found = (repo.id, repo.limit);
            (found.1 > self.repos[n].limit && raised.fits(sizes)).then_some(found)
        })
    }
}

/// Chooses where an asset goes, or returns `None` if it fits nowhere.
pub(crate) fn pick(repos: &[RepoSpace], fill: Fill, size: u64) -> Option<usize> {
    let has_room = |r: &RepoSpace| r.reachable && r.used.saturating_add(size) <= r.limit;
    let mut open = (0..repos.len()).filter(|n| has_room(&repos[*n]));
    match fill {
        Fill::InOrder => open.next(),
        Fill::Evenly => open.min_by_key(|n| repos[*n].used),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage(fill: Fill, repos: &[(u64, u64, bool)]) -> Storage {
        let repos = repos.iter().zip(0..);
        Storage {
            repos: repos
                .map(|((used, limit, reachable), id)| RepoSpace {
                    id,
                    name: String::new(),
                    limit: *limit,
                    used: *used,
                    releases: 1,
                    reachable: *reachable,
                })
                .collect(),
            split: Split {
                fill,
                ..Split::default()
            },
        }
    }

    #[test]
    fn assets_go_where_the_user_wants_them() {
        let repos = [(5, 10, true), (0, 90, false), (2, 10, true), (9, 90, true)];
        let picked = |fill, size| pick(&storage(fill, &repos).repos, fill, size);
        assert_eq!(picked(Fill::InOrder, 5), Some(0));
        assert_eq!(picked(Fill::InOrder, 6), Some(2));
        assert_eq!(picked(Fill::InOrder, 9), Some(3));
        assert_eq!(picked(Fill::InOrder, 82), None);
        assert_eq!(picked(Fill::Evenly, 5), Some(2));
        assert_eq!(picked(Fill::Evenly, 9), Some(3));
    }

    #[test]
    fn room_is_counted_in_whole_assets() {
        let two = storage(Fill::InOrder, &[(0, 10, true), (0, 10, true)]);
        assert!(two.fits(&[10, 10]));
        assert!(two.fits(&[6, 4, 9]));
        assert!(!two.fits(&[7, 7, 6]), "20 bytes are free, but not together");
    }

    #[test]
    fn a_limit_is_raised_only_as_far_as_allowed() {
        let full = storage(Fill::InOrder, &[(10, 10, false), (10, 10, true)]);
        assert_eq!(full.raise_for(&[5], 8), Some((1, 16)));
        let nearly = MAX_LIMIT - 5;
        let full = storage(Fill::InOrder, &[(nearly, nearly, true)]);
        assert_eq!(full.raise_for(&[5], 1 << 30), Some((0, MAX_LIMIT)));
        assert_eq!(full.raise_for(&[6], 1 << 30), None);
    }
}
