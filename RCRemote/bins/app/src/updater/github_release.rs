use serde::Deserialize;

const RELEASE_API: &str = "https://api.github.com/repos/Computerization/RCRemote/releases";
const METADATA_LIMIT: usize = 256 * 1024;
const RELEASE_JSON: &str = "application/vnd.github+json";
const RELEASE_BINARY: &str = "application/octet-stream";

#[derive(Deserialize)]
struct ReleaseMetadata {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    size: u64,
}

pub(super) fn fetch_asset(
    url: &str,
    tag: Option<&str>,
    name: &str,
    limit: usize,
    mut request: impl FnMut(&str, usize, Option<&str>) -> Result<Option<Vec<u8>>, String>,
) -> Result<Option<Vec<u8>>, String> {
    let failure = match request(url, limit, None) {
        Ok(result) => return Ok(result),
        Err(failure) => failure,
    };
    let fallback = (|| -> Result<_, String> {
        let metadata_url = match tag {
            Some(tag) => format!("{RELEASE_API}/tags/{tag}"),
            None => format!("{RELEASE_API}/latest"),
        };
        let json = request(&metadata_url, METADATA_LIMIT, Some(RELEASE_JSON))?
            .ok_or("release metadata missing")?;
        let release: ReleaseMetadata = serde_json::from_slice(&json)
            .map_err(|error| format!("invalid release metadata: {error}"))?;
        if release.draft || release.prerelease || tag.is_some_and(|tag| tag != release.tag_name) {
            return Err("unexpected release tag or status".into());
        }
        let asset = release
            .assets
            .into_iter()
            .find(|asset| asset.name == name)
            .ok_or("release asset missing")?;
        if asset.id == 0 || asset.size == 0 || asset.size > limit as u64 {
            return Err("invalid release asset ID or size".into());
        }
        let asset_url = format!("{RELEASE_API}/assets/{}", asset.id);
        let bytes =
            request(&asset_url, limit, Some(RELEASE_BINARY))?.ok_or("release asset missing")?;
        if bytes.len() as u64 != asset.size {
            return Err("release asset size did not match its metadata".into());
        }
        if name == super::MANIFEST {
            let ([major, minor, patch], _) = super::parse_manifest(&bytes)?;
            if format!("v{major}.{minor}.{patch}") != release.tag_name {
                return Err("release manifest did not match its tag".into());
            }
        }
        Ok(Some(bytes))
    })();
    fallback.map_err(|error| format!("{failure}. GitHub API fallback: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updater::{ASSET, MANIFEST};
    use serde_json::json;

    const TAG: &str = "v1.8.20";
    const DIRECT: &str = concat!(
        "https://github.com/Computerization/RCRemote/releases/download/v1.8.20/",
        "rcr-windows-x64-machine-setup.exe"
    );

    fn metadata(tag: &str, name: &str, size: usize) -> Vec<u8> {
        json!({"tag_name": tag, "draft": false, "prerelease": false,
            "assets": [{"name": name, "id": 83, "size": size}]})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn direct_success_requires_no_metadata_request() {
        let download = fetch_asset(DIRECT, Some(TAG), ASSET, 20, |url, limit, accept| {
            assert_eq!((url, limit, accept), (DIRECT, 20, None));
            Ok(Some(b"MZ".to_vec()))
        })
        .unwrap();
        assert_eq!(download.as_deref(), Some(&b"MZ"[..]));
    }

    #[test]
    fn fallback_download_uses_selected_tag_and_official_asset_id() {
        let mut urls = Vec::new();
        let download = fetch_asset(DIRECT, Some(TAG), ASSET, 20, |url, limit, accept| {
            urls.push(url.to_owned());
            match urls.len() {
                1 => Err("direct transfer failed".into()),
                2 => {
                    assert_eq!((limit, accept), (METADATA_LIMIT, Some(RELEASE_JSON)));
                    Ok(Some(metadata(TAG, ASSET, 2)))
                }
                3 => {
                    assert_eq!((limit, accept), (20, Some(RELEASE_BINARY)));
                    Ok(Some(b"MZ".to_vec()))
                }
                _ => panic!("unexpected request"),
            }
        })
        .unwrap();
        assert_eq!(
            urls,
            [
                DIRECT.to_owned(),
                format!("{RELEASE_API}/tags/{TAG}"),
                format!("{RELEASE_API}/assets/83")
            ]
        );
        assert_eq!(download.as_deref(), Some(&b"MZ"[..]));
    }

    #[test]
    fn fallback_refuses_another_version() {
        let error = fetch_asset(DIRECT, Some(TAG), ASSET, 20, |url, _, _| {
            if url == DIRECT {
                Err("direct transfer failed".into())
            } else {
                assert!(url.ends_with("/tags/v1.8.20"));
                Ok(Some(metadata("v1.8.21", ASSET, 2)))
            }
        })
        .unwrap_err();
        assert!(error.contains("unexpected release tag"));
    }

    #[test]
    fn latest_manifest_must_match_the_api_release_tag() {
        let old = format!("1.8.19\n{}\n{}\n", "01".repeat(32), "23".repeat(32));
        let error = fetch_asset(DIRECT, None, MANIFEST, 1024, |url, _, _| {
            if url == DIRECT {
                Err("direct transfer failed".into())
            } else if url == format!("{RELEASE_API}/latest") {
                Ok(Some(metadata(TAG, MANIFEST, old.len())))
            } else {
                assert_eq!(url, format!("{RELEASE_API}/assets/83"));
                Ok(Some(old.as_bytes().to_vec()))
            }
        })
        .unwrap_err();
        assert!(error.contains("release manifest did not match its tag"));
    }
}
