use super::models::MAX_WIRE_BYTES;
use anyhow::{Context as _, Result, bail, ensure};
use percent_encoding::percent_decode_str;
use reqwest::{Client, Method, Response, StatusCode, Url, header};
use reqwest_dav::list_cmd::ListMultiStatus;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::IpAddr,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

static COOLDOWNS: LazyLock<Mutex<BTreeMap<String, Instant>>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

const PROPFIND: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:getetag/><D:resourcetype/></D:prop></D:propfind>"#;

#[derive(Debug)]
pub struct DavFailure {
    pub code: &'static str,
    pub status: Option<u16>,
    pub retry_after: Option<String>,
}
impl fmt::Display for DavFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code)
    }
}
impl std::error::Error for DavFailure {}

#[derive(Clone)]
pub struct WebdavClient {
    client: Client,
    base: Url,
    username: String,
    password: String,
    collections: Vec<Url>,
}

#[derive(Clone, Debug)]
pub struct RemoteObject {
    pub body: Vec<u8>,
    pub etag: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ListEntry {
    pub name: String,
    pub etag: Option<String>,
    pub collection: bool,
}
#[derive(Clone, Debug)]
pub struct ReadSnapshot {
    pub entries: Vec<ListEntry>,
    pub meta: Option<RemoteObject>,
}

pub fn require_strong_etag(etag: &str) -> Result<&str> {
    ensure!(
        etag.len() >= 2
            && etag.starts_with('"')
            && etag.ends_with('"')
            && !etag[1..etag.len() - 1]
                .bytes()
                .any(|c| c == b'"' || c <= 0x20 || c == 0x7f),
        "untrusted_etag"
    );
    Ok(etag)
}

fn private_http_host(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost") => true,
        Some(host) => match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
            Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
            Err(_) => false,
        },
        None => false,
    }
}

pub fn folder_url(server: &str, remote_path: &str, allow_private_http: bool) -> Result<Url> {
    let mut url = Url::parse(server.trim()).context("bad_endpoint")?;
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none(),
        "bad_endpoint"
    );
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && allow_private_http && private_http_host(&url)),
        "insecure_endpoint"
    );
    let remote_path = remote_path.trim_matches('/');
    ensure!(
        !remote_path.contains('\\') && !remote_path.contains('\0') && !remote_path.contains(':'),
        "bad_remote_path"
    );
    if !remote_path.is_empty() {
        ensure!(
            remote_path
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".."),
            "bad_remote_path"
        );
    }
    {
        let mut path = url.path_segments_mut().map_err(|_| anyhow::anyhow!("bad_endpoint"))?;
        path.pop_if_empty();
        if !remote_path.is_empty() {
            for part in remote_path.split('/') {
                path.push(part);
            }
        }
        path.push("");
    }
    Ok(url)
}

impl WebdavClient {
    pub fn new(
        server: &str,
        remote_path: &str,
        username: String,
        password: String,
        allow_private_http: bool,
    ) -> Result<Self> {
        ensure!(
            !username.trim().is_empty() && !password.is_empty(),
            "missing_credentials"
        );
        let base = folder_url(server, remote_path, allow_private_http)?;
        let mut collection = folder_url(server, "", allow_private_http)?;
        let mut collections = Vec::new();
        for part in remote_path
            .trim_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .chain(std::iter::once("profiles"))
        {
            {
                let mut path = collection
                    .path_segments_mut()
                    .map_err(|_| anyhow::anyhow!("bad_endpoint"))?;
                path.pop_if_empty();
                path.push(part);
                path.push("");
            }
            collections.push(collection.clone());
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(180))
            .user_agent("Clash-Verge-Rev-WebDAV-Sync/1")
            .build()?;
        Ok(Self {
            client,
            base,
            username,
            password,
            collections,
        })
    }

