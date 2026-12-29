use crate::core::archive::hex_lower;
use crate::core::events::{CoreError, ReleaseInfo};
use crate::profile::SourceSpec;
use crate::core::version::Version;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const DOWNLOAD_BUFFER_SIZE: usize = 64 * 1024;
const PROGRESS_THROTTLE: Duration = Duration::from_millis(100);
const SPEED_WINDOW: Duration = Duration::from_millis(500);
/// Límite total de una consulta a la API, incluida la lectura de la respuesta.
pub const API_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadResult {
    pub bytes_written: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestAssets {
    pub tag_name: String,
    pub assets: Vec<String>,
}

pub trait ReleaseSource {
    fn fetch_latest(&self) -> Result<ReleaseInfo, CoreError>;

    fn download_asset(
        &self,
        release: &ReleaseInfo,
        dest: &Path,
        cancel_flag: &AtomicBool,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<DownloadResult, CoreError>;
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseDto {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    body: Option<String>,
    assets: Vec<GitHubAssetDto>,
}

#[derive(Debug, Deserialize)]
struct GitHubAssetDto {
    name: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
}

impl From<GitHubReleaseDto> for LatestAssets {
    fn from(dto: GitHubReleaseDto) -> Self {
        Self {
            tag_name: dto.tag_name,
            assets: dto.assets.into_iter().map(|a| a.name).collect(),
        }
    }
}

pub struct GitHubClient {
    agent: ureq::Agent,
    source: SourceSpec,
    token: Option<String>,
}

impl GitHubClient {
    pub fn new(source: SourceSpec, token: Option<String>) -> Self {
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .build();
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .build();
        Self {
            agent: config.into(),
            source,
            token,
        }
    }

    pub fn fetch_latest_assets(&self) -> Result<LatestAssets, CoreError> {
        self.fetch_release_dto().map(LatestAssets::from)
    }

    fn fetch_release_dto(&self) -> Result<GitHubReleaseDto, CoreError> {
        let repo = &self.source.repo;
        let url = if self.source.prerelease {
            format!("https://api.github.com/repos/{repo}/releases?per_page=20")
        } else {
            format!("https://api.github.com/repos/{repo}/releases/latest")
        };
        if self.source.prerelease {
            let list: Vec<GitHubReleaseDto> = self.get_json(&url, API_TIMEOUT)?;
            select_release(list).ok_or_else(|| {
                CoreError::new(
                    "No published release was found on GitHub.",
                    format!("No non-draft release in {url}"),
                )
            })
        } else {
            self.get_json(&url, API_TIMEOUT)
        }
    }

    fn get_json<T: DeserializeOwned>(&self, url: &str, timeout: Duration) -> Result<T, CoreError> {
        let mut req = self
            .agent
            .get(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("User-Agent", "craft-updater")
            .header("Accept", "application/vnd.github+json");

        if let Some(tok) = &self.token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }

        let response = req.call().map_err(|e| map_ureq_error("contacting GitHub", url, e))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(map_http_status("checking the latest version on GitHub", status, url));
        }

        serde_json::from_reader(response.into_body().into_reader()).map_err(|e| {
            let user_message = if e.is_io() {
                "GitHub stopped responding. Try again."
            } else {
                "The GitHub response does not have the expected format."
            };
            CoreError::new(user_message, format!("reading JSON from {url}: {e}"))
        })
    }
}

impl ReleaseSource for GitHubClient {
    fn fetch_latest(&self) -> Result<ReleaseInfo, CoreError> {
        let dto = self.fetch_release_dto()?;
        let notes = dto.body.clone().unwrap_or_default();

        let tag_no_prefix = strip_tag_prefix(&dto.tag_name, &self.source.tag_prefix);
        let expected_asset =
            resolve_asset_name(&self.source.asset, &dto.tag_name, &self.source.tag_prefix);

        let asset = dto
            .assets
            .into_iter()
            .find(|a| a.name.eq_ignore_ascii_case(&expected_asset))
            .ok_or_else(|| {
                CoreError::new(
                    format!(
                        "Release {} does not include the expected file ({expected_asset}).",
                        dto.tag_name
                    ),
                    format!("Expected asset {expected_asset} not found in tag {}", dto.tag_name),
                )
            })?;

        let version = Version::parse(tag_no_prefix)
            .map(|v| v.to_string())
            .unwrap_or_else(|| tag_no_prefix.to_string());
        let sha256_digest = normalize_digest(asset.digest.as_deref());
        let checked_at = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());

        Ok(ReleaseInfo {
            version,
            tag_name: dto.tag_name,
            asset_name: asset.name,
            asset_size_bytes: asset.size,
            download_url: asset.browser_download_url,
            sha256_digest,
            checked_at,
            notes,
        })
    }

    fn download_asset(
        &self,
        release: &ReleaseInfo,
        dest: &Path,
        cancel_flag: &AtomicBool,
        on_progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<DownloadResult, CoreError> {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(CoreError::cancelled());
        }

        let response = self
            .agent
            .get(&release.download_url)
            .header("User-Agent", "craft-updater")
            .call()
            .map_err(|e| map_ureq_error("downloading the update", &release.download_url, e))?;

        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(map_http_status(
                "downloading the update package",
                status,
                &release.download_url,
            ));
        }

        let total_bytes = (release.asset_size_bytes > 0).then_some(release.asset_size_bytes);
        let mut reader = response.into_body().into_reader();
        let mut out_file = File::create(dest).map_err(|e| {
            CoreError::new(
                "Could not create the temporary download file.",
                format!("create {}: {e}", dest.display()),
            )
        })?;

        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; DOWNLOAD_BUFFER_SIZE];
        let mut downloaded: u64 = 0;

        let mut window_start = Instant::now();
        let mut window_bytes: u64 = 0;
        let mut last_speed_bps: Option<u64> = None;
        let mut last_emit = Instant::now() - PROGRESS_THROTTLE;

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(CoreError::cancelled());
            }

            let n = reader.read(&mut buf).map_err(|e| {
                CoreError::new(
                    "The download from GitHub was interrupted.",
                    format!("download read error: {e}"),
                )
            })?;
            if n == 0 {
                break;
            }

            out_file.write_all(&buf[..n]).map_err(|e| {
                CoreError::new(
                    "Could not save the download to disk.",
                    format!("write {}: {e}", dest.display()),
                )
            })?;
            hasher.update(&buf[..n]);

            downloaded = downloaded.saturating_add(n as u64);
            window_bytes = window_bytes.saturating_add(n as u64);

            let window_elapsed = window_start.elapsed();
            if window_elapsed >= SPEED_WINDOW {
                let secs = window_elapsed.as_secs_f64();
                if secs > 0.0 {
                    last_speed_bps = Some((window_bytes as f64 / secs) as u64);
                }
                window_start = Instant::now();
                window_bytes = 0;
            }

            if last_emit.elapsed() >= PROGRESS_THROTTLE {
                on_progress(DownloadProgress {
                    downloaded_bytes: downloaded,
                    total_bytes,
                    speed_bps: last_speed_bps,
                });
                last_emit = Instant::now();
            }
        }

        out_file.flush().map_err(|e| {
            CoreError::new(
                "Could not finish writing the download.",
                format!("flush {}: {e}", dest.display()),
            )
        })?;

        on_progress(DownloadProgress {
            downloaded_bytes: downloaded,
            total_bytes,
            speed_bps: last_speed_bps,
        });

        Ok(DownloadResult {
            bytes_written: downloaded,
            sha256: hex_lower(&hasher.finalize()),
        })
    }
}

