//! The parts of GitHub's API that a vault uses, for one repository.

use std::{collections::BTreeMap, io::Read};

use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use ureq::http::Method;

use super::{
    INSTALL_URL,
    client::{Client, JSON, read_json},
    pace::Cancel,
};
use crate::{Error, Result};

#[derive(Clone)]
pub struct Repo {
    pub(crate) client: Client,
    /// GitHub's number for it, or 0 if that is not known.
    pub(crate) id: u64,
    /// `owner/name`
    name: String,
    branch: String,
}

/// A repository the user has let the app use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoInfo {
    /// Stays the same when it is renamed. Missing from old settings files.
    #[serde(default)]
    pub id: u64,
    pub full_name: String,
    pub private: bool,
    pub default_branch: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub id: u64,
    pub tag_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteAsset {
    pub id: u64,
    pub name: String,
    pub size: u64,
    /// `uploaded`, or `starter` for one that never finished.
    pub state: String,
    /// `sha256:` and hex, when GitHub has worked it out.
    pub digest: Option<String>,
    /// Such as `2026-12-24T03:20:40Z`.
    #[serde(default)]
    pub created_at: String,
}

impl RemoteAsset {
    /// Seconds since 1970 by GitHub's clock, or `None` if it did not say.
    pub(crate) fn created(&self) -> Option<i64> {
        let number =
            |range: std::ops::Range<usize>| self.created_at.get(range)?.parse::<i64>().ok();
        let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
        let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
        // Counting years from March puts the leap day last.
        let (year, month) = match month {
            3.. => (year, month - 3),
            _ => (year - 1, month + 9),
        };
        let leap_days = year / 4 - year / 100 + year / 400;
        let days = year * 365 + leap_days + (153 * month + 2) / 5 + day - 1 - 719_468;
        Some(((days * 24 + hour) * 60 + minute) * 60 + second)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_times_are_understood() {
        let created = |text: &str| {
            let asset = RemoteAsset {
                id: 1,
                name: String::new(),
                size: 0,
                state: String::new(),
                digest: None,
                created_at: text.into(),
            };
            asset.created()
        };
        assert_eq!(created("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(created("2000-02-29T12:00:00Z"), Some(951_825_600));
        assert_eq!(created("2000-03-01T00:00:01Z"), Some(951_868_801));
        assert_eq!(created("2026-12-24T03:20:40Z"), Some(1_798_082_440));
        assert_eq!(created(""), None);
    }
}

/// Where to download an asset from.
#[derive(Debug, Clone)]
pub(crate) struct Link(String);

impl Client {
    /// The page where the user picks which repository the app may use, without
    /// GitHub first asking which account they mean.
    pub fn permission_url(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct User {
            id: u64,
        }
        let User { id } = self.get("/user")?;
        Ok(format!(
            "{INSTALL_URL}/permissions?suggested_target_id={id}"
        ))
    }

    /// Repositories the user has given the app access to.
    pub fn repositories(&self) -> Result<Vec<RepoInfo>> {
        #[derive(Deserialize)]
        struct Installation {
            id: u64,
        }
        let installations: Vec<Installation> =
            self.get_all("/user/installations", "installations")?;
        let mut repos = Vec::new();
        for Installation { id } in installations {
            let path = format!("/user/installations/{id}/repositories");
            repos.extend(self.get_all(&path, "repositories")?);
        }
        Ok(repos)
    }
}

impl Repo {
    pub fn new(client: Client, info: &RepoInfo) -> Self {
        Self {
            client,
            id: info.id,
            name: info.full_name.clone(),
            branch: info.default_branch.clone(),
        }
    }

    /// The same repository, with requests that stop when `cancel` is used.
    pub(crate) fn cancelled_by(&self, cancel: Cancel) -> Self {
        Self {
            client: self.client.cancelled_by(cancel),
            ..self.clone()
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn path(&self, rest: &str) -> String {
        format!("/repos/{}{rest}", self.name)
    }

    fn url(&self, rest: &str) -> String {
        format!("{}{}", self.client.hosts.api, self.path(rest))
    }

    /// The newest commit, or `None` if the repository is empty.
    pub(crate) fn head(&self) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Ref {
            object: Object,
        }
        #[derive(Deserialize)]
        struct Object {
            sha: String,
        }
        let path = self.path(&format!("/git/ref/heads/{}", self.branch));
        match self.client.get::<Ref>(&path) {
            Ok(found) => Ok(Some(found.object.sha)),
            Err(Error::Http {
                status: 404 | 409, ..
            }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Paths of all files in a commit, with their blob ids.
    pub(crate) fn files(&self, commit: &str) -> Result<BTreeMap<String, String>> {
        #[derive(Deserialize)]
        struct Tree {
            tree: Vec<Item>,
            truncated: bool,
        }
        #[derive(Deserialize)]
        struct Item {
            path: String,
            sha: String,
            #[serde(rename = "type")]
            kind: String,
        }
        let path = self.path(&format!("/git/trees/{commit}?recursive=1"));
        let tree: Tree = self.client.get(&path)?;
        if tree.truncated {
            return Err(Error::Offline("the repository has too many files".into()));
        }
        let blobs = tree.tree.into_iter().filter(|i| i.kind == "blob");
        Ok(blobs.map(|i| (i.path, i.sha)).collect())
    }

    pub(crate) fn blob(&self, sha: &str) -> Result<Vec<u8>> {
        let path = self.path(&format!("/git/blobs/{sha}"));
        self.client
            .get_bytes(&path, "application/vnd.github.raw+json")
    }

    /// Adds the first file to an empty repository, which creates its branch.
    pub(crate) fn create_first_file(&self, path: &str, contents: &[u8]) -> Result<()> {
        let body = json!({
            "message": "Create vault",
            "content": BASE64_STANDARD.encode(contents),
            "branch": self.branch,
        });
        let url = self.url(&format!("/contents/{path}"));
        self.client.send(Method::PUT, &url, JSON, Some(&body))?;
        Ok(())
    }

    /// Adds and deletes files in one commit on top of `parent`, and returns the
    /// new commit. Fails with [`Error::Conflict`] if the branch has moved on.
    pub(crate) fn commit(
        &self,
        parent: &str,
        message: &str,
        add: &[(String, &[u8])],
        delete: &[String],
    ) -> Result<String> {
        const QUERY: &str = "mutation($input: CreateCommitOnBranchInput!) \
            { createCommitOnBranch(input: $input) { commit { oid } } }";
        let additions: Vec<_> = add
            .iter()
            .map(|(path, bytes)| json!({ "path": path, "contents": BASE64_STANDARD.encode(bytes) }))
            .collect();
        let deletions: Vec<_> = delete.iter().map(|path| json!({ "path": path })).collect();
        let input = json!({
            "branch": { "repositoryNameWithOwner": self.name, "branchName": self.branch },
            "message": { "headline": message },
            "expectedHeadOid": parent,
            "fileChanges": { "additions": additions, "deletions": deletions },
        });
        let data = self.client.graphql(QUERY, json!({ "input": input }))?;
        let oid = data["createCommitOnBranch"]["commit"]["oid"].as_str();
        oid.map(str::to_owned)
            .ok_or_else(|| Error::Offline("GitHub did not confirm the save".into()))
    }

    pub(crate) fn releases(&self) -> Result<Vec<Release>> {
        self.client.get_all(&self.path("/releases"), "")
    }

    pub(crate) fn create_release(&self, tag: &str) -> Result<Release> {
        let body = json!({
            "tag_name": tag,
            "name": tag,
            "target_commitish": self.branch,
            "body": "Encrypted GHVault data. Deleting this destroys stored files.",
            "make_latest": "false",
        });
        let url = self.url("/releases");
        read_json(&mut self.client.send(Method::POST, &url, JSON, Some(&body))?)
    }

    pub(crate) fn assets(&self, release: u64) -> Result<Vec<RemoteAsset>> {
        let path = self.path(&format!("/releases/{release}/assets"));
        self.client.get_all(&path, "")
    }

    pub(crate) fn delete_release(&self, release: u64) -> Result<()> {
        self.delete(&format!("/releases/{release}"))
    }

    pub(crate) fn delete_asset(&self, asset: u64) -> Result<()> {
        self.delete(&format!("/releases/assets/{asset}"))
    }

    fn delete(&self, path: &str) -> Result<()> {
        let url = self.url(path);
        match self.client.send(Method::DELETE, &url, JSON, None) {
            Ok(_) | Err(Error::Http { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Uploads an asset in a single try.
    pub(crate) fn upload(
        &self,
        release: u64,
        name: &str,
        len: u64,
        body: &mut dyn Read,
    ) -> Result<RemoteAsset> {
        let url = format!(
            "{}{}?name={name}",
            self.client.hosts.uploads,
            self.path(&format!("/releases/{release}/assets"))
        );
        let reply = self.client.upload(&url, len, body)?;
        serde_json::from_slice(&reply)
            .map_err(|_| Error::Offline("unexpected reply from GitHub".into()))
    }

    /// Gets a signed link to an asset. It works without a login for a while.
    pub(crate) fn link(&self, asset: u64) -> Result<Link> {
        let url = self.url(&format!("/releases/assets/{asset}"));
        let reply = self
            .client
            .send(Method::GET, &url, "application/octet-stream", None)?;
        let location = reply.headers().get("location");
        location
            .and_then(|l| l.to_str().ok())
            .map(|l| Link(l.to_owned()))
            .ok_or_else(|| Error::Offline("GitHub gave no download link".into()))
    }

    /// Opens part of an asset. `None` means that the link has expired.
    pub(crate) fn open_link(
        &self,
        link: &Link,
        start: u64,
        end: u64,
    ) -> Result<Option<impl Read + Send + use<>>> {
        let reply = self.client.get_range(&link.0, start, end)?;
        let range = reply.headers().get("content-range");
        let range = range.and_then(|r| r.to_str().ok()).unwrap_or_default();
        match reply.status().as_u16() {
            206 if range.starts_with(&format!("bytes {start}-{}/", end - 1)) => {
                Ok(Some(reply.into_body().into_reader()))
            }
            401 | 403 | 404 | 410 => Ok(None),
            status => Err(Error::Http {
                status,
                message: "unexpected download reply".into(),
            }),
        }
    }
}
