//! Read-only acquisition of the independent, exact official Desktop release
//! catalogue. Only the prepared first-legacy-transition guard calls this seam.
//! Ordinary startup, clean installation and post-cutover updates do not need
//! it. No local cache, installed-source comparison or admission is done here.

use reqwest::{Client, Response, StatusCode, Url, header};
use serde::Deserialize;
use std::{future::Future, time::Duration};
use svode_install::release_catalog::{
    DesktopReleaseTarget, MAX_CATALOG_BYTES, ReleaseAssetIdentity, VerifiedDesktopReleaseCatalog,
    verify_desktop_release_catalog,
};

const API_ROOT: &str = "https://api.github.com/repos/venmakli/svode/releases/tags";
const RELEASE_ROOT: &str = "https://github.com/venmakli/svode/releases/download";
const RELEASE_CDN_HOSTS: [&str; 2] = [
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
];
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const MAX_LOCATION_BYTES: usize = 8192;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(45);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Stable, deliberately redacted failure reasons. Do not propagate a reqwest
/// error, URL (CDN redirects may be signed), response body or asset data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OfficialCatalogError {
    #[error("Desktop release catalogs are not supported on this native platform.")]
    UnsupportedPlatform,
    #[error("The exact official Desktop release catalog is unavailable.")]
    Unavailable,
    #[error("The official release metadata could not be verified.")]
    InvalidMetadata,
    #[error("The official release asset redirect was refused.")]
    InvalidRedirect,
    #[error("The official release response did not satisfy its size bound.")]
    InvalidSize,
    #[error("The exact official Desktop release catalog could not be verified.")]
    InvalidCatalog,
}

/// Exact schema/asset receipt created only by the fixed official acquisition
/// path. The installer parser alone can validate content against supplied
/// identities, but cannot mint this official-origin wrapper. No wire decoder
/// or public constructor, and no claim about the currently installed image.
#[derive(Debug)]
pub struct OfficialDesktopReleaseCatalogReceipt {
    catalog: VerifiedDesktopReleaseCatalog,
}

impl OfficialDesktopReleaseCatalogReceipt {
    pub fn catalog(&self) -> &VerifiedDesktopReleaseCatalog {
        &self.catalog
    }
}

impl AsRef<VerifiedDesktopReleaseCatalog> for OfficialDesktopReleaseCatalogReceipt {
    fn as_ref(&self) -> &VerifiedDesktopReleaseCatalog {
        self.catalog()
    }
}

/// Fixed public release of the product compiled into the installed host.
/// No caller-provided version, URL, credential, proxy or fallback source.
/// Failure grants no authority; the eventual first-transition owner must
/// leave the transition pending and can retry when the exact asset is public.
pub async fn acquire_current_desktop_release_catalog()
-> Result<OfficialDesktopReleaseCatalogReceipt, OfficialCatalogError> {
    let target = DesktopReleaseTarget::native().ok_or(OfficialCatalogError::UnsupportedPlatform)?;
    let catalog = within_deadline(TOTAL_TIMEOUT, acquire(svode_install::VERSION, target)).await?;
    Ok(OfficialDesktopReleaseCatalogReceipt { catalog })
}

async fn within_deadline<T>(
    duration: Duration,
    operation: impl Future<Output = Result<T, OfficialCatalogError>>,
) -> Result<T, OfficialCatalogError> {
    tokio::time::timeout(duration, operation)
        .await
        .map_err(|_| OfficialCatalogError::Unavailable)?
}

fn release_client() -> Result<Client, OfficialCatalogError> {
    Client::builder()
        .user_agent("Svode-Installed-Release-Catalog/1")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .no_proxy()
        .retry(reqwest::retry::never())
        .connection_verbose(false)
        .http1_only()
        // The official asset digest binds the exact downloaded bytes. Avoid
        // any automatic content decoder even if reqwest features are unified.
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| OfficialCatalogError::Unavailable)
}

