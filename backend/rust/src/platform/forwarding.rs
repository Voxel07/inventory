//! The client address behind a reverse proxy, with the Quarkus `quarkus.http.proxy.*` policy.
//!
//! `PROXY_ADDRESS_FORWARDING=true` lets a trusted peer name the client: through `Forwarded`
//! (`PROXY_ALLOW_FORWARDED`, default true) or `X-Forwarded-For` (`PROXY_ALLOW_X_FORWARDED`, default
//! false). `TRUSTED_PROXIES` lists the peers allowed to do so as addresses, CIDR ranges or host names
//! (resolved at startup); empty trusts every peer, as Quarkus does. Without forwarding, or from an
//! untrusted peer, the socket peer is the client.

use std::{
    env,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::OnceLock,
};

use axum::http::HeaderMap;

#[derive(Debug)]
struct Policy {
    forwarding: bool,
    allow_forwarded: bool,
    allow_x_forwarded: bool,
    /// Address and prefix length; empty trusts every peer.
    trusted: Vec<(IpAddr, u8)>,
}

static POLICY: OnceLock<Policy> = OnceLock::new();

fn flag(name: &str, default: bool) -> Result<bool, String> {
    match env::var(name) {
        Err(_) => Ok(default),
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "" => Ok(default),
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(format!("{name} must be true or false")),
        },
    }
}

fn trusted_entry(entry: &str) -> Result<Vec<(IpAddr, u8)>, String> {
    let invalid = || format!("TRUSTED_PROXIES contains an invalid entry: {entry}");
    if let Some((address, prefix)) = entry.split_once('/') {
        let address: IpAddr = address.trim().parse().map_err(|_| invalid())?;
        let prefix: u8 = prefix.trim().parse().map_err(|_| invalid())?;
        let bits = if address.is_ipv4() { 32 } else { 128 };
        if prefix > bits {
            return Err(invalid());
        }
        return Ok(vec![(canonical(address), prefix)]);
    }
    if let Ok(address) = entry.trim_matches(['[', ']']).parse::<IpAddr>() {
        let address = canonical(address);
        return Ok(vec![(address, if address.is_ipv4() { 32 } else { 128 })]);
    }
    let resolved: Vec<(IpAddr, u8)> = (entry, 0)
        .to_socket_addrs()
        .map_err(|_| format!("TRUSTED_PROXIES host {entry} could not be resolved"))?
        .map(|socket| {
            let address = canonical(socket.ip());
            (address, if address.is_ipv4() { 32 } else { 128 })
        })
        .collect();
    tracing::info!(
        host = entry,
        addresses = resolved.len(),
        "Trusted proxy host resolved"
    );
    Ok(resolved)
}

/// Reads the policy once; call it at startup so a bad setting stops the process.
pub(crate) fn configure() -> Result<(), String> {
    let mut trusted = Vec::new();
    for entry in env::var("TRUSTED_PROXIES").unwrap_or_default().split(',') {
        let entry = entry.trim();
        if !entry.is_empty() {
            trusted.extend(trusted_entry(entry)?);
        }
    }
    let policy = Policy {
        forwarding: flag("PROXY_ADDRESS_FORWARDING", false)?,
        allow_forwarded: flag("PROXY_ALLOW_FORWARDED", true)?,
        allow_x_forwarded: flag("PROXY_ALLOW_X_FORWARDED", false)?,
        trusted,
    };
    if policy.forwarding {
        tracing::info!(
            forwarded = policy.allow_forwarded,
            x_forwarded = policy.allow_x_forwarded,
            trusted_proxies = policy.trusted.len(),
            "Proxy address forwarding enabled"
        );
    }
    let _ = POLICY.set(policy);
    Ok(())
}

fn canonical(address: IpAddr) -> IpAddr {
    address.to_canonical()
}

fn contains(network: IpAddr, prefix: u8, address: IpAddr) -> bool {
    match (network, address) {
        (IpAddr::V4(network), IpAddr::V4(address)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            u32::from(network) & mask == u32::from(address) & mask
        }
        (IpAddr::V6(network), IpAddr::V6(address)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            u128::from(network) & mask == u128::from(address) & mask
        }
        _ => false,
    }
}

