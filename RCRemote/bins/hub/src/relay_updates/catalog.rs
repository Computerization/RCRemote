use rcremote::relay_update::{
    release_redirect, stable_version, valid_sha256, RelayPlatform, MAX_ASSET_BYTES, RELEASES,
};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const MAX_MANIFEST_BYTES: usize = 4096;
const MANIFEST: &str = "rcrrelay-sha256.txt";
const RELEASES_API: &str = "https://api.github.com/repos/Computerization/RCRemote/releases";
const RELEASES_PER_PAGE: usize = 100;
const MAX_NOTES_BYTES: usize = 16 * 1024;
const RELEASE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const RELEASE_ERROR_TTL: Duration = Duration::from_secs(2 * 60);
const PLATFORMS: [RelayPlatform; 4] = [
    RelayPlatform::LinuxX64,
    RelayPlatform::LinuxArm64,
    RelayPlatform::LinuxArmv7,
    RelayPlatform::WindowsX64,
];
static RELEASE_CACHE: Mutex<Option<CachedVersions>> = Mutex::const_new(None);

pub fn client() -> reqwest::Result<Client> {
    Client::builder()
        .user_agent("RCRemote-Hub")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt
                .previous()
                .first()
                .is_some_and(|url| url.host_str() == Some("api.github.com"))
            {
                attempt.stop()
            } else if attempt.previous().len() <= 5 && release_redirect(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("unapproved relay release redirect")
            }
        }))
        .timeout(Duration::from_secs(8))
        .build()
}

#[derive(Clone, Serialize)]
pub struct ReleaseVersions {
    versions: Vec<ReleaseVersion>,
}

#[derive(Clone, Serialize)]
struct ReleaseVersion {
    version: String,
    published_at: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    notes: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum ReleaseVersionsError {
    Unavailable,
    RateLimited,
    Invalid,
}

impl ReleaseVersionsError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "无法从 GitHub 读取中继版本目录",
            Self::RateLimited => "GitHub 版本查询达到请求限额，请稍后重试",
            Self::Invalid => "GitHub 返回的版本目录格式无效",
        }
    }
}

struct CachedVersions {
    expires_at: Instant,
    result: Result<ReleaseVersions, ReleaseVersionsError>,
}

pub async fn release_versions(client: &Client) -> Result<ReleaseVersions, ReleaseVersionsError> {
    // Keep one GitHub request sequence in flight across concurrent admin requests.
    let mut cache = RELEASE_CACHE.lock().await;
    if let Some(cached) = cache
        .as_ref()
        .filter(|entry| Instant::now() < entry.expires_at)
    {
        return cached.result.clone();
    }
    let result = fetch_versions(client).await;
    let ttl = match result.as_ref() {
        Ok(_) => RELEASE_CACHE_TTL,
        Err(error) => {
            eprintln!("中继版本目录查询失败 / {}", error.message());
            RELEASE_ERROR_TTL
        }
    };
    *cache = Some(CachedVersions {
        expires_at: Instant::now() + ttl,
        result: result.clone(),
    });
    result
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    published_at: Option<String>,
    draft: bool,
    prerelease: bool,
    assets: Vec<GitHubAsset>,
    body: Option<String>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    state: String,
    size: u64,
}

async fn fetch_versions(client: &Client) -> Result<ReleaseVersions, ReleaseVersionsError> {
    let mut releases = Vec::new();
    for page_number in 1.. {
        let response = client
            .get(RELEASES_API)
            .query(&[("per_page", RELEASES_PER_PAGE), ("page", page_number)])
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|_| ReleaseVersionsError::Unavailable)?;
        let status = response.status();
        let headers = response.headers();
        if status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN
                && (headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|value| value == "0")
                    || headers.contains_key(reqwest::header::RETRY_AFTER)))
        {
            return Err(ReleaseVersionsError::RateLimited);
        }
        if status != StatusCode::OK {
            return Err(ReleaseVersionsError::Unavailable);
        }
        let page: Vec<GitHubRelease> = response.json().await.map_err(|error| {
            if error.is_decode() {
                ReleaseVersionsError::Invalid
            } else {
                ReleaseVersionsError::Unavailable
            }
        })?;
        let last_page = page.len() < RELEASES_PER_PAGE;
        releases.extend(
            page.into_iter()
                .filter_map(GitHubRelease::into_relay_version),
        );
        if last_page {
            break;
        }
    }
    Ok(sort_versions(releases))
}

