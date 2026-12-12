use super::{Directory, Link, Path, State, DIAL_TIMEOUT};
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::Instant;

// The desktop clients already localize this terminal status.
pub(super) const ADMIN_DISCONNECT_MESSAGE: &str = "已断开远程会话";

#[derive(Serialize)]
pub(crate) struct AdminSession<'a> {
    id: &'a str,
    controller: &'a str,
    controller_id: &'a str,
    host: &'a str,
    host_id: &'a str,
    route: &'static str,
    relay_id: Option<&'a str>,
    state: State,
    bitrate_kbps: Option<u32>,
    duration_seconds: Option<u64>,
}

impl Directory {
    pub(crate) fn admin_sessions(&self, now: Instant) -> Vec<AdminSession<'_>> {
        // Prefer the current route while its replacement is being prepared.
        let mut sessions = BTreeMap::<&str, &Link>::new();
        for link in &self.links {
            let current = sessions.entry(&link.admin_id).or_insert(link);
            if route_order(link) < route_order(current) {
                *current = link;
            }
        }
        sessions
            .into_values()
            .filter_map(|link| {
                let controller = self.sessions.get(&link.controller)?;
                let host = self.sessions.get(&link.host)?;
                let (route, relay_id, bitrate_kbps) = match &link.offer.path {
                    Path::Direct { .. } => ("direct", None, None),
                    Path::Relay { relay, .. } => (
                        "relay",
                        Some(relay.id.as_str()),
                        Some(link.offer.bitrate_kbps),
                    ),
                };
                Some(AdminSession {
                    id: &link.admin_id,
                    controller: &controller.device.name,
                    controller_id: &link.controller,
                    host: &host.device.name,
                    host_id: &link.host,
                    route,
                    relay_id,
                    state: link.state,
                    bitrate_kbps,
                    duration_seconds: link
                        .active_since
                        .map(|start| now.saturating_duration_since(start).as_secs()),
                })
            })
            .collect()
    }

    pub(crate) fn terminate_session(
        &mut self,
        id: &str,
        now: Instant,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        let Some(link) = self
            .links
            .iter()
            .filter(|link| link.admin_id == id)
            .min_by_key(|link| route_order(link))
        else {
            return Ok(false);
        };
        self.store
            .record_admin("session_terminated", id, link.offer.path.node_id(), actor)?;
        self.end_admin_links(now, |link| link.admin_id == id);
        Ok(true)
    }

    pub(crate) fn disconnect_device(
        &mut self,
        id: &str,
        now: Instant,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        if !self.store.device_exists(id)? {
            return Ok(false);
        }
        self.store.record_admin("device_disconnected", id, "", actor)?;
        self.end_admin_links(now, |link| link.controller == id || link.host == id);
        Ok(true)
    }

    pub(crate) fn revoke_device(
        &mut self,
        id: &str,
        now: Instant,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        if !self.store.revoke_as(id, "device_revoked", actor)? {
            return Ok(false);
        }
        // As in refresh_authorizations, remove presence before ticking leases.
        self.sessions.remove(id);
        self.forget_device_updates(id);
        self.boot_leases.remove(id);
        self.tick(now);
        Ok(true)
    }

    pub(super) fn end_admin_links(&mut self, now: Instant, matches: impl Fn(&Link) -> bool) {
        let ended: Vec<_> = self.links.extract_if(.., |link| matches(link)).collect();
        for link in ended {
            // If the transport closes before the controller gets its failure reply,
            // automatic recovery can present a fresh key for the same device pair.
            self.admin_disconnects
                .entry(link.controller.clone())
                .or_default()
                .insert(link.host, now + DIAL_TIMEOUT);
            if link.state != State::Retiring {
                self.notice(
                    &link.controller,
                    &link.slot,
                    &link.request,
                    ADMIN_DISCONNECT_MESSAGE,
                    now,
                );
            }
        }
    }
}

fn route_order(link: &Link) -> (bool, bool) {
    (link.state == State::Retiring, link.slot != link.host)
}