    fn url(&self, name: &str) -> Result<Url> {
        ensure!(
            !name.starts_with('/') && !name.contains('\\') && !name.contains(':') && !name.contains('\0'),
            "bad_remote_path"
        );
        ensure!(
            name.split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".."),
            "bad_remote_path"
        );
        let mut url = self.base.clone();
        {
            let mut segments = url.path_segments_mut().map_err(|_| anyhow::anyhow!("bad_endpoint"))?;
            segments.pop_if_empty();
            for segment in name.split('/') {
                segments.push(segment);
            }
        }
        Ok(url)
    }

    async fn request(
        &self,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
    ) -> Result<Response> {
        let cooldown_key = format!("{}\0{}", self.base, self.username);
        {
            let mut deadlines = COOLDOWNS
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned_webdav_cooldown"))?;
            if let Some(deadline) = deadlines.get(&cooldown_key).copied() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    bail!(DavFailure {
                        code: "rate_limited",
                        status: Some(429),
                        retry_after: Some(remaining.as_secs().saturating_add(1).to_string())
                    });
                }
                deadlines.remove(&cooldown_key);
            }
        }
        let mut request = self
            .client
            .request(method, url)
            .basic_auth(&self.username, Some(&self.password));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await.map_err(|error| DavFailure {
            code: if error.is_timeout() { "timeout" } else { "connect" },
            status: None,
            retry_after: None,
        })?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS
            && let Some(seconds) = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(retry_after_seconds)
            && let Some(deadline) = Instant::now().checked_add(Duration::from_secs(seconds))
        {
            COOLDOWNS
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned_webdav_cooldown"))?
                .entry(cooldown_key)
                .and_modify(|previous| *previous = (*previous).max(deadline))
                .or_insert(deadline);
        }
        if response.status().is_redirection() {
            bail!(failure(&response, "redirect"));
        }
        Ok(response)
    }

    pub async fn get(&self, name: &str) -> Result<Option<RemoteObject>> {
        let response = self.request(Method::GET, self.url(name)?, None, &[]).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if response.status() != StatusCode::OK {
            bail!(failure(&response, "get_failed"));
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = bounded_body(response).await?;
        Ok(Some(RemoteObject { body, etag }))
    }

    pub async fn list(&self, subdir: Option<&str>) -> Result<Vec<ListEntry>> {
        let mut url = match subdir {
            Some(dir) => self.url(dir)?,
            None => self.base.clone(),
        };
        if !url.path().ends_with('/') {
            url.path_segments_mut()
                .map_err(|_| anyhow::anyhow!("bad_endpoint"))?
                .push("");
        }
        let response = self
            .request(
                Method::from_bytes(b"PROPFIND")?,
                url.clone(),
                Some(PROPFIND.as_bytes().to_vec()),
                &[("Depth", "1"), ("Content-Type", "application/xml; charset=utf-8")],
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(vec![]);
        }
        if response.status() != StatusCode::MULTI_STATUS {
            bail!(failure(&response, "listing_incomplete"));
        }
        parse_listing(&bounded_body(response).await?, &url)
    }

    pub async fn read_snapshot(&self) -> Result<ReadSnapshot> {
        self.list(None).await?;
        let entries = self.list(Some("profiles")).await?;
        let meta = self.get("_sync.json").await?;
        Ok(ReadSnapshot { entries, meta })
    }

    pub async fn ensure_write_collections(&self) -> Result<()> {
        for collection in &self.collections {
            let response = self
                .request(Method::from_bytes(b"MKCOL")?, collection.clone(), None, &[])
                .await?;
            if response.status() != StatusCode::METHOD_NOT_ALLOWED && !response.status().is_success() {
                bail!(failure(&response, "collection_creation_failed"));
            }
        }
        Ok(())
    }

    // Write access is acquired only after exercising the endpoint's target CAS behavior.
    pub async fn verify_conditions(&self, probe_name: &str) -> Result<VerifiedWriter<'_>> {
        ensure!(
            probe_name.starts_with("_cas-") && probe_name.ends_with(".json") && !probe_name.contains('/'),
            "bad_probe_name"
        );
        let first = self.put_condition(probe_name, b"{\"probe\":1}".to_vec(), None).await?;
        let etag = first.as_deref().context("untrusted_etag")?;
        require_strong_etag(etag)?;
        let create = self.put_condition(probe_name, b"{\"probe\":2}".to_vec(), None).await;
        let overwrite = self
            .put_condition(probe_name, b"{\"probe\":3}".to_vec(), Some("\"invalid-cas-probe\""))
            .await;
        let delete = self.delete_condition(probe_name, "\"invalid-cas-probe\"").await;
        let unchanged = self.get(probe_name).await?;
        let reliable = is_conflict(&create)
            && is_conflict(&overwrite)
            && is_conflict(&delete)
            && unchanged.as_ref().is_some_and(|object| object.body == b"{\"probe\":1}");
        if let Some(current) = unchanged.and_then(|object| object.etag)
            && require_strong_etag(&current).is_ok()
        {
            self.delete_condition(probe_name, &current).await?;
        }
        ensure!(reliable, "conditional_writes_unreliable");
        ensure!(self.get(probe_name).await?.is_none(), "probe_cleanup_failed");
        Ok(VerifiedWriter { client: self })
    }

    async fn put_condition(&self, name: &str, body: Vec<u8>, etag: Option<&str>) -> Result<Option<String>> {
        let condition = match etag {
            Some(etag) => ("If-Match", require_strong_etag(etag)?),
            None => ("If-None-Match", "*"),
        };
        let response = self
            .request(
                Method::PUT,
                self.url(name)?,
                Some(body),
                &[condition, ("Content-Type", "application/json; charset=utf-8")],
            )
            .await?;
        if !response.status().is_success() {
            bail!(failure(&response, "put_failed"));
        }
        Ok(response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned))
    }

    async fn delete_condition(&self, name: &str, etag: &str) -> Result<()> {
        let response = self
            .request(
                Method::DELETE,
                self.url(name)?,
                None,
                &[("If-Match", require_strong_etag(etag)?)],
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND || response.status().is_success() {
            return Ok(());
        }
        bail!(failure(&response, "delete_failed"))
    }
}

