use crate::{bearer_value, database_error, store::token_hash, App};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use rcremote::relay::valid_secret;
use serde::Deserialize;
use std::collections::HashMap;
use std::time::Instant;

const TOKEN_PREFIX: &str = "rcr-boot-";

#[derive(Default, Deserialize)]
#[serde(try_from = "HashMap<String, String>")]
pub(crate) struct Registrations(HashMap<[u8; 32], String>);

impl TryFrom<HashMap<String, String>> for Registrations {
    type Error = &'static str;

    fn try_from(entries: HashMap<String, String>) -> Result<Self, Self::Error> {
        let mut registrations = HashMap::with_capacity(entries.len());
        for (hex, id) in entries {
            if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("boot_presence keys must be 64-digit SHA-256 hex digests");
            }
            if !valid_secret(&id) {
                return Err("boot_presence values must be organization device IDs");
            }
            let mut hash = [0; 32];
            for (byte, offset) in hash.iter_mut().zip((0..64).step_by(2)) {
                *byte = u8::from_str_radix(&hex[offset..offset + 2], 16)
                    .map_err(|_| "invalid boot_presence digest")?;
            }
            if registrations.insert(hash, id).is_some() {
                return Err("duplicate boot_presence digest");
            }
        }
        Ok(Self(registrations))
    }
}

impl Registrations {
    pub(crate) fn device(&self, token: &str) -> Option<&str> {
        if !token.strip_prefix(TOKEN_PREFIX).is_some_and(valid_secret) {
            return None;
        }
        self.0.get(&token_hash(token)).map(String::as_str)
    }
}

pub(crate) async fn heartbeat(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let token = bearer_value(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let accepted = app
        .directory
        .lock()
        .unwrap()
        .boot_heartbeat(token, Instant::now(), |account| app.admits(account))
        .map_err(database_error)?;
    if accepted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}
