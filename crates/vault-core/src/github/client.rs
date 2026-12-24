//! Authenticated requests, with retries that respect GitHub's rate limits.

use std::{io::Read, sync::Arc, time::Duration};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use ureq::{
    Agent, Body, SendBody,
    http::{Method, Request, Response},
};

use zeroize::Zeroizing;

use super::{
    Hosts,
    auth::{Auth, TokenStore, Tokens},
    pace::{Cancel, Clock, Pacer, SystemClock},
};
use crate::{Error, Result};

pub(super) const JSON: &str = "application/vnd.github+json";
const API_VERSION: &str = "2022-11-28";
/// Tries for a request that fails without GitHub acting on it.
const TRIES: u32 = 5;
const RATE_LIMIT_TRIES: u32 = 8;
/// Largest reply read into memory. GitHub's own limit for a blob is 100 MB.
const MAX_REPLY: u64 = 110 << 20;

pub(super) fn offline(e: ureq::Error) -> Error {
    Error::Offline(e.to_string())
}

fn agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        // Redirects lead to other hosts, which must not be sent the token.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent(concat!("GHVault/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(20)))
        // Also covers the wait while GitHub processes a large asset.
        .timeout_per_read(Some(Duration::from_secs(300)))
        .timeout_per_write(Some(Duration::from_secs(60)))
        .build()
        .new_agent()
}

/// Cheap to clone. Clones share the login, connections and rate limits.
#[derive(Clone)]
pub struct Client {
    agent: Agent,
    pub(super) hosts: Hosts,
    auth: Arc<Auth>,
    pacer: Arc<Pacer>,
    pub(crate) cancel: Cancel,
}

impl Client {
    /// `tokens` is the saved login, if there is one.
    pub fn new(store: Box<dyn TokenStore>, tokens: Option<Tokens>) -> Self {
        Self::with(
            Hosts::default(),
            super::CLIENT_ID,
            Arc::new(SystemClock),
            store,
            tokens,
        )
    }

    pub fn with(
        hosts: Hosts,
        client_id: &str,
        clock: Arc<dyn Clock>,
        store: Box<dyn TokenStore>,
        tokens: Option<Tokens>,
    ) -> Self {
        let agent = agent();
        let pacer = Arc::new(Pacer::new(clock));
        let auth = Auth::new(
            agent.clone(),
            hosts.clone(),
            client_id,
            pacer.clone(),
            store,
            tokens,
        );
        Self {
            agent,
            hosts,
            auth: Arc::new(auth),
            pacer,
            cancel: Cancel::default(),
        }
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    /// The same client, with requests that stop when `cancel` is used.
    pub fn cancelled_by(&self, cancel: Cancel) -> Self {
        Self {
            cancel,
            ..self.clone()
        }
    }

    /// Milliseconds since 1970.
    pub(crate) fn now(&self) -> u64 {
        self.pacer.now()
    }

    pub(crate) fn backoff(&self, attempt: u32) -> Result<()> {
        let wait = Duration::from_secs(1 << attempt.min(6));
        self.pacer.sleep(wait, &self.cancel)
    }

    /// Sends a request once. A 401 is retried with a renewed login by callers.
    fn send_once(
        &self,
        method: &Method,
        url: &str,
        accept: &str,
        token: &str,
        body: Option<&[u8]>,
    ) -> Result<Response<Body>> {
        let request = Request::builder()
            .method(method)
            .uri(url)
            .header("Accept", accept)
            .header("Authorization", format!("Bearer {token}"))
            .header("X-GitHub-Api-Version", API_VERSION);
        let sent = match body {
            Some(mut bytes) => {
                let request = request
                    .header("Content-Type", "application/json")
                    .header("Content-Length", bytes.len())
                    .body(SendBody::from_reader(&mut bytes));
                self.agent.run(request.map_err(|e| offline(e.into()))?)
            }
            None => {
                let request = request.body(SendBody::none());
                self.agent.run(request.map_err(|e| offline(e.into()))?)
            }
        };
        sent.map_err(offline)
    }

    /// Sends a request, waiting out rate limits and renewing the login.
    ///
    /// Broken connections and server errors are retried only for GET, since
    /// anything else may already have taken effect.
    pub(super) fn send(
        &self,
        method: Method,
        url: &str,
        accept: &str,
        body: Option<&Value>,
    ) -> Result<Response<Body>> {
        let body = body.map(Value::to_string);
        let creates = method == Method::POST || method == Method::PUT;
        let (mut failures, mut limited) = (0, 0);
        let mut rejected: Option<Zeroizing<String>> = None;
        loop {
            self.pacer.wait_turn(creates, &self.cancel)?;
            let token = self.auth.access(rejected.as_ref().map(|t| t.as_str()))?;
            let body = body.as_ref().map(String::as_bytes);
            let sent = self.send_once(&method, url, accept, &token, body);
            let can_repeat = method == Method::GET && failures + 1 < TRIES;
            let mut reply = match sent {
                Err(Error::Offline(_)) if can_repeat => {
                    self.backoff(failures)?;
                    failures += 1;
                    continue;
                }
                other => other?,
            };
            let status = reply.status().as_u16();
            match status {
                200..=399 => return Ok(reply),
                401 if rejected.is_none() => {
                    rejected = Some(token);
                    continue;
                }
                401 => return Err(Error::SignedOut),
                500..=599 if can_repeat => {
                    self.backoff(failures)?;
                    failures += 1;
                    continue;
                }
                _ => {}
            }
            let message = message(&mut reply);
            if !self.note_rate_limit(&reply, &message, limited) {
                return Err(Error::Http { status, message });
            }
            limited += 1;
            if limited == RATE_LIMIT_TRIES {
                return Err(Error::RateLimited);
            }
        }
    }

    /// If GitHub said to slow down, pauses every request and returns true.
    fn note_rate_limit(&self, reply: &Response<Body>, message: &str, attempt: u32) -> bool {
        let status = reply.status().as_u16();
        let number = |name: &str| -> Option<u64> {
            reply
                .headers()
                .get(name)?
                .to_str()
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        let retry_after = number("retry-after");
        let used_up = number("x-ratelimit-remaining") == Some(0);
        let limited = status == 429
            || status == 403
                && (retry_after.is_some()
                    || used_up
                    || message.to_lowercase().contains("rate limit"));
        if !limited {
            return false;
        }
        let now = self.pacer.now();
        let until = match (retry_after, number("x-ratelimit-reset")) {
            (Some(seconds), _) => now + seconds * 1000,
            (None, Some(reset)) if used_up => reset * 1000 + 1000,
            _ => now + (60_000 << attempt.min(6)),
        };
        self.pacer.pause_until(until);
        true
    }

    pub(super) fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}{path}", self.hosts.api);
        read_json(&mut self.send(Method::GET, &url, JSON, None)?)
    }

