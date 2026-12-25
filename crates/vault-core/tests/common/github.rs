//! A small stand-in for GitHub, on a local port, that can be told to fail.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vault_core::{
    Result,
    github::{
        Hosts,
        auth::{TokenStore, Tokens},
        client::Client,
        pace::Clock,
        repo::{Repo, RepoInfo},
    },
};

/// Time that only passes when something sleeps.
#[derive(Default)]
pub struct FakeClock(AtomicU64);

impl Clock for FakeClock {
    fn now(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    fn sleep(&self, time: Duration) {
        self.0.fetch_add(time.as_millis() as u64, Ordering::Relaxed);
        std::thread::yield_now();
    }
}

#[derive(Clone)]
pub enum Fault {
    /// Reply with this instead.
    Reply(u16, Vec<(&'static str, String)>, &'static str),
    /// Cut the connection part way through the request.
    Drop,
    /// Do what was asked, then cut the connection without replying.
    LoseReply,
    /// Damage the uploaded bytes.
    Damage,
    /// Cut the connection half way through the reply.
    Cut,
}

pub struct Asset {
    pub id: u64,
    pub name: String,
    pub bytes: Vec<u8>,
    /// Milliseconds since 1970.
    pub created: u64,
}

pub struct Release {
    pub id: u64,
    pub tag: String,
    pub assets: Vec<Asset>,
}

pub type Files = BTreeMap<String, Vec<u8>>;

/// What is in a repository other than `me/vault`.
#[derive(Default)]
pub struct Contents {
    pub commits: Vec<Files>,
    pub releases: Vec<Release>,
}

#[derive(Default)]
pub struct State {
    /// Other repositories, by name.
    pub others: BTreeMap<String, Contents>,
    /// Every version of the branch, oldest first.
    pub commits: Vec<Files>,
    /// Which commit the branch shows, if not the newest.
    pub shown: Option<usize>,
    pub releases: Vec<Release>,
    /// Each applies once, to the first request containing its text.
    pub faults: Vec<(&'static str, Fault)>,
    pub log: Vec<String>,
    /// Links made for an earlier generation have expired.
    pub links: u32,
    pub access: u32,
    /// Replies to give while the user has not approved the login yet.
    pub pending: Vec<&'static str>,
    /// What the user lets the app reach.
    pub repositories: Vec<Value>,
    leaked_login: bool,
    clock: Arc<FakeClock>,
    next_id: u64,
}

impl State {
    pub fn files(&self) -> &Files {
        self.commits.last().unwrap()
    }

    pub fn release(&self, tag: &str) -> &Release {
        self.releases.iter().find(|r| r.tag == tag).unwrap()
    }

    pub fn data_assets(&self) -> impl Iterator<Item = &Asset> {
        let releases = self.releases.iter().filter(|r| r.tag != "index");
        releases.flat_map(|r| &r.assets)
    }

    pub fn count(&self, text: &str) -> usize {
        self.log.iter().filter(|l| l.contains(text)).count()
    }

    /// Puts another repository where `me/vault` is, and the other way round.
    fn swap(&mut self, name: &str) {
        let mut other = self.others.remove(name).unwrap_or_default();
        std::mem::swap(&mut other.commits, &mut self.commits);
        std::mem::swap(&mut other.releases, &mut self.releases);
        self.others.insert(name.to_owned(), other);
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

struct Request {
    line: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

fn ok(body: Value) -> Reply {
    reply(200, body)
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.to_string().into_bytes(),
    }
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn repository(name: &str, private: bool) -> Value {
    let id = name
        .bytes()
        .fold(7, |id, b| id * 31 % 1_000_003 + u64::from(b));
    json!({ "id": id, "full_name": name, "private": private, "default_branch": "main" })
}

pub struct GitHub {
    state: Arc<Mutex<State>>,
    pub clock: Arc<FakeClock>,
    base: String,
}

impl Drop for GitHub {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(
                !self.state().leaked_login,
                "sent the login to the download host"
            );
        }
    }
}

#[derive(Clone, Default)]
pub struct Keychain(pub Arc<Mutex<Option<Tokens>>>);

impl TokenStore for Keychain {
    fn save(&self, tokens: &Tokens) -> Result<()> {
        *self.0.lock().unwrap() = Some(tokens.clone());
        Ok(())
    }
    fn forget(&self) -> Result<()> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

impl GitHub {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let clock = Arc::new(FakeClock(AtomicU64::new(1_800_000_000_000)));
        let state = Arc::new(Mutex::new(State {
            clock: clock.clone(),
            access: 1,
            repositories: vec![repository("me/vault", true)],
            ..State::default()
        }));
        let (shared, link_base) = (state.clone(), base.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (state, base) = (shared.clone(), link_base.clone());
                std::thread::spawn(move || serve(&stream, &state, &base));
            }
        });
        Self { state, clock, base }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn fail(&self, on: &'static str, fault: Fault) {
        self.state().faults.push((on, fault));
    }

