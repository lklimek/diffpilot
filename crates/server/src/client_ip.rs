//! Client address hints from an explicitly trusted TCP peer.

use std::net::{IpAddr, SocketAddr};

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};

use crate::config::Config;

const XFF: &str = "x-forwarded-for";
const CLOUDFLARE_IP: &str = "cf-connecting-ip";
const MAX_LOGGED_XFF_ENTRIES: usize = 16;

fn peer_address(extensions: &Extensions) -> Option<IpAddr> {
    let ConnectInfo(peer) = extensions.get::<ConnectInfo<SocketAddr>>()?;
    Some(peer.ip().to_canonical())
}

fn is_trusted(ip: IpAddr, config: &Config) -> bool {
    config.trusted_proxies.iter().any(|net| net.contains(&ip))
}

pub(crate) fn trusted_peer(extensions: &Extensions, config: &Config) -> bool {
    peer_address(extensions).is_some_and(|peer| is_trusted(peer, config))
}

fn parse_ip(value: &str) -> Option<IpAddr> {
    Some(value.trim().parse::<IpAddr>().ok()?.to_canonical())
}

fn cloudflare_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let mut values = headers.get_all(CLOUDFLARE_IP).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    parse_ip(value.to_str().ok()?)
}

fn forwarded_ip(headers: &HeaderMap, config: &Config) -> Option<IpAddr> {
    for value in headers.get_all(XFF).iter().rev() {
        for entry in value.to_str().ok()?.rsplit(',') {
            let ip = parse_ip(entry)?;
            if !is_trusted(ip, config) {
                return Some(ip);
            }
        }
    }
    None
}

pub(crate) fn resolve(
    headers: &HeaderMap,
    extensions: &Extensions,
    config: &Config,
) -> Option<IpAddr> {
    let peer = peer_address(extensions)?;
    if !is_trusted(peer, config) {
        return Some(peer);
    }
    let preferred = config
        .prefer_cloudflare_client_ip
        .then(|| cloudflare_ip(headers))
        .flatten();
    Some(
        preferred
            .or_else(|| forwarded_ip(headers, config))
            .unwrap_or(peer),
    )
}

pub(crate) fn log_probe(headers: &HeaderMap, extensions: &Extensions, config: &Config) {
    if !tracing::enabled!(tracing::Level::DEBUG) || !trusted_peer(extensions, config) {
        return;
    }
    let mut entries = headers
        .get_all(XFF)
        .iter()
        .flat_map(|value| value.to_str().unwrap_or_default().split(','));
    let xff: Vec<_> = entries
        .by_ref()
        .take(MAX_LOGGED_XFF_ENTRIES)
        .map(|entry| parse_ip(entry).map_or_else(|| "<invalid>".to_owned(), |ip| ip.to_string()))
        .collect();
    tracing::debug!(
        peer = ?peer_address(extensions),
        xff = %xff.join(", "),
        xff_truncated = entries.next().is_some(),
        cf_connecting_ip_present = headers.contains_key(CLOUDFLARE_IP),
        client_ip = ?resolve(headers, extensions, config),
        "Proxy headers on liveness request"
    );
}
