use super::{Directory, State as LinkState, OFFLINE_AFTER};
use crate::{bearer, database_error, location, store::token_hash, App};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::Json;
use rcremote::{hub::Path, relay::valid_secret};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Instant;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateRequest {
    pub(super) id: String,
    pub(super) address: SocketAddrV4,
}

#[derive(Serialize)]
pub(crate) struct CandidateReply {
    peer: Option<SocketAddrV4>,
}

pub(crate) async fn exchange_direct_candidate(
    State(app): State<App>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<CandidateRequest>,
) -> Result<
    (
        [(header::HeaderName, &'static str); 1],
        Json<CandidateReply>,
    ),
    StatusCode,
> {
    let token = bearer(&headers)?;
    let observed = location::observed_public_ipv4(remote, &headers, app.geoip.is_some());
    let peer =
        app.directory
            .lock()
            .unwrap()
            .direct_candidate(token, request, observed, |account| app.admits(account))?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(CandidateReply { peer }),
    ))
}

impl Directory {
    pub(super) fn direct_candidate(
        &mut self,
        token: &str,
        request: CandidateRequest,
        observed: Option<Ipv4Addr>,
        admits: impl Fn(u64) -> bool,
    ) -> Result<Option<SocketAddrV4>, StatusCode> {
        let user = self
            .store
            .user(&token_hash(token))
            .map_err(database_error)?
            .filter(|user| admits(user.account))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        if !valid_secret(&request.id) || request.address.port() == 0 {
            return Err(StatusCode::BAD_REQUEST);
        }
        if observed != Some(*request.address.ip()) {
            return Err(StatusCode::FORBIDDEN);
        }

        let rejected = StatusCode::NOT_FOUND;
        let index = self
            .links
            .iter()
            .position(|link| {
                link.offer.id == request.id
                    && (link.controller == user.id || link.host == user.id)
                    && matches!(link.state, LinkState::Ready | LinkState::Dialing)
                    && matches!(&link.offer.path, Path::Direct { .. })
            })
            .ok_or(rejected)?;
        let link = &self.links[index];
        let side = usize::from(link.host == user.id);
        let (controller, host) = self
            .authorized_pair(&link.controller, &link.host)
            .ok_or(rejected)?;
        let participants = [(&link.controller, controller), (&link.host, host)];
        if participants[side].1.owner != user.account
            || !supports_nat_attempt(&controller.device.version)
            || !supports_nat_attempt(&host.device.version)
        {
            return Err(rejected);
        }

        // Confirm both device credentials against the store on every exchange.
        // In-memory sync leases alone may briefly outlive revocation or expiry.
        let ids = serde_json::json!([link.controller, link.host]).to_string();
        let active = self.store.active_devices(&ids).map_err(database_error)?;
        let now = Instant::now();
        if now >= link.deadline
            || participants.iter().any(|(id, session)| {
                now.saturating_duration_since(session.updated) >= OFFLINE_AFTER
                    || !admits(session.owner)
                    || !active
                        .iter()
                        .any(|(active_id, owner)| active_id == *id && *owner == session.owner)
            })
        {
            return Err(rejected);
        }

        let candidates = &mut self.links[index].direct_candidates;
        let peer = candidates[1 - side];
        if peer == Some(request.address)
            || candidates[side].is_some_and(|prior| prior != request.address)
        {
            return Err(StatusCode::CONFLICT);
        }
        // Pin one address per side for this offer. A retry can retrieve the
        // peer's value without turning the authorized IP into a port sweep.
        candidates[side] = Some(request.address);
        Ok(peer)
    }
}

pub(super) fn supports_nat_attempt(version: &str) -> bool {
    let mut components = version.split('.');
    let mut parsed = [0_u32; 3];
    for number in &mut parsed {
        let Some(component) = components.next() else {
            return false;
        };
        if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        let Ok(value) = component.parse() else {
            return false;
        };
        *number = value;
    }
    components.next().is_none() && parsed >= [1, 8, 40]
}