fn select_release(list: Vec<GitHubReleaseDto>) -> Option<GitHubReleaseDto> {
    list.into_iter().find(|r| !r.draft)
}

pub(crate) fn strip_tag_prefix<'a>(tag: &'a str, prefix: &str) -> &'a str {
    match tag.get(..prefix.len()) {
        Some(head) if !prefix.is_empty() && head.eq_ignore_ascii_case(prefix) => &tag[prefix.len()..],
        _ => tag,
    }
}

pub fn resolve_asset_name(pattern: &str, tag: &str, tag_prefix: &str) -> String {
    pattern.replace("{version}", strip_tag_prefix(tag, tag_prefix))
}

pub fn normalize_digest(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .map(|s| s.strip_prefix("sha256:").or_else(|| s.strip_prefix("SHA256:")).unwrap_or(s))
        .map(str::to_ascii_lowercase)
        .filter(|s| !s.is_empty())
}

fn map_http_status(action: &str, status: u16, url: &str) -> CoreError {
    let user_message = match status {
        403 | 429 => format!("GitHub temporarily rate-limited requests while {action} (HTTP {status}). Configure a token or try again later."),
        404 => format!("The resource was not found on GitHub while {action} (HTTP 404)."),
        _ => format!("GitHub responded with an HTTP {status} error while {action}."),
    };
    CoreError::new(user_message, format!("HTTP {status} for {url}"))
}

