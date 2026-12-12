//! Coarse egress location from the local HTTPS reverse proxy.

use axum::http::HeaderMap;
use maxminddb::{path, Reader};
use rcremote::hub::EgressLocation;
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

const CLIENT_IP_HEADER: &str = "x-rcremote-client-ip";

#[derive(Deserialize)]
pub(crate) struct Config {
    pub database: PathBuf,
    /// The loopback proxy must overwrite X-RCRemote-Client-IP on every request.
    #[serde(default)]
    pub trust_loopback_proxy: bool,
}

pub(crate) struct GeoIp {
    reader: Reader<Vec<u8>>,
}

impl GeoIp {
    pub(crate) fn load(root: &Path, config: Option<&Config>) -> Result<Option<Self>, String> {
        let Some(config) = config.filter(|config| config.trust_loopback_proxy) else {
            return Ok(None);
        };
        let reader = Reader::open_readfile(root.join(&config.database))
            .map_err(|error| format!("无法读取出口地区数据库 / {error}"))?;
        if !matches!(
            reader.metadata.database_type.as_str(),
            "GeoIP2-City"
                | "GeoLite2-City"
                | "GeoIP2-Country"
                | "GeoLite2-Country"
                | "DBIP-Country-Lite"
                | "DBIP-City-Lite"
        ) {
            return Err(
                "出口地区数据库必须为 GeoIP2、GeoLite2 或 DB-IP Lite 的 City/Country MMDB".into(),
            );
        }
        Ok(Some(Self { reader }))
    }

    pub(crate) fn locate(&self, peer: SocketAddr, headers: &HeaderMap) -> Option<EgressLocation> {
        let result = self.reader.lookup(trusted_client_ip(peer, headers)?).ok()?;
        let country: &str = result.decode_path(&path!["country", "iso_code"]).ok()??;
        let subdivision: Option<&str> = result
            .decode_path(&path!["subdivisions", 0, "iso_code"])
            .ok()
            .flatten();
        EgressLocation::from_iso_codes(country, subdivision)
    }
}

/// Observe the TCP peer directly, or use the dedicated header from an opted-in
/// loopback proxy. Public peers cannot override their address with a header.
pub(crate) fn observed_public_ipv4(
    peer: SocketAddr,
    headers: &HeaderMap,
    trust_loopback_proxy: bool,
) -> Option<Ipv4Addr> {
    let ip = peer.ip().to_canonical();
    let observed = if ip.is_loopback() {
        if !trust_loopback_proxy {
            return None;
        }
        trusted_client_ip(peer, headers)?
    } else {
        ip
    };
    match observed {
        IpAddr::V4(ip) if is_public(observed) => Some(ip),
        _ => None,
    }
}

fn trusted_client_ip(peer: SocketAddr, headers: &HeaderMap) -> Option<IpAddr> {
    if !peer.ip().to_canonical().is_loopback() {
        return None;
    }
    let mut values = headers.get_all(CLIENT_IP_HEADER).into_iter();
    let ip = values
        .next()?
        .to_str()
        .ok()?
        .parse::<IpAddr>()
        .ok()?
        .to_canonical();
    if values.next().is_some() || !is_public(ip) {
        return None;
    }
    Some(ip)
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                // This also excludes CGNAT, protocol assignments, benchmarking,
                // multicast, and reserved addresses.
                && !matches!(
                    ip.octets(),
                    [0 | 224..=255, ..]
                        | [100, 64..=127, ..]
                        | [192, 0, 0, _]
                        | [192, 88, 99, _]
                        | [198, 18 | 19, ..]
                )
        }
        IpAddr::V6(ip) => {
            // Consider global unicast only and omit special-purpose subnets.
            let [first, second, ..] = ip.segments();
            first & 0xe000 == 0x2000
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn configuration_requires_an_explicit_proxy_opt_in() {
        let root = Path::new(".");
        assert!(GeoIp::load(root, None).unwrap().is_none());
        let config: Config = serde_json::from_str(r#"{"database":"missing.mmdb"}"#).unwrap();
        assert!(GeoIp::load(root, Some(&config)).unwrap().is_none());
        let config = Config {
            trust_loopback_proxy: true,
            ..config
        };
        assert!(GeoIp::load(root, Some(&config)).is_err());
    }

    #[test]
    fn only_a_loopback_peer_can_supply_the_single_dedicated_header() {
        let local = "127.0.0.1:3210".parse().unwrap();
        let mapped_local = "[::ffff:127.0.0.1]:3210".parse().unwrap();
        let remote = "1.1.1.1:3210".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("8.8.4.4"));
        assert_eq!(trusted_client_ip(local, &headers), None);
        headers.insert(CLIENT_IP_HEADER, HeaderValue::from_static("::ffff:8.8.8.8"));
        assert_eq!(
            trusted_client_ip(local, &headers),
            Some("8.8.8.8".parse().unwrap())
        );
        assert_eq!(
            trusted_client_ip(mapped_local, &headers),
            Some("8.8.8.8".parse().unwrap())
        );
        assert_eq!(trusted_client_ip(remote, &headers), None);
        headers.append(CLIENT_IP_HEADER, HeaderValue::from_static("8.8.4.4"));
        assert_eq!(trusted_client_ip(local, &headers), None);
    }

    #[test]
    fn address_has_to_be_a_public_ip_literal() {
        let local = "[::1]:3210".parse().unwrap();
        let mut headers = HeaderMap::new();
        for rejected in [
            "8.8.8.8, 1.1.1.1",
            "8.8.8.8:443",
            "example.org",
            "[2606:4700::1111]",
            "",
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.17.0.2",
            "192.0.2.5",
            "198.18.1.1",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "::ffff:10.0.0.1",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "2001:db8::1",
            "3fff::1",
        ] {
            headers.insert(CLIENT_IP_HEADER, HeaderValue::from_static(rejected));
            assert_eq!(trusted_client_ip(local, &headers), None, "{rejected}");
        }
        let ipv6 = "2606:4700::1111";
        headers.insert(CLIENT_IP_HEADER, HeaderValue::from_static(ipv6));
        assert_eq!(
            trusted_client_ip(local, &headers),
            Some(ipv6.parse().unwrap())
        );
    }
}
