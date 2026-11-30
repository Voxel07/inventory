//! Opaque object storage for uploads: a local directory (`MEDIA_MODE=local`, default) or an S3-compatible bucket
//! (`MEDIA_MODE=s3`: `S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION`, `S3_ACCESS_KEY`, `S3_SECRET_KEY`; path-style, plain
//! SigV4-signed requests as Garage expects). Keys are validated relative paths.

use std::path::PathBuf;

use sha2::{Digest, Sha256};

use uuid::Uuid;

/// Allowlisted upload types and the extension stored with them.
pub(crate) const EXTENSIONS: [(&str, &str); 4] = [
    ("image/webp", ".webp"),
    ("image/png", ".png"),
    ("image/jpeg", ".jpg"),
    ("application/pdf", ".pdf"),
];

fn root() -> PathBuf {
    PathBuf::from(
        std::env::var("MEDIA_LOCAL_DIRECTORY")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "data/media".into()),
    )
}

/// The allowlisted type of the content (sniffed from magic bytes), or `None`.
pub(crate) fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']) {
        Some("image/png")
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else if head.starts_with(b"%PDF-") {
        Some("application/pdf")
    } else {
        None
    }
}

pub(crate) fn is_image(content_type: &str) -> bool {
    content_type.to_ascii_lowercase().starts_with("image/")
}

/// Never preserves path syntax; leaves room for the generated key prefix.
pub(crate) fn safe_filename(original: Option<&str>) -> String {
    let name = original
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("upload")
        .replace('\\', "/");
    let name: String = name
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dot = name
        .rfind('.')
        .filter(|&dot| dot > 0 && name.len() - dot <= 10);
    let (base, extension) = match dot {
        Some(dot) => (&name[..dot], &name[dot..]),
        None => (name.as_str(), ""),
    };
    let base: String = base.chars().take(180).collect();
    let base = base.trim_matches('.');
    format!(
        "{}{extension}",
        if base.trim().is_empty() {
            "upload"
        } else {
            base
        }
    )
}

/// The original base name with the extension that matches the sniffed type.
pub(crate) fn file_name(original: Option<&str>, content_type: &str) -> String {
    let name = safe_filename(original);
    let base = match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name.as_str(),
    };
    let extension = EXTENSIONS
        .iter()
        .find(|(kind, _)| *kind == content_type)
        .map_or(".bin", |(_, extension)| extension);
    format!("{base}{extension}")
}

pub(crate) fn content_type_of(key: &str) -> &'static str {
    let lower = key.to_ascii_lowercase();
    EXTENSIONS
        .iter()
        .find(|(_, extension)| lower.ends_with(extension))
        .map(|(kind, _)| *kind)
        .or_else(|| lower.ends_with(".jpeg").then_some("image/jpeg"))
        .unwrap_or("application/octet-stream")
}

pub(crate) fn valid_key(key: &str) -> bool {
    !(key.trim().is_empty()
        || key.len() > 1000
        || key.starts_with('/')
        || key.contains('\\')
        || key
            .chars()
            .any(|c| (c as u32) < 32 || c as u32 == 127 || c == ':' || c == '%')
        || key.split('/').any(|part| {
            part.trim().is_empty()
                || part.len() > 255
                || part == "."
                || part == ".."
                || part.ends_with('.')
                || part.ends_with(' ')
        }))
}

/// `<year>-<uuid>-<safe name>`: the staged-upload key format.
pub(crate) fn allocate_key(original: &str, year: i32) -> String {
    format!(
        "{year}-{}-{}",
        Uuid::new_v4(),
        safe_filename(Some(original))
    )
}

pub(crate) fn is_staged_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    bytes.len() > 42
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..41]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c) || *c == b'-')
        && bytes[41] == b'-'
}

fn path(key: &str) -> std::io::Result<PathBuf> {
    if !valid_key(key) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid media key",
        ));
    }
    Ok(root().join(key))
}

pub(crate) async fn put(key: &str, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(store) = s3()? {
        return store
            .send(
                reqwest::Method::PUT,
                key,
                bytes.to_vec(),
                Some(content_type_of(key)),
                None,
            )
            .await
            .map(drop);
    }
    let target = path(key)?;
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let partial = target.with_extension(format!("partial-{}", Uuid::new_v4().simple()));
    tokio::fs::write(&partial, bytes).await?;
    tokio::fs::rename(&partial, &target).await
}

pub(crate) async fn read(key: &str) -> std::io::Result<Vec<u8>> {
    if let Some(store) = s3()? {
        return store
            .send(reqwest::Method::GET, key, Vec::new(), None, None)
            .await;
    }
    tokio::fs::read(path(key)?).await
}

pub(crate) async fn copy(source: &str, destination: &str) -> std::io::Result<()> {
    if let Some(store) = s3()? {
        path(source)?;
        let copy_source = format!("/{}/{}", store.bucket, encode_path(source));
        let response = store
            .send(
                reqwest::Method::PUT,
                destination,
                Vec::new(),
                None,
                Some(copy_source),
            )
            .await?;
        let document = std::str::from_utf8(&response).unwrap_or_default().trim();
        let result = if document.starts_with("<?xml") {
            document
                .split_once("?>")
                .map_or("", |(_, body)| body.trim())
        } else {
            document
        };
        // S3 can return an XML error after sending HTTP 200.
        if result
            .strip_prefix("<CopyObjectResult")
            .is_some_and(|rest| rest.starts_with('>') || rest.starts_with(char::is_whitespace))
            && result.ends_with("</CopyObjectResult>")
        {
            return Ok(());
        }
        return Err(std::io::Error::other(
            "Object storage copy did not complete",
        ));
    }
    let bytes = read(source).await?;
    put(destination, &bytes).await
}