async fn acquire(
    version: &str,
    target: DesktopReleaseTarget,
) -> Result<VerifiedDesktopReleaseCatalog, OfficialCatalogError> {
    let client = release_client()?;
    let response = client
        .get(format!("{API_ROOT}/v{version}"))
        .header(header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header(header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|_| OfficialCatalogError::Unavailable)?;
    // API metadata is only accepted at its original fixed origin, never a
    // redirect or a partial response.
    if response.status() != StatusCode::OK {
        return Err(OfficialCatalogError::Unavailable);
    }
    let metadata = read_bounded(response, MAX_METADATA_BYTES).await?;
    let assets = parse_metadata(&metadata, version, target)?;
    let catalog =
        download_catalog(&client, assets.catalog_url, assets.catalog.size as usize).await?;
    verify_desktop_release_catalog(&catalog, version, target, &assets.catalog, &assets.archive)
        .map_err(|_| OfficialCatalogError::InvalidCatalog)
}

#[derive(Deserialize)]
struct ReleaseMetadata {
    tag_name: String,
    draft: bool,
    published_at: Option<String>,
    assets: Vec<AssetMetadata>,
}

#[derive(Deserialize)]
struct AssetMetadata {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

struct ExactReleaseAssets {
    catalog: ReleaseAssetIdentity,
    archive: ReleaseAssetIdentity,
    catalog_url: Url,
}

fn expected_download_url(version: &str, name: &str) -> String {
    format!("{RELEASE_ROOT}/v{version}/{name}")
}

fn unique_exact_asset(
    metadata: &ReleaseMetadata,
    version: &str,
    expected_name: &str,
) -> Result<ReleaseAssetIdentity, OfficialCatalogError> {
    let mut matching = metadata
        .assets
        .iter()
        .filter(|asset| asset.name == expected_name);
    let asset = matching
        .next()
        .ok_or(OfficialCatalogError::InvalidMetadata)?;
    if matching.next().is_some()
        || asset.state != "uploaded"
        || asset.browser_download_url != expected_download_url(version, expected_name)
    {
        return Err(OfficialCatalogError::InvalidMetadata);
    }
    let digest = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .ok_or(OfficialCatalogError::InvalidMetadata)?;
    let identity = ReleaseAssetIdentity {
        name: asset.name.clone(),
        size: asset.size,
        sha256: digest.to_owned(),
    };
    if !identity.matches_name(expected_name) {
        return Err(OfficialCatalogError::InvalidMetadata);
    }
    Ok(identity)
}

fn parse_metadata(
    bytes: &[u8],
    version: &str,
    target: DesktopReleaseTarget,
) -> Result<ExactReleaseAssets, OfficialCatalogError> {
    if bytes.len() > MAX_METADATA_BYTES {
        return Err(OfficialCatalogError::InvalidSize);
    }
    // GitHub includes unrelated fields/assets; consume only the exact two
    // named identities, with duplicate relevant JSON fields refused by serde.
    let metadata: ReleaseMetadata =
        serde_json::from_slice(bytes).map_err(|_| OfficialCatalogError::InvalidMetadata)?;
    if metadata.tag_name != format!("v{version}")
        || metadata.draft
        || !metadata
            .published_at
            .as_deref()
            .is_some_and(|date| chrono::DateTime::parse_from_rfc3339(date).is_ok())
    {
        return Err(OfficialCatalogError::InvalidMetadata);
    }
    let catalog = unique_exact_asset(&metadata, version, &target.catalog_name(version))?;
    let archive = unique_exact_asset(&metadata, version, &target.archive_name(version))?;
    if catalog.size > MAX_CATALOG_BYTES as u64 {
        return Err(OfficialCatalogError::InvalidSize);
    }
    // Derive from fixed identity, never follow a URL supplied by the response
    // even after equality with the expected release URL was established.
    let catalog_url = Url::parse(&expected_download_url(version, &catalog.name))
        .map_err(|_| OfficialCatalogError::InvalidMetadata)?;
    Ok(ExactReleaseAssets {
        catalog,
        archive,
        catalog_url,
    })
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn allowed_redirect(location: &str, followed: usize) -> Result<Url, OfficialCatalogError> {
    // Absolute HTTPS and exact authorities only. Explicit authority text
    // excludes even empty userinfo, alternate ports and normalized aliases.
    // The signed query is opaque and is never retained in a receipt or error.
    if followed >= MAX_REDIRECTS || location.len() > MAX_LOCATION_BYTES {
        return Err(OfficialCatalogError::InvalidRedirect);
    }
    let authority = location
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
        .map(|(authority, _)| authority);
    if !authority.is_some_and(|host| RELEASE_CDN_HOSTS.contains(&host))
        || location.chars().any(|c| c.is_ascii_control() || c == '\\')
    {
        return Err(OfficialCatalogError::InvalidRedirect);
    }
    let url = Url::parse(location).map_err(|_| OfficialCatalogError::InvalidRedirect)?;
    if url.scheme() != "https"
        || !url
            .host_str()
            .is_some_and(|host| RELEASE_CDN_HOSTS.contains(&host))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
    {
        return Err(OfficialCatalogError::InvalidRedirect);
    }
    Ok(url)
}

async fn download_catalog(
    client: &Client,
    mut url: Url,
    expected_size: usize,
) -> Result<Vec<u8>, OfficialCatalogError> {
    let mut followed = 0;
    loop {
        // New GET for each redirect, no authorization, cookie, referrer or
        // metadata API headers forwarded to the signed CDN URL.
        let response = client
            .get(url)
            .header(header::ACCEPT, "application/octet-stream")
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(|_| OfficialCatalogError::Unavailable)?;
        match response.status() {
            StatusCode::OK => return read_bounded(response, expected_size).await,
            status if is_redirect(status) => {
                let all_locations = response.headers().get_all(header::LOCATION);
                let mut locations = all_locations.iter();
                let location = locations
                    .next()
                    .and_then(|value| value.to_str().ok())
                    .ok_or(OfficialCatalogError::InvalidRedirect)?;
                if locations.next().is_some() {
                    return Err(OfficialCatalogError::InvalidRedirect);
                }
                url = allowed_redirect(location, followed)?;
                followed += 1;
            }
            _ => return Err(OfficialCatalogError::Unavailable),
        }
    }
}

struct BoundedBody {
    cap: usize,
    declared: Option<u64>,
    bytes: Vec<u8>,
}

impl BoundedBody {
    fn new(cap: usize, declared: Option<u64>) -> Result<Self, OfficialCatalogError> {
        if declared.is_some_and(|length| length > cap as u64) {
            return Err(OfficialCatalogError::InvalidSize);
        }
        Ok(Self {
            cap,
            declared,
            bytes: Vec::new(),
        })
    }

    fn append(&mut self, chunk: &[u8]) -> Result<(), OfficialCatalogError> {
        if chunk.len() > self.cap - self.bytes.len() {
            return Err(OfficialCatalogError::InvalidSize);
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, OfficialCatalogError> {
        if self
            .declared
            .is_some_and(|length| length != self.bytes.len() as u64)
        {
            return Err(OfficialCatalogError::InvalidSize);
        }
        Ok(self.bytes)
    }
}

async fn read_bounded(mut response: Response, cap: usize) -> Result<Vec<u8>, OfficialCatalogError> {
    let mut body = BoundedBody::new(cap, response.content_length())?;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| OfficialCatalogError::Unavailable)?
    {
        body.append(&chunk)?;
    }
    body.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const VERSION: &str = "0.0.12";
    const CATALOG_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ARCHIVE_SHA: &str = "f123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn asset(name: &str, size: u64, digest: &str) -> Value {
        json!({
            "name":name,
            "size":size,
            "digest":format!("sha256:{digest}"),
            "state":"uploaded",
            "browser_download_url":format!("https://github.com/venmakli/svode/releases/download/v{VERSION}/{name}"),
            "content_type":"application/octet-stream",
        })
    }

    fn metadata(target: DesktopReleaseTarget) -> Value {
        json!({
            "tag_name":format!("v{VERSION}"),
            "draft":false,
            "published_at":"2026-12-07T12:00:00Z",
            "assets":[
                asset(&target.catalog_name(VERSION), 5274, CATALOG_SHA),
                asset(&target.archive_name(VERSION), 123_456_789, ARCHIVE_SHA),
                asset("unrelated-item.tar.gz", 1, CATALOG_SHA),
            ],
            "name":"Official release",
        })
    }

    fn mac() -> DesktopReleaseTarget {
        DesktopReleaseTarget::MacosUniversal
    }

    fn parse_mock(value: &Value) -> Result<ExactReleaseAssets, OfficialCatalogError> {
        parse_metadata(&serde_json::to_vec(value).unwrap(), VERSION, mac())
    }

    fn assert_invalid(value: &Value) {
        assert!(matches!(
            parse_mock(value),
            Err(OfficialCatalogError::InvalidMetadata)
        ));
    }

    #[test]
    fn exact_published_release_requires_both_named_uploaded_assets_for_native_target() {
        for target in [mac(), DesktopReleaseTarget::LinuxAmd64] {
            let value = metadata(target);
            let expected_catalog = target.catalog_name(VERSION);
            let expected_archive = target.archive_name(VERSION);
            let assets =
                parse_metadata(&serde_json::to_vec(&value).unwrap(), VERSION, target).unwrap();
            assert_eq!(
                assets.catalog,
                ReleaseAssetIdentity {
                    name: expected_catalog.clone(),
                    size: 5274,
                    sha256: CATALOG_SHA.to_owned(),
                }
            );
            assert_eq!(
                assets.archive,
                ReleaseAssetIdentity {
                    name: expected_archive,
                    size: 123_456_789,
                    sha256: ARCHIVE_SHA.to_owned(),
                }
            );
            assert_eq!(
                assets.catalog_url.as_str(),
                format!(
                    "https://github.com/venmakli/svode/releases/download/v{VERSION}/{expected_catalog}"
                )
            );
        }
        let linux_only = metadata(DesktopReleaseTarget::LinuxAmd64);
        assert_invalid(&linux_only);
        let native = DesktopReleaseTarget::native();
        if cfg!(all(
            target_os = "macos",
            any(target_arch = "aarch64", target_arch = "x86_64")
        )) {
            assert_eq!(native, Some(mac()));
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(native, Some(DesktopReleaseTarget::LinuxAmd64));
        } else {
            assert_eq!(native, None);
        }
    }

    #[test]
    fn missing_stale_draft_ambiguous_or_unpublished_release_refuses() {
        for (field, invalid) in [
            ("tag_name", json!("v0.0.11")),
            ("tag_name", json!("0.0.12")),
            ("draft", json!(true)),
            ("published_at", Value::Null),
            ("published_at", json!("not published")),
        ] {
            let mut value = metadata(mac());
            value[field] = invalid;
            assert_invalid(&value);
        }
        for field in ["tag_name", "draft", "published_at", "assets"] {
            let mut value = metadata(mac());
            value.as_object_mut().unwrap().remove(field);
            assert_invalid(&value);
        }
        for index in [0, 1] {
            let mut missing = metadata(mac());
            missing["assets"].as_array_mut().unwrap().remove(index);
            assert_invalid(&missing);
            let mut duplicate = metadata(mac());
            let duplicate_asset = duplicate["assets"][index].clone();
            duplicate["assets"]
                .as_array_mut()
                .unwrap()
                .push(duplicate_asset);
            assert_invalid(&duplicate);
        }
        let duplicate_tag = serde_json::to_string(&metadata(mac())).unwrap().replace(
            "\"tag_name\":\"v0.0.12\"",
            "\"tag_name\":\"v0.0.12\",\"tag_name\":\"v0.0.12\"",
        );
        assert!(matches!(
            parse_metadata(duplicate_tag.as_bytes(), VERSION, mac()),
            Err(OfficialCatalogError::InvalidMetadata)
        ));
        assert!(matches!(
            parse_metadata(b"not JSON", VERSION, mac()),
            Err(OfficialCatalogError::InvalidMetadata)
        ));
    }

    #[test]
    fn exact_asset_names_upload_state_size_digest_and_fixed_browser_urls_required() {
        for index in [0, 1] {
            for (field, invalid) in [
                ("name", json!("other-asset")),
                ("state", json!("new")),
                ("size", json!(0)),
                ("size", json!(-1)),
                ("size", json!(9007199254740992u64)),
                ("size", json!(1.0)),
                ("digest", Value::Null),
                ("digest", json!(format!("sha512:{CATALOG_SHA}"))),
                (
                    "digest",
                    json!(format!("sha256:{}", CATALOG_SHA.to_uppercase())),
                ),
                ("digest", json!(format!("sha256:{}", "g".repeat(64)))),
                ("digest", json!("sha256:12")),
                (
                    "browser_download_url",
                    json!("https://elsewhere.invalid/catalog"),
                ),
            ] {
                let mut value = metadata(mac());
                value["assets"][index][field] = invalid;
                assert_invalid(&value);
            }
            for field in ["name", "state", "size", "digest", "browser_download_url"] {
                let mut value = metadata(mac());
                value["assets"][index]
                    .as_object_mut()
                    .unwrap()
                    .remove(field);
                assert_invalid(&value);
            }
            let valid = metadata(mac());
            let original = valid["assets"][index]["browser_download_url"]
                .as_str()
                .unwrap();
            for replacement in [
                original.replace("https://", "http://"),
                original.replace("github.com", "github.com.evil.invalid"),
                original.replace("github.com", "github.com@evil.invalid"),
                original.replace("venmakli/svode", "another/svode"),
                original.replace("v0.0.12", "v0.0.11"),
                format!("{original}?token=secret"),
                format!("{original}#fragment"),
            ] {
                let mut value = valid.clone();
                value["assets"][index]["browser_download_url"] = json!(replacement);
                assert_invalid(&value);
            }
        }
        let mut excessive = metadata(mac());
        excessive["assets"][0]["size"] = json!(MAX_CATALOG_BYTES + 1);
        assert!(matches!(
            parse_mock(&excessive),
            Err(OfficialCatalogError::InvalidSize)
        ));
        assert!(matches!(
            parse_metadata(&vec![0; MAX_METADATA_BYTES + 1], VERSION, mac()),
            Err(OfficialCatalogError::InvalidSize)
        ));
    }

    #[test]
    fn only_closed_https_release_cdn_redirects_with_bounded_count_are_allowed() {
        let signed = "https://release-assets.githubusercontent.com/github-production-release-asset/123?sig=fictional";
        assert_eq!(allowed_redirect(signed, 0).unwrap().as_str(), signed);
        assert!(
            allowed_redirect(
                "https://objects.githubusercontent.com/github-production-release-asset/123",
                MAX_REDIRECTS - 1
            )
            .is_ok()
        );
        assert_eq!(
            allowed_redirect(signed, MAX_REDIRECTS),
            Err(OfficialCatalogError::InvalidRedirect)
        );
        for location in [
            "/relative",
            "//release-assets.githubusercontent.com/path",
            "http://release-assets.githubusercontent.com/path",
            "https://api.github.com/path",
            "https://github.com/path",
            "https://raw.githubusercontent.com/path",
            "https://release-assets.githubusercontent.com.evil.invalid/path",
            "https://release-assets.githubusercontent.com:443/path",
            "https://release-assets.githubusercontent.com:8443/path",
            "https://release-assets.githubusercontent.com./path",
            "https://user:secret@release-assets.githubusercontent.com/path",
            "https://@release-assets.githubusercontent.com/path",
            "https://release-assets.githubusercontent.com@evil.invalid/path",
            "https://release-assets.githubusercontent.com\\@evil.invalid/path",
            "https://release-assets.githubusercontent.com/path#fragment",
            "https://release-assets.githubusercontent.com/path\n",
        ] {
            let error = allowed_redirect(location, 0).unwrap_err();
            assert_eq!(error, OfficialCatalogError::InvalidRedirect);
            assert!(!error.to_string().contains(location));
            assert!(!error.to_string().contains("secret"));
        }
        let oversized = format!("{signed}{}", "q".repeat(MAX_LOCATION_BYTES));
        assert_eq!(
            allowed_redirect(&oversized, 0),
            Err(OfficialCatalogError::InvalidRedirect)
        );

        for code in [301, 302, 303, 307, 308] {
            assert!(is_redirect(StatusCode::from_u16(code).unwrap()));
        }
        for code in [200, 206, 300, 304, 305, 306, 401, 403, 404, 429, 500] {
            assert!(!is_redirect(StatusCode::from_u16(code).unwrap()));
        }
    }

    #[test]
    fn bounded_body_refuses_large_declared_or_streamed_size_and_truncation() {
        assert!(matches!(
            BoundedBody::new(4, Some(5)),
            Err(OfficialCatalogError::InvalidSize)
        ));
        let mut body = BoundedBody::new(4, None).unwrap();
        body.append(b"ab").unwrap();
        body.append(b"cd").unwrap();
        assert_eq!(body.append(b"e"), Err(OfficialCatalogError::InvalidSize));
        assert_eq!(body.finish().unwrap(), b"abcd");

        let mut exact = BoundedBody::new(4, Some(4)).unwrap();
        exact.append(b"abcd").unwrap();
        assert_eq!(exact.finish().unwrap(), b"abcd");
        let mut truncated = BoundedBody::new(4, Some(3)).unwrap();
        truncated.append(b"ab").unwrap();
        assert_eq!(truncated.finish(), Err(OfficialCatalogError::InvalidSize));
        let mut wrong_length = BoundedBody::new(4, Some(2)).unwrap();
        wrong_length.append(b"abc").unwrap();
        assert_eq!(
            wrong_length.finish(),
            Err(OfficialCatalogError::InvalidSize)
        );
    }

    #[tokio::test]
    async fn failed_network_deadline_returns_only_redacted_unavailable_reason() {
        // No actual HTTP or external host: permanently pending mocked network.
        let result = within_deadline::<()>(Duration::from_millis(1), std::future::pending()).await;
        assert_eq!(result, Err(OfficialCatalogError::Unavailable));
        assert_eq!(
            within_deadline(Duration::from_secs(1), async {
                Ok::<_, OfficialCatalogError>(42)
            })
            .await,
            Ok(42)
        );
    }
}
