//! Outbound notification channels: the deployment's ntfy server and personal HTTPS webhooks.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

fn setting(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn public_url() -> String {
    setting("INVENTORY_PUBLIC_URL")
        .unwrap_or_else(|| "http://localhost:5173".into())
        .trim_end_matches('/')
        .to_string()
}

/// The subscribe address shown to users; defaults to the publish URL.
pub(crate) fn ntfy_public_url() -> Option<String> {
    setting("INVENTORY_NOTIFICATION_NTFY_PUBLIC_URL")
        .or_else(|| setting("INVENTORY_NOTIFICATION_NTFY_URL"))
}

pub(crate) fn ntfy_enabled() -> bool {
    setting("INVENTORY_NOTIFICATION_NTFY_URL").is_some()
}

/// Topics the administrator feeds publish to; users must not subscribe others to them.
pub(crate) fn reserved_topic(topic: &str) -> bool {
    [
        ("INVENTORY_NOTIFICATION_NTFY_ITEMS_TOPIC", "inventory-items"),
        (
            "INVENTORY_NOTIFICATION_NTFY_ASSEMBLIES_TOPIC",
            "inventory-assemblies",
        ),
        ("INVENTORY_NOTIFICATION_NTFY_USERS_TOPIC", "inventory-users"),
    ]
    .into_iter()
    .map(|(name, default)| setting(name).unwrap_or_else(|| default.into()))
    .any(|configured| configured.eq_ignore_ascii_case(topic.trim()))
}

pub(crate) fn valid_topic(topic: &str) -> bool {
    (1..=64).contains(&topic.len())
        && topic
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

/// Rejects loopback, private, link-local, carrier-grade NAT, unique-local, documentation and multicast ranges.
pub(crate) fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || a == 0
                || a >= 224
                || a == 100 && (b & 0xc0) == 64
                || a == 192 && (b == 0 && (c == 0 || c == 2) || b == 88 && c == 99)
                || a == 198 && (b == 18 || b == 19 || b == 51 && c == 100)
                || a == 203 && b == 0 && c == 113)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(mapped));
            }
            let raw = v6.octets();
            (raw[0] & 0xe0) == 0x20
                && !(raw[0] == 0x20
                    && raw[1] == 1
                    && ((raw[2] & 0xfe) == 0 || raw[2] == 0x0d && raw[3] == 0xb8))
                && !(raw[0] == 0x20 && raw[1] == 2)
                && !(raw[0] == 0x3f && raw[1] == 0xff && (raw[2] & 0xf0) == 0)
        }
    }
}

pub(crate) struct Target {
    pub(crate) url: reqwest::Url,
    address: SocketAddr,
}

/// The normalized webhook URL; the error names the problem without echoing the URL.
pub(crate) async fn webhook_target(url: &str) -> Result<Target, &'static str> {
    if url.len() > 2048 {
        return Err("Webhook URL is missing or too long");
    }
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| "Webhook URL is not a valid URL")?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err("Webhook URL must start with https://");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Webhook URL must not contain credentials");
    }
    if parsed.fragment().is_some() || parsed.port() == Some(0) {
        return Err("Webhook URL contains an invalid port or fragment");
    }
    if parsed.as_str().len() > 2048 {
        return Err("Webhook URL is too long");
    }
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']']);
    let port = parsed.port().unwrap_or(443);
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "Webhook host could not be resolved")?
        .collect();
    if addresses.is_empty() {
        return Err("Webhook host could not be resolved");
    }
    if addresses.iter().any(|address| !is_public(address.ip())) {
        return Err("Webhook host must be a public internet address");
    }
    Ok(Target {
        url: parsed,
        address: addresses[0],
    })
}

pub(crate) async fn validate_webhook(url: &str) -> Result<String, &'static str> {
    Ok(webhook_target(url).await?.url.to_string())
}

/// Posts to a user-chosen HTTPS endpoint, connecting only to the checked address and never following redirects.
pub(crate) async fn publish_webhook(
    url: &str,
    id: Uuid,
    subject: &str,
    text: &str,
    link: &str,
) -> Result<(), String> {
    let target = webhook_target(url).await.map_err(str::to_string)?;
    let host = target.url.host_str().unwrap_or_default().to_string();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .resolve(&host, target.address)
        .build()
        .map_err(|_| "Webhook request failed".to_string())?;
    let mut message = if subject == text {
        subject.to_string()
    } else {
        format!("{subject}\n\n{text}")
    };
    message.push_str("\n\n");
    message.push_str(link);
    let body = json!({"id":id,"subject":subject,"text":message,"content":message,"url":link});
    let response = client
        .post(target.url)
        .header("Idempotency-Key", id.to_string())
        .json(&body)
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                "Webhook request timed out".to_string()
            } else if error.is_connect() {
                "Webhook connection failed; check that the endpoint is reachable from the backend"
                    .to_string()
            } else {
                "Webhook request failed".to_string()
            }
        })?;
    if !response.status().is_success() {
        return Err(format!(
            "Webhook endpoint returned HTTP {}",
            response.status().as_u16()
        ));
    }
    Ok(())
}

/// Publishes one message to the deployment's ntfy server; `Ok(false)` when the server rejected it.
pub(crate) async fn publish_ntfy(
    topic: &str,
    title: &str,
    text: &str,
    click: Option<&str>,
    tags: &[&str],
) -> Result<bool, String> {
    let server = setting("INVENTORY_NOTIFICATION_NTFY_URL").ok_or("ntfy is not configured")?;
    let url = reqwest::Url::parse(&server).map_err(|_| "ntfy URL is invalid")?;
    match url.scheme() {
        "https" => {}
        "http" => {
            let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
            let addresses =
                tokio::net::lookup_host((host, url.port_or_known_default().unwrap_or(80)))
                    .await
                    .map_err(|_| "ntfy host could not be resolved")?;
            for address in addresses {
                if is_public(address.ip()) {
                    return Err("Plain-HTTP ntfy URLs must point to an internal host".into());
                }
            }
        }
        _ => return Err("ntfy URL requires http or https".into()),
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "ntfy request failed")?;
    let mut body = json!({"topic":topic,"title":title,"message":text,"tags":tags});
    if let Some(click) = click {
        body["click"] = Value::String(click.into());
    }
    let mut request = client.post(url).json(&body);
    if let Some(token) = setting("INVENTORY_NOTIFICATION_NTFY_TOKEN") {
        request = request.bearer_auth(token);
    } else if let Some(user) = setting("INVENTORY_NOTIFICATION_NTFY_USERNAME") {
        request = request.basic_auth(user, setting("INVENTORY_NOTIFICATION_NTFY_PASSWORD"));
    }
    let response = request.send().await.map_err(|_| "ntfy request failed")?;
    Ok(response.status().is_success())
}