impl GitHubRelease {
    fn into_relay_version(self) -> Option<([u32; 3], ReleaseVersion)> {
        if self.draft || self.prerelease {
            return None;
        }
        let version = self.tag_name.strip_prefix('v')?;
        let version_parts = stable_version(version)?;
        let published_at = self.published_at?;
        let has_asset = |name, max_bytes| {
            self.assets.iter().any(|asset| {
                asset.name == name
                    && asset.state == "uploaded"
                    && (1..=max_bytes).contains(&asset.size)
            })
        };
        if !has_asset(MANIFEST, MAX_MANIFEST_BYTES as u64)
            || !PLATFORMS
                .iter()
                .all(|platform| has_asset(platform.asset(), MAX_ASSET_BYTES))
        {
            return None;
        }
        let notes = self
            .body
            .filter(|body| !body.trim().is_empty())
            .map(|mut body| {
                if body.len() > MAX_NOTES_BYTES {
                    let mut end = MAX_NOTES_BYTES;
                    while !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    body.truncate(end);
                }
                body
            });
        Some((
            version_parts,
            ReleaseVersion {
                version: version.into(),
                published_at,
                url: format!("{RELEASES}/tag/v{version}"),
                notes,
            },
        ))
    }
}

fn sort_versions(mut releases: Vec<([u32; 3], ReleaseVersion)>) -> ReleaseVersions {
    releases.sort_by_key(|(parts, _)| Reverse(*parts));
    releases.dedup_by_key(|(parts, _)| *parts);
    ReleaseVersions {
        versions: releases.into_iter().map(|(_, release)| release).collect(),
    }
}

#[derive(Debug)]
pub enum CatalogError {
    Version,
    Missing,
    Unavailable,
    Invalid,
}

impl CatalogError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Version => "目标版本须为正式版本，格式为 X.Y.Z",
            Self::Missing => "该正式版本没有发布中继更新清单",
            Self::Unavailable => "无法从 GitHub 读取中继更新清单",
            Self::Invalid => "中继更新清单无效",
        }
    }
}

pub struct Asset {
    pub sha256: String,
    pub size: u64,
}

pub struct Catalog {
    pub version: String,
    pub version_parts: [u32; 3],
    pub assets: HashMap<&'static str, Asset>,
}

impl Catalog {
    pub fn target_version(version: &str) -> Result<[u32; 3], CatalogError> {
        stable_version(version).ok_or(CatalogError::Version)
    }