pub(crate) async fn delete(key: &str) -> std::io::Result<()> {
    if let Some(store) = s3()? {
        return match store
            .send(reqwest::Method::DELETE, key, Vec::new(), None, None)
            .await
        {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other.map(drop),
        };
    }
    match tokio::fs::remove_file(path(key)?).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

struct S3 {
    endpoint: reqwest::Url,
    bucket: String,
    region: String,
    access_key: String,
    secret_key: String,
    client: reqwest::Client,
}

fn setting(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// The configured bucket, or `None` in local mode; S3 mode without credentials is an error, not a fallback.
fn s3() -> std::io::Result<Option<&'static S3>> {
    static STORE: std::sync::OnceLock<Result<Option<S3>, String>> = std::sync::OnceLock::new();
    let store = STORE.get_or_init(|| {
        if !setting("MEDIA_MODE", "local").eq_ignore_ascii_case("s3") {
            return Ok(None);
        }
        let (access_key, secret_key) = (setting("S3_ACCESS_KEY", ""), setting("S3_SECRET_KEY", ""));
        if access_key.is_empty() || secret_key.is_empty() {
            return Err("S3 media storage is not configured".into());
        }
        let endpoint = reqwest::Url::parse(&setting("S3_ENDPOINT", "http://localhost:3900"))
            .map_err(|_| "S3_ENDPOINT is invalid".to_string())?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| "S3 client could not be created".to_string())?;
        Ok(Some(S3 {
            endpoint,
            bucket: setting("S3_BUCKET", "inventory"),
            region: setting("S3_REGION", "garage"),
            access_key,
            secret_key,
            client,
        }))
    });
    store
        .as_ref()
        .map(Option::as_ref)
        .map_err(|message| std::io::Error::other(message.clone()))
}

/// RFC 3986 encoding of each key segment (SigV4 canonical URI).
fn encode_path(key: &str) -> String {
    key.split('/')
        .map(|segment| {
            segment
                .bytes()
                .map(|byte| match byte {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (byte as char).to_string()
                    }
                    other => format!("%{other:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner: Vec<u8> = block.iter().map(|byte| byte ^ 0x36).collect();
    let outer: Vec<u8> = block.iter().map(|byte| byte ^ 0x5c).collect();
    let inner_hash = Sha256::new()
        .chain_update(&inner)
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(&outer)
        .chain_update(inner_hash)
        .finalize()
        .to_vec()
}

impl S3 {
    async fn send(
        &self,
        method: reqwest::Method,
        key: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
        copy_source: Option<String>,
    ) -> std::io::Result<Vec<u8>> {
        path(key)?;
        let uri = format!("/{}/{}", encode_path(&self.bucket), encode_path(key));
        let mut url = self.endpoint.clone();
        url.set_path(&uri);
        let host = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            _ => return Err(std::io::Error::other("S3_ENDPOINT has no host")),
        };
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let time = chrono::DateTime::from_timestamp(seconds as i64, 0).unwrap_or_default();
        let (stamp, day) = (
            time.format("%Y%m%dT%H%M%SZ").to_string(),
            time.format("%Y%m%d").to_string(),
        );
        let payload = hex(&Sha256::digest(&body));
        let mut headers = vec![
            ("host", host),
            ("x-amz-content-sha256", payload.clone()),
            ("x-amz-date", stamp.clone()),
        ];
        if let Some(source) = &copy_source {
            headers.push(("x-amz-copy-source", source.clone()));
        }
        headers.sort();
        let canonical_headers: String = headers
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect();
        let signed = headers
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(";");
        let request = format!("{method}\n{uri}\n\n{canonical_headers}\n{signed}\n{payload}");
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex(&Sha256::digest(request.as_bytes()))
        );
        let mut signing = hmac(
            format!("AWS4{}", self.secret_key).as_bytes(),
            day.as_bytes(),
        );
        for part in [self.region.as_str(), "s3", "aws4_request"] {
            signing = hmac(&signing, part.as_bytes());
        }
        let signature = hex(&hmac(&signing, to_sign.as_bytes()));
        let mut builder = self.client.request(method, url).header(
            "authorization",
            format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}", self.access_key),
        );
        for (name, value) in headers.iter().filter(|(name, _)| *name != "host") {
            builder = builder.header(*name, value);
        }
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        let response = builder
            .body(body)
            .send()
            .await
            .map_err(|_| std::io::Error::other("Object storage is unavailable"))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response
                .bytes()
                .await
                .map_err(|_| std::io::Error::other("Object storage is unavailable"))?
                .to_vec());
        }
        Err(match status.as_u16() {
            404 => std::io::Error::new(std::io::ErrorKind::NotFound, "Media object not found"),
            401 | 403 => std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Object storage access denied",
            ),
            _ => std::io::Error::other("Object storage is unavailable"),
        })
    }
}