/// `for=` of the first `Forwarded` element, or the first `X-Forwarded-For` entry, as an address.
fn forwarded_client(policy: &Policy, headers: &HeaderMap) -> Option<IpAddr> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let value = if policy.allow_forwarded
        && let Some(forwarded) = header("forwarded")
    {
        forwarded
            .split([';', ','])
            .map(str::trim)
            .find_map(|pair| {
                pair.split_once('=')
                    .filter(|(key, _)| key.trim().eq_ignore_ascii_case("for"))
                    .map(|(_, value)| value.trim().trim_matches('"'))
            })?
            .to_owned()
    } else if policy.allow_x_forwarded {
        header("x-forwarded-for")?
            .split(',')
            .next()?
            .trim()
            .to_owned()
    } else {
        return None;
    };
    parse_node(&value)
}

/// `192.0.2.1`, `192.0.2.1:8080`, `[2001:db8::1]` or `[2001:db8::1]:8080`; obfuscated nodes are not addresses.
fn parse_node(value: &str) -> Option<IpAddr> {
    if let Some(rest) = value.strip_prefix('[') {
        return rest.split_once(']')?.0.parse().ok().map(canonical);
    }
    if let Ok(address) = value.parse::<IpAddr>() {
        return Some(canonical(address));
    }
    value
        .parse::<SocketAddr>()
        .ok()
        .map(|socket| canonical(socket.ip()))
}

/// The client address of a request whose socket peer is `peer`.
pub(crate) fn client(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let peer = canonical(peer);
    let Some(policy) = POLICY.get() else {
        return peer;
    };
    if !policy.forwarding
        || !(policy.trusted.is_empty()
            || policy
                .trusted
                .iter()
                .any(|(network, prefix)| contains(*network, *prefix, peer)))
    {
        return peer;
    }
    forwarded_client(policy, headers).unwrap_or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(forwarded: bool, x_forwarded: bool, trusted: &[&str]) -> Policy {
        Policy {
            forwarding: true,
            allow_forwarded: forwarded,
            allow_x_forwarded: x_forwarded,
            trusted: trusted
                .iter()
                .flat_map(|entry| trusted_entry(entry).unwrap())
                .collect(),
        }
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn forwarded_names_the_first_client() {
        let policy = policy(true, false, &[]);
        let sent = headers(&[(
            "forwarded",
            "for=\"[2001:db8::7]:4711\";proto=https, for=10.0.0.1",
        )]);
        assert_eq!(forwarded_client(&policy, &sent), "2001:db8::7".parse().ok());
        let sent = headers(&[("forwarded", "proto=https;for=192.0.2.60:1234")]);
        assert_eq!(forwarded_client(&policy, &sent), "192.0.2.60".parse().ok());
        // X-Forwarded-For is ignored unless allowed.
        let sent = headers(&[("x-forwarded-for", "192.0.2.9")]);
        assert_eq!(forwarded_client(&policy, &sent), None);
    }

    #[test]
    fn x_forwarded_for_uses_the_first_entry() {
        let policy = policy(false, true, &[]);
        let sent = headers(&[
            ("x-forwarded-for", "192.0.2.9, 10.0.0.1"),
            ("forwarded", "for=192.0.2.1"),
        ]);
        assert_eq!(forwarded_client(&policy, &sent), "192.0.2.9".parse().ok());
        assert_eq!(
            forwarded_client(&policy, &headers(&[("x-forwarded-for", "unknown")])),
            None
        );
    }

    #[test]
    fn trusted_ranges_match_by_prefix() {
        let policy = policy(true, false, &["172.16.0.0/12", "::1"]);
        let trusted = |peer: &str| {
            let peer: IpAddr = peer.parse().unwrap();
            policy
                .trusted
                .iter()
                .any(|(network, prefix)| contains(*network, *prefix, canonical(peer)))
        };
        assert!(trusted("172.17.0.1"));
        assert!(trusted("::ffff:172.31.255.255"));
        assert!(!trusted("172.32.0.1"));
        assert!(trusted("::1"));
        assert!(!trusted("127.0.0.1"));
        assert!(trusted_entry("10.0.0.0/33").is_err());
    }
}