    pub(super) fn get_bytes(&self, path: &str, accept: &str) -> Result<Vec<u8>> {
        let url = format!("{}{path}", self.hosts.api);
        let mut reply = self.send(Method::GET, &url, accept, None)?;
        let body = reply.body_mut().with_config().limit(MAX_REPLY);
        body.read_to_vec().map_err(offline)
    }

    /// Every item of a paged list. `list` picks the array out of each page.
    pub(super) fn get_all<T: DeserializeOwned>(&self, path: &str, key: &str) -> Result<Vec<T>> {
        const PAGE: usize = 100;
        let mut all = Vec::new();
        for page in 1.. {
            let mut reply: Value = self.get(&format!("{path}?per_page={PAGE}&page={page}"))?;
            let items = if key.is_empty() {
                reply
            } else {
                reply[key].take()
            };
            let items: Vec<T> = serde_json::from_value(items)
                .map_err(|_| Error::Offline("unexpected reply from GitHub".into()))?;
            let last = items.len() < PAGE;
            all.extend(items);
            if last {
                break;
            }
        }
        Ok(all)
    }

    /// Runs a GraphQL mutation. Its errors arrive with a success status.
    pub(super) fn graphql(&self, query: &str, variables: Value) -> Result<Value> {
        let url = format!("{}/graphql", self.hosts.api);
        let body = json!({ "query": query, "variables": variables });
        for attempt in 0..RATE_LIMIT_TRIES {
            let mut reply = self.send(Method::POST, &url, JSON, Some(&body))?;
            let mut result: Value = read_json(&mut reply)?;
            let error = &result["errors"][0];
            let message = error["message"].as_str().unwrap_or_default();
            match error["type"].as_str() {
                _ if error.is_null() => return Ok(result["data"].take()),
                Some("STALE_DATA") => return Err(Error::Conflict),
                Some("RATE_LIMITED") => {
                    let until = self.pacer.now() + (60_000 << attempt.min(6));
                    self.pacer.pause_until(until);
                }
                _ => {
                    return Err(Error::Http {
                        status: 200,
                        message: message.to_owned(),
                    });
                }
            }
        }
        Err(Error::RateLimited)
    }

    /// Streams a body of known length, once. Whatever goes wrong, the caller
    /// has to produce the body again, so there are no retries here.
    pub(super) fn upload(&self, url: &str, len: u64, body: &mut dyn Read) -> Result<Vec<u8>> {
        self.pacer.wait_turn(true, &self.cancel)?;
        let token = self.auth.access(None)?;
        let request = Request::post(url)
            .header("Accept", JSON)
            .header("Authorization", format!("Bearer {}", *token))
            .header("X-GitHub-Api-Version", API_VERSION)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", len)
            .body(SendBody::from_reader(body))
            .map_err(|e| offline(e.into()))?;
        let sent = self.agent.run(request);
        self.cancel.check()?;
        let mut reply = sent.map_err(offline)?;
        let status = reply.status().as_u16();
        if status == 201 {
            return reply.body_mut().read_to_vec().map_err(offline);
        }
        if status == 401 {
            // Renew now, so that the caller's next try has a good login.
            self.auth.access(Some(&token))?;
        }
        let message = message(&mut reply);
        self.note_rate_limit(&reply, &message, 0);
        Err(Error::Http { status, message })
    }

    /// Fetches a byte range from a signed link, without sending the login.
    pub(super) fn get_range(&self, url: &str, start: u64, end: u64) -> Result<Response<Body>> {
        self.cancel.check()?;
        self.agent
            .get(url)
            .header("Range", format!("bytes={start}-{}", end - 1))
            .call()
            .map_err(offline)
    }
}

pub(super) fn read_json<T: DeserializeOwned>(reply: &mut Response<Body>) -> Result<T> {
    let body = reply.body_mut().with_config().limit(MAX_REPLY);
    body.read_json().map_err(offline)
}

fn message(reply: &mut Response<Body>) -> String {
    let body: Option<Value> = reply.body_mut().read_json().ok();
    let message = body.as_ref().and_then(|b| b["message"].as_str());
    message.unwrap_or("no details given").to_owned()
}
