use rcremote::relay_update::{
    release_redirect, stable_version, valid_sha256, RelayPlatform, MAX_ASSET_BYTES, RELEASES,
};
use reqwest::{Client, StatusCode};
use std::collections::HashMap;
use std::time::Duration;

const MAX_MANIFEST_BYTES: usize = 4096;
const PLATFORMS: [RelayPlatform; 4] = [
    RelayPlatform::LinuxX64,
    RelayPlatform::LinuxArm64,
    RelayPlatform::LinuxArmv7,
    RelayPlatform::WindowsX64,
];

pub fn client() -> reqwest::Result<Client> {
    Client::builder()
        .user_agent("RCRemote-Hub")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() <= 5 && release_redirect(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("unapproved relay release redirect")
            }
        }))
        .timeout(Duration::from_secs(8))
        .build()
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
            .get(format!(
                "{RELEASES}/download/v{version}/rcrrelay-sha256.txt"
            ))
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