    pub async fn fetch(client: &Client, version_parts: [u32; 3]) -> Result<Self, CatalogError> {
        let [major, minor, patch] = version_parts;
        let version = format!("{major}.{minor}.{patch}");
        let mut response = client
            .get(format!("{RELEASES}/download/v{version}/{MANIFEST}"))
            .send()
            .await
            .map_err(|_| CatalogError::Unavailable)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND | StatusCode::GONE => return Err(CatalogError::Missing),
            _ => return Err(CatalogError::Unavailable),
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_MANIFEST_BYTES as u64)
        {
            return Err(CatalogError::Invalid);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| CatalogError::Unavailable)?
        {
            if chunk.len() > MAX_MANIFEST_BYTES - body.len() {
                return Err(CatalogError::Invalid);
            }
            body.extend_from_slice(&chunk);
        }
        Self::parse(&version, version_parts, &body)
    }

    pub(crate) fn parse(
        version: &str,
        version_parts: [u32; 3],
        body: &[u8],
    ) -> Result<Self, CatalogError> {
        let mut assets = HashMap::new();
        for line in std::str::from_utf8(body)
            .map_err(|_| CatalogError::Invalid)?
            .lines()
        {
            let mut fields = line.split(' ');
            let sha256 = fields
                .next()
                .filter(|hash| {
                    valid_sha256(hash) && !hash.bytes().any(|byte| byte.is_ascii_uppercase())
                })
                .ok_or(CatalogError::Invalid)?;
            let size = fields
                .next()
                .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| (1..=MAX_ASSET_BYTES).contains(value))
                .ok_or(CatalogError::Invalid)?;
            let name = fields.next().ok_or(CatalogError::Invalid)?;
            let asset = PLATFORMS
                .iter()
                .map(|platform| platform.asset())
                .find(|asset| *asset == name)
                .ok_or(CatalogError::Invalid)?;
            if fields.next().is_some() || assets.contains_key(asset) {
                return Err(CatalogError::Invalid);
            }
            assets.insert(
                asset,
                Asset {
                    sha256: sha256.into(),
                    size,
                },
            );
        }
        if assets.len() != PLATFORMS.len() {
            return Err(CatalogError::Invalid);
        }
        Ok(Self {
            version: version.into(),
            version_parts,
            assets,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn release(tag: &str, published_at: &str) -> Value {
        let assets: Vec<_> = PLATFORMS
            .iter()
            .map(|platform| platform.asset())
            .chain([MANIFEST])
            .map(|name| json!({"name": name, "size": 128, "state": "uploaded"}))
            .collect();
        json!({
            "tag_name": tag,
            "published_at": published_at,
            "html_url": "https://untrusted.example/releases",
            "draft": false,
            "prerelease": false,
            "assets": assets,
        })
    }

    #[test]
    fn filters_to_compatible_stable_releases_and_sorts_numerically() {
        let date = "2026-12-07T00:00:00Z";
        let mut draft = release("v2.0.0", date);
        draft["draft"] = true.into();
        let mut prerelease = release("v2.0.1", date);
        prerelease["prerelease"] = true.into();
        let mut legacy = release("v1.8.1", date);
        legacy["assets"].as_array_mut().unwrap().pop();
        let mut incomplete = release("v2.0.2", date);
        incomplete["assets"].as_array_mut().unwrap().remove(0);
        let mut pending = release("v2.0.3", date);
        pending["assets"][0]["state"] = "starter".into();
        let fixtures = [
            release("v1.8.9", date),
            draft,
            prerelease,
            legacy,
            incomplete,
            pending,
            release("v1.8.10", "2026-12-06T00:00:00Z"),
            release("v1.8.9", date),
            release("v2.0.4-rc.1", date),
            release("v02.0.4", date),
            release("2.0.4", date),
        ];
        let versions = sort_versions(
            fixtures
                .into_iter()
                .map(|value| serde_json::from_value::<GitHubRelease>(value).unwrap())
                .filter_map(GitHubRelease::into_relay_version)
                .collect(),
        );
        assert_eq!(
            serde_json::to_value(versions).unwrap(),
            json!({"versions": [{
                "version": "1.8.10",
                "published_at": "2026-12-06T00:00:00Z",
                "url": "https://github.com/Computerization/RCRemote/releases/tag/v1.8.10",
            }, {
                "version": "1.8.9",
                "published_at": date,
                "url": "https://github.com/Computerization/RCRemote/releases/tag/v1.8.9",
            }]}),
        );
    }

    #[test]
    fn release_notes_are_literal_and_bounded_without_splitting_utf8() {
        let mut fixture = release("v1.8.10", "2026-12-07T00:00:00Z");
        let heading = "# <details>\n";
        let prefix = format!(
            "{heading}{}",
            "a".repeat(MAX_NOTES_BYTES - heading.len() - 1)
        );
        fixture["body"] = format!("{prefix}更新").into();
        let (_, version) = serde_json::from_value::<GitHubRelease>(fixture)
            .unwrap()
            .into_relay_version()
            .unwrap();
        assert_eq!(version.notes.as_deref(), Some(prefix.as_str()));
    }
}
