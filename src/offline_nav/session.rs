//! Login for the offline page. Every user may view and configure everything.
use super::settings;
use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const COOKIE: &str = "offline_nav_session";
const LIFETIME: Duration = Duration::from_secs(7 * 86_400);
const MAX_SESSIONS: usize = 1_000;

struct Session {
    username: String,
    /// The hash at login: changing the password or removing the user ends it.
    password_hash: String,
    expires: Instant,
}

/// Kept in memory only; restarting the page signs everyone out.
#[derive(Default)]
pub struct Sessions {
    active: Mutex<HashMap<Vec<u8>, Session>>,
    /// One password check at a time, and a pause after a wrong one.
    login: tokio::sync::Mutex<()>,
}

pub fn token(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|part| part.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

pub fn cookie(token: &str) -> String {
    let age = if token.is_empty() {
        0
    } else {
        LIFETIME.as_secs()
    };
    format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}")
}

impl Sessions {
    pub async fn login(
        &self,
        data: &Path,
        username: &str,
        password: String,
    ) -> Result<Option<String>> {
        let _turn = self.login.lock().await;
        let stored = settings::load(data)?.users.get(username).cloned();
        let hash = stored.clone();
        let valid = tokio::task::spawn_blocking(move || {
            settings::check_password(stored.as_ref(), &password)
        })
        .await?;
        let (true, Some(password_hash)) = (valid, hash) else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            return Ok(None);
        };
        let token = crate::auth::new_session_token();
        let now = Instant::now();
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|_, session| session.expires > now);
        if active.len() >= MAX_SESSIONS {
            active.clear();
        }
        active.insert(
            crate::auth::token_hash(&token),
            Session {
                username: username.to_string(),
                password_hash,
                expires: now + LIFETIME,
            },
        );
        Ok(Some(token))
    }

    pub fn user(&self, data: &Path, token: &str) -> Result<Option<String>> {
        let users = settings::load(data)?.users;
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        Ok(active
            .get(&crate::auth::token_hash(token))
            .filter(|session| {
                session.expires > Instant::now()
                    && users.get(&session.username) == Some(&session.password_hash)
            })
            .map(|session| session.username.clone()))
    }

    pub fn logout(&self, token: &str) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&crate::auth::token_hash(token));
    }

    /// Keep the acting user signed in after changing their own password.
    pub fn refresh(&self, token: &str, password_hash: String) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = active.get_mut(&crate::auth::token_hash(token)) {
            session.password_hash = password_hash;
        }
    }
}