fn map_ureq_error(action: &str, url: &str, err: ureq::Error) -> CoreError {
    let user_message = match &err {
        ureq::Error::Timeout(_) => {
            format!("Network request timed out while {action}.")
        }
        _ => format!("Could not connect to GitHub while {action}."),
    };
    CoreError::new(user_message, format!("ureq error for {url}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::{
        GitHubClient, GitHubReleaseDto, LatestAssets, normalize_digest, resolve_asset_name,
        select_release,
    };
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    #[test]
    fn api_query_gives_up_when_the_response_stalls() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            let _ = conn.read(&mut [0u8; 2048]);
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"tag_name\":").unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(20));
        });

        let client = GitHubClient::new(Default::default(), None);
        let start = Instant::now();
        let res: Result<GitHubReleaseDto, _> = client.get_json(&url, Duration::from_millis(500));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(res.unwrap_err().user_message, "GitHub stopped responding. Try again.");
        let _ = done_tx.send(());
        handle.join().unwrap();
    }

    #[test]
    fn normalizes_sha256_digest_prefix_and_case() {
        assert_eq!(
            normalize_digest(Some("  sha256:ABCDEF0123  ")),
            Some("abcdef0123".to_string())
        );
        assert_eq!(
            normalize_digest(Some("SHA256:99AA")),
            Some("99aa".to_string())
        );
        assert_eq!(normalize_digest(Some("   ")), None);
        assert_eq!(normalize_digest(None), None);
    }

    #[test]
    fn resolves_asset_name_with_and_without_prefix() {
        let pat = "app-{version}-win.zip";
        assert_eq!(resolve_asset_name(pat, "v1.2.3", "v"), "app-1.2.3-win.zip");
        assert_eq!(resolve_asset_name(pat, "V1.2.3", "v"), "app-1.2.3-win.zip");
        assert_eq!(resolve_asset_name(pat, "1.2.3", ""), "app-1.2.3-win.zip");
        assert_eq!(resolve_asset_name(pat, "app-v2.0.0", "app-v"), "app-2.0.0-win.zip");
        assert_eq!(resolve_asset_name(pat, "1.2.3", "v"), "app-1.2.3-win.zip");
    }

    #[test]
    fn prerelease_selection_skips_drafts() {
        let list: Vec<GitHubReleaseDto> = serde_json::from_str(
            r#"[{"tag_name":"v3.0.0","draft":true,"assets":[]},
                {"tag_name":"v2.1.0-rc1","assets":[]},
                {"tag_name":"v2.0.0","assets":[]}]"#,
        )
        .unwrap();
        assert_eq!(select_release(list).unwrap().tag_name, "v2.1.0-rc1");
        assert!(select_release(Vec::new()).is_none());
    }

    #[test]
    fn converts_release_dto_to_latest_assets() {
        let dto: GitHubReleaseDto = serde_json::from_str(
            r#"{
                "tag_name": "v1.4.0",
                "assets": [
                    {"name": "app-win.zip", "size": 1024, "browser_download_url": "https://example.invalid/a.zip", "digest": "sha256:aa"},
                    {"name": "app.exe", "size": 512, "browser_download_url": "https://example.invalid/a.exe"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            LatestAssets::from(dto),
            LatestAssets {
                tag_name: "v1.4.0".to_string(),
                assets: vec!["app-win.zip".to_string(), "app.exe".to_string()],
            }
        );

        let empty_dto: GitHubReleaseDto =
            serde_json::from_str(r#"{"tag_name": "v0.1.0", "assets": []}"#).unwrap();
        assert_eq!(
            LatestAssets::from(empty_dto),
            LatestAssets {
                tag_name: "v0.1.0".to_string(),
                assets: Vec::new(),
            }
        );
    }
}
