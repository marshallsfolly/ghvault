//! Signing in with GitHub's device flow, and keeping the login fresh.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use ureq::Agent;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::{
    Hosts,
    client::offline,
    pace::{Cancel, Pacer},
};
use crate::{Error, Result};

/// Renew this long before a token expires.
const MARGIN: u64 = 5 * 60 * 1000;

/// A GitHub login. Never store it unencrypted: see [`crate::login`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Tokens {
    access: String,
    /// Can be used once: renewing gives a new one.
    refresh: Option<String>,
    /// Milliseconds since 1970.
    expires: Option<u64>,
}

/// Keeps the login between runs.
pub trait TokenStore: Send + Sync {
    fn save(&self, tokens: &Tokens) -> Result<()>;
    fn forget(&self) -> Result<()>;
}

/// What to show the user while they approve the login.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_uri: String,
    device_code: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
}

impl TokenReply {
    fn tokens(&mut self, now: u64) -> Option<Tokens> {
        Some(Tokens {
            access: self.access_token.take()?,
            refresh: self.refresh_token.take(),
            expires: self.expires_in.map(|s| now + s * 1000),
        })
    }
}

/// Signs in, and hands out access tokens that are valid right now.
pub struct Auth {
    agent: Agent,
    hosts: Hosts,
    client_id: String,
    pacer: Arc<Pacer>,
    store: Box<dyn TokenStore>,
    tokens: Mutex<Option<Tokens>>,
}

impl Auth {
    pub fn new(
        agent: Agent,
        hosts: Hosts,
        client_id: &str,
        pacer: Arc<Pacer>,
        store: Box<dyn TokenStore>,
        tokens: Option<Tokens>,
    ) -> Self {
        Self {
            agent,
            hosts,
            client_id: client_id.to_owned(),
            pacer,
            store,
            tokens: Mutex::new(tokens),
        }
    }

    fn post<T: for<'de> Deserialize<'de>>(&self, path: &str, form: &[(&str, &str)]) -> Result<T> {
        let mut reply = self
            .agent
            .post(format!("{}{path}", self.hosts.web))
            .header("Accept", "application/json")
            .send_form(form.iter().copied())
            .map_err(offline)?;
        let status = reply.status().as_u16();
        if status != 200 {
            return Err(Error::Http {
                status,
                message: "sign-in failed".into(),
            });
        }
        reply.body_mut().read_json().map_err(offline)
    }

    pub fn signed_in(&self) -> bool {
        self.lock().is_some()
    }

    /// Uses a login that was kept from an earlier run.
    pub fn resume(&self, tokens: Tokens) {
        *self.lock() = Some(tokens);
    }

    /// Hands the current login to the store again, once it is able to keep it.
    pub fn keep(&self) -> Result<()> {
        match self.lock().as_ref() {
            Some(tokens) => self.store.save(tokens),
            None => Ok(()),
        }
    }

    /// Drops the login from memory, but not from the store.
    pub fn suspend(&self) {
        *self.lock() = None;
    }

    /// Forgets the login on this computer. The user can also revoke it in their
    /// GitHub settings.
    pub fn sign_out(&self) -> Result<()> {
        *self.lock() = None;
        self.store.forget()
    }

    /// Starts a login. Show the code, then call [`Auth::finish_login`].
    pub fn start_login(&self) -> Result<DeviceCode> {
        self.post("/login/device/code", &[("client_id", &self.client_id)])
    }

    /// Waits for the user to approve the login on GitHub's website.
    pub fn finish_login(&self, code: &DeviceCode, cancel: &Cancel) -> Result<()> {
        let deadline = self.pacer.now() + code.expires_in * 1000;
        let mut interval = code.interval.max(1);
        while self.pacer.now() < deadline {
            self.pacer.sleep(Duration::from_secs(interval), cancel)?;
            let reply = self.post::<TokenReply>(
                "/login/oauth/access_token",
                &[
                    ("client_id", &self.client_id),
                    ("device_code", &code.device_code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
            );
            let mut reply = match reply {
                Err(Error::Offline(_)) => continue,
                other => other?,
            };
            if let Some(tokens) = reply.tokens(self.pacer.now()) {
                self.store.save(&tokens)?;
                *self.lock() = Some(tokens);
                return Ok(());
            }
            match reply.error.as_deref() {
                Some("authorization_pending") => {}
                Some("slow_down") => interval += 5,
                Some("access_denied") => return Err(Error::Cancelled),
                _ => return Err(Error::SignedOut),
            }
        }
        Err(Error::SignedOut)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Tokens>> {
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A token to send with a request. `rejected` is one GitHub just refused,
    /// which forces a renewal even if it looked valid.
    pub(super) fn access(&self, rejected: Option<&str>) -> Result<Zeroizing<String>> {
        // Held while renewing, so that threads do not each use up the
        // single-use refresh token.
        let mut guard = self.lock();
        let tokens = guard.as_ref().ok_or(Error::SignedOut)?;
        let expired = tokens
            .expires
            .is_some_and(|at| at < self.pacer.now() + MARGIN);
        if !expired && rejected != Some(&tokens.access) {
            return Ok(Zeroizing::new(tokens.access.clone()));
        }
        let refresh = tokens.refresh.clone().ok_or(Error::SignedOut)?;
        let refresh = Zeroizing::new(refresh);
        let mut reply: TokenReply = self.post(
            "/login/oauth/access_token",
            &[
                ("client_id", &self.client_id),
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
            ],
        )?;
        let tokens = reply.tokens(self.pacer.now()).ok_or(Error::SignedOut)?;
        let access = Zeroizing::new(tokens.access.clone());
        let saved = self.store.save(&tokens);
        *guard = Some(tokens);
        saved?;
        Ok(access)
    }
}