fn retry_after_seconds(value: &str) -> Option<u64> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(seconds);
    }
    let at = chrono::NaiveDateTime::parse_from_str(value.trim(), "%a, %d %b %Y %H:%M:%S GMT")
        .ok()?
        .and_utc()
        .timestamp();
    Some(at.saturating_sub(chrono::Utc::now().timestamp()).max(0) as u64)
}

pub struct VerifiedWriter<'a> {
    client: &'a WebdavClient,
}
impl VerifiedWriter<'_> {
    pub async fn put(&self, name: &str, body: Vec<u8>, existing_etag: Option<&str>) -> Result<Option<String>> {
        self.client.put_condition(name, body, existing_etag).await
    }
    pub async fn delete(&self, name: &str, etag: &str) -> Result<()> {
        self.client.delete_condition(name, etag).await
    }

    pub async fn update<F>(&self, name: &str, allow_create: bool, mut merge_latest: F) -> Result<RemoteObject>
    where
        F: FnMut(Option<&RemoteObject>) -> Result<Vec<u8>>,
    {
        for attempt in 0..3 {
            let latest = self.client.get(name).await?;
            ensure!(latest.is_some() || allow_create, "remote_object_disappeared");
            let etag = latest
                .as_ref()
                .map(|object| object.etag.as_deref().context("untrusted_etag"))
                .transpose()?;
            if let Some(etag) = etag {
                require_strong_etag(etag)?;
            }
            let body = merge_latest(latest.as_ref())?;
            match self.put(name, body.clone(), etag).await {
                Ok(etag) => return Ok(RemoteObject { body, etag }),
                Err(error)
                    if error
                        .downcast_ref::<DavFailure>()
                        .is_some_and(|failure| failure.status == Some(412))
                        && attempt < 2 => {}
                Err(error) => return Err(error),
            }
        }
        unreachable!()
    }
}

fn is_conflict<T>(result: &Result<T>) -> bool {
    result
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<DavFailure>())
        .is_some_and(|failure| failure.status == Some(412))
}

fn failure(response: &Response, fallback: &'static str) -> DavFailure {
    let status = response.status().as_u16();
    let code = match status {
        401 | 403 => "auth",
        412 => "conflict",
        423 => "locked",
        429 => "rate_limited",
        _ => fallback,
    };
    DavFailure {
        code,
        status: Some(status),
        retry_after: response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    }
}

async fn bounded_body(mut response: Response) -> Result<Vec<u8>> {
    ensure!(
        response.content_length().is_none_or(|len| len <= MAX_WIRE_BYTES as u64),
        "response_too_large"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= MAX_WIRE_BYTES,
            "response_too_large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn parse_listing(xml: &[u8], base: &Url) -> Result<Vec<ListEntry>> {
    let text = std::str::from_utf8(xml).context("broken_listing")?;
    ensure!(
        !text.contains("<!DOCTYPE") && !text.contains("<!ENTITY"),
        "broken_listing"
    );
    let multi: ListMultiStatus = reqwest_dav::re_exports::serde_xml_rs::from_str(text).context("broken_listing")?;
    let mut entries = vec![];
    let mut names = BTreeSet::new();
    for response in multi.responses {
        let absolute = base.join(response.href.trim()).context("bad_listing_href")?;
        ensure!(
            absolute.origin() == base.origin() && absolute.query().is_none() && absolute.fragment().is_none(),
            "bad_listing_href"
        );
        let path = percent_decode_str(absolute.path())
            .decode_utf8()
            .context("bad_listing_href")?;
        let base_path = percent_decode_str(base.path())
            .decode_utf8()
            .context("bad_listing_href")?;
        if path.trim_end_matches('/') == base_path.trim_end_matches('/') {
            continue;
        }
        let name = path
            .strip_prefix(base_path.as_ref())
            .context("bad_listing_href")?
            .trim_end_matches('/');
        ensure!(
            !name.is_empty() && !name.contains('/') && !name.contains('\\') && name != "." && name != "..",
            "bad_listing_href"
        );
        ensure!(names.insert(name.to_owned()), "duplicate_listing_entry");
        let good: Vec<_> = response
            .prop_stat
            .iter()
            .filter(|prop| prop.status.split_whitespace().nth(1) == Some("200"))
            .collect();
        ensure!(!good.is_empty(), "listing_incomplete");
        let collection = good.iter().any(|stat| stat.prop.resource_type.collection.is_some());
        let etag = good.iter().find_map(|stat| stat.prop.tag.clone());
        entries.push(ListEntry {
            name: name.into(),
            etag,
            collection,
        });
    }
    Ok(entries)
}