    pub fn client(&self, keychain: &Keychain) -> Client {
        let tokens = keychain.0.lock().unwrap().clone();
        self.client_with(Box::new(keychain.clone()), tokens)
    }

    pub fn client_with(&self, store: Box<dyn TokenStore>, tokens: Option<Tokens>) -> Client {
        let hosts = Hosts {
            web: self.base.clone(),
            api: self.base.clone(),
            uploads: format!("{}/uploads", self.base),
        };
        Client::with(hosts, "client", self.clock.clone(), store, tokens)
    }

    /// A computer that is signed in.
    pub fn repo_client(&self) -> Client {
        let access = self.state().access;
        let tokens = json!({ "access": format!("access-{access}"), "refresh": "refresh-1", "expires": null });
        let keychain = Keychain::default();
        *keychain.0.lock().unwrap() = Some(serde_json::from_value(tokens).unwrap());
        self.client(&keychain)
    }

    /// The test repository, seen from a computer that is signed in.
    pub fn repo(&self) -> Repo {
        let info = RepoInfo {
            id: 0,
            full_name: "me/vault".into(),
            private: true,
            default_branch: "main".into(),
        };
        Repo::new(self.repo_client(), &info)
    }
}

fn serve(stream: &TcpStream, state: &Mutex<State>, base: &str) -> Option<()> {
    let mut input = BufReader::new(stream);
    let mut output = stream;
    loop {
        let mut line = String::new();
        input.read_line(&mut line).ok().filter(|n| *n > 0)?;
        let line = line.trim().trim_end_matches(" HTTP/1.1").to_owned();
        let mut headers = BTreeMap::new();
        loop {
            let mut header = String::new();
            input.read_line(&mut header).ok()?;
            let Some((name, value)) = header.trim().split_once(':') else {
                break;
            };
            headers.insert(name.to_lowercase(), value.trim().to_owned());
        }
        let fault = {
            let mut state = state.lock().unwrap();
            state.log.push(line.clone());
            let hit = state.faults.iter().position(|(on, _)| line.contains(on));
            hit.map(|i| state.faults.remove(i).1)
        };
        let len = headers
            .get("content-length")
            .map_or(0, |l| l.parse().unwrap());
        let mut body = vec![0; len];
        if matches!(fault, Some(Fault::Drop)) {
            input.read_exact(&mut body[..len / 2]).ok()?;
            return None;
        }
        input.read_exact(&mut body).ok()?;
        if matches!(fault, Some(Fault::Damage)) {
            body[len / 2] ^= 1;
        }
        let request = Request {
            line,
            headers,
            body,
        };
        let reply = match &fault {
            Some(Fault::Reply(status, headers, message)) => Reply {
                headers: headers.clone(),
                ..reply(*status, json!({ "message": message }))
            },
            _ => answer(&request, &mut state.lock().unwrap(), base),
        };
        if matches!(fault, Some(Fault::LoseReply)) {
            return None;
        }
        write!(output, "HTTP/1.1 {} X\r\n", reply.status).ok()?;
        for (name, value) in &reply.headers {
            write!(output, "{name}: {value}\r\n").ok()?;
        }
        write!(output, "Content-Length: {}\r\n\r\n", reply.body.len()).ok()?;
        if matches!(fault, Some(Fault::Cut)) {
            output.write_all(&reply.body[..reply.body.len() / 2]).ok()?;
            return None;
        }
        output.write_all(&reply.body).ok()?;
    }
}

fn iso(millis: u64) -> String {
    let seconds = millis / 1000;
    let is_leap = |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let (mut day, mut year, mut month) = (seconds / 86400, 1970, 0);
    while day >= 365 + u64::from(is_leap(year)) {
        day -= 365 + u64::from(is_leap(year));
        year += 1;
    }
    let mut months = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    months[1] += u64::from(is_leap(year));
    while day >= months[month] {
        day -= months[month];
        month += 1;
    }
    let (hour, minute) = (seconds / 3600 % 24, seconds / 60 % 60);
    let (month, day, second) = (month + 1, day + 1, seconds % 60);
    format!("{year}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn asset_json(asset: &Asset) -> Value {
    json!({
        "id": asset.id, "name": asset.name, "size": asset.bytes.len(),
        "state": "uploaded", "digest": format!("sha256:{}", sha(&asset.bytes)),
        "created_at": iso(asset.created),
    })
}

fn page(items: Vec<Value>, query: &str) -> Vec<Value> {
    let page = query
        .rsplit("&page=")
        .next()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    items.into_iter().skip((page - 1) * 100).take(100).collect()
}

fn answer(request: &Request, state: &mut State, base: &str) -> Reply {
    let missing = || reply(404, json!({ "message": "Not Found" }));
    let (_, url) = request.line.split_once(' ').unwrap();
    let (path, _) = url.split_once('?').unwrap_or((url, ""));
    let login = request.headers.get("authorization");

    if let Some(link) = path.strip_prefix("/cdn/") {
        state.leaked_login |= login.is_some();
        let (generation, id) = link.split_once('/').unwrap();
        if generation != state.links.to_string() {
            return reply(403, json!({}));
        }
        let id: u64 = id.parse().unwrap();
        let others = state.others.values().flat_map(|o| &o.releases);
        let mut assets = state.releases.iter().chain(others).flat_map(|r| &r.assets);
        let Some(asset) = assets.find(|a| a.id == id) else {
            return missing();
        };
        let range = request.headers["range"].strip_prefix("bytes=").unwrap();
        let (start, end) = range.split_once('-').unwrap();
        let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
        let total = asset.bytes.len();
        return Reply {
            status: 206,
            headers: vec![("Content-Range", format!("bytes {start}-{end}/{total}"))],
            body: asset.bytes[start..=end].to_vec(),
        };
    }

    let form = String::from_utf8_lossy(&request.body).into_owned();
    match path {
        "/login/device/code" => {
            return ok(json!({
                "user_code": "ABCD-1234", "verification_uri": "https://github.com/login/device",
                "device_code": "device", "expires_in": 900, "interval": 5,
            }));
        }
        "/login/oauth/access_token" => {
            if form.contains("device_code=device") {
                if !state.pending.is_empty() {
                    return ok(json!({ "error": state.pending.remove(0) }));
                }
            } else if !form.contains(&format!("refresh_token=refresh-{}", state.access)) {
                return ok(json!({ "error": "bad_refresh_token" }));
            } else {
                state.access += 1;
            }
            let n = state.access;
            return ok(json!({
                "access_token": format!("access-{n}"), "refresh_token": format!("refresh-{n}"),
                "expires_in": 28800, "refresh_token_expires_in": 15_897_600,
            }));
        }
        _ => {}
    }
    if login != Some(&format!("Bearer access-{}", state.access)) {
        return reply(401, json!({ "message": "Bad credentials" }));
    }

    match path {
        "/user" => return ok(json!({ "id": 42, "login": "me" })),
        "/user/installations" => return ok(json!({ "installations": [{ "id": 7 }] })),
        "/user/installations/7/repositories" => {
            return ok(json!({ "repositories": state.repositories }));
        }
        "/graphql" => {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let name = &body["variables"]["input"]["branch"]["repositoryNameWithOwner"];
            let name = name.as_str().unwrap();
            if name == "me/vault" {
                return commit(&body, state);
            }
            state.swap(name);
            let reply = commit(&body, state);
            state.swap(name);
            return reply;
        }
        _ => {}
    }

    let upload = path.strip_prefix("/uploads");
    let rest = upload.unwrap_or(path).strip_prefix("/repos/").unwrap();
    let mut parts = rest.splitn(3, '/');
    let name = format!("{}/{}", parts.next().unwrap(), parts.next().unwrap());
    let rest = parts.next().unwrap();
    if name == "me/vault" {
        return in_repo(request, state, base, rest, upload.is_some());
    }
    if !state.repositories.iter().any(|r| r["full_name"] == *name) {
        return missing();
    }
    state.swap(&name);
    let reply = in_repo(request, state, base, rest, upload.is_some());
    state.swap(&name);
    reply
}

/// Answers about the repository that is in `state` itself. `path` is within it.
fn in_repo(request: &Request, state: &mut State, base: &str, path: &str, upload: bool) -> Reply {
    let missing = || reply(404, json!({ "message": "Not Found" }));
    let (method, url) = request.line.split_once(' ').unwrap();
    let (_, query) = url.split_once('?').unwrap_or((url, ""));
    if upload {
        let rest = path.strip_prefix("releases/").unwrap();
        let release: u64 = rest.strip_suffix("/assets").unwrap().parse().unwrap();
        let name = query.strip_prefix("name=").unwrap().to_owned();
        let id = state.id();
        let Some(release) = state.releases.iter_mut().find(|r| r.id == release) else {
            return missing();
        };
        if release.assets.len() >= 1000 || release.assets.iter().any(|a| a.name == name) {
            return reply(422, json!({ "message": "Validation Failed" }));
        }
        let asset = Asset {
            id,
            name,
            bytes: request.body.clone(),
            created: state.clock.now(),
        };
        let described = asset_json(&asset);
        release.assets.push(asset);
        return reply(201, described);
    }

    let parts: Vec<&str> = path.split('/').collect();
    let shown = state.shown.or(state.commits.len().checked_sub(1));
    match (method, parts.as_slice()) {
        ("GET", ["git", "ref", "heads", "main"]) => match shown {
            Some(n) => ok(json!({ "object": { "sha": format!("commit-{n}") } })),
            None => reply(409, json!({ "message": "Git Repository is empty." })),
        },
        ("GET", ["git", "trees", commit]) => {
            let n: usize = commit.strip_prefix("commit-").unwrap().parse().unwrap();
            let mut tree = vec![json!({ "path": "index", "sha": "tree", "type": "tree" })];
            tree.extend(
                (state.commits[n].iter())
                    .map(|(p, b)| json!({ "path": p, "sha": sha(b), "type": "blob" })),
            );
            ok(json!({ "tree": tree, "truncated": false }))
        }
        ("GET", ["git", "blobs", id]) => {
            let mut blobs = state.commits.iter().flat_map(|c| c.values());
            match blobs.find(|b| sha(b) == *id) {
                Some(bytes) => Reply {
                    status: 200,
                    headers: Vec::new(),
                    body: bytes.clone(),
                },
                None => missing(),
            }
        }
        ("PUT", ["contents", file]) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let contents = BASE64_STANDARD.decode(body["content"].as_str().unwrap());
            let files = Files::from([((*file).to_owned(), contents.unwrap())]);
            state.commits.push(files);
            reply(201, json!({}))
        }
        ("GET", ["releases"]) => {
            let releases = state.releases.iter();
            let all = releases.map(|r| json!({ "id": r.id, "tag_name": r.tag }));
            ok(page(all.collect(), query).into())
        }
        ("POST", ["releases"]) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let release = Release {
                id: state.id(),
                tag: body["tag_name"].as_str().unwrap().to_owned(),
                assets: Vec::new(),
            };
            let described = json!({ "id": release.id, "tag_name": release.tag });
            state.releases.push(release);
            reply(201, described)
        }
        ("GET", ["releases", id, "assets"]) => {
            let release = state.releases.iter().find(|r| r.id.to_string() == *id);
            let all = release.unwrap().assets.iter().map(asset_json).collect();
            ok(page(all, query).into())
        }
        ("GET", ["releases", "assets", id]) => Reply {
            status: 302,
            headers: vec![("Location", format!("{base}/cdn/{}/{id}", state.links))],
            body: Vec::new(),
        },
        ("DELETE", ["releases", id]) => {
            state.releases.retain(|r| r.id.to_string() != *id);
            Reply {
                status: 204,
                headers: Vec::new(),
                body: Vec::new(),
            }
        }
        ("DELETE", ["releases", "assets", id]) => {
            for release in &mut state.releases {
                release.assets.retain(|a| a.id.to_string() != *id);
            }
            Reply {
                status: 204,
                headers: Vec::new(),
                body: Vec::new(),
            }
        }
        _ => panic!("unexpected request: {}", request.line),
    }
}

fn commit(body: &Value, state: &mut State) -> Reply {
    let input = &body["variables"]["input"];
    assert_eq!(input["branch"]["branchName"], "main");
    let newest = format!("commit-{}", state.commits.len() - 1);
    if input["expectedHeadOid"] != newest.as_str() {
        return ok(json!({
            "data": null, "errors": [{ "type": "STALE_DATA", "message": "Expected branch to point to" }],
        }));
    }
    let mut files = state.files().clone();
    let list = |key: &str| input["fileChanges"][key].as_array().unwrap().clone();
    for add in list("additions") {
        let contents = BASE64_STANDARD.decode(add["contents"].as_str().unwrap());
        files.insert(add["path"].as_str().unwrap().to_owned(), contents.unwrap());
    }
    let mut deleted = BTreeSet::new();
    for delete in list("deletions") {
        let path = delete["path"].as_str().unwrap().to_owned();
        assert!(files.remove(&path).is_some(), "deleted a missing file");
        deleted.insert(path);
    }
    state.commits.push(files);
    let oid = format!("commit-{}", state.commits.len() - 1);
    ok(json!({ "data": { "createCommitOnBranch": { "commit": { "oid": oid } } } }))
}
