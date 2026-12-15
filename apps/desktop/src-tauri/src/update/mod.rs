//! Windows 绿色免安装版签名自更新通道。
//!
//! 绿色版通过 `portable-latest.json`（与 NSIS 安装包同源的 minisign 私钥签名）获取更新，
//! 验证签名后解压并安全替换当前主程序与 `WebView2Loader.dll`，同时保留同目录 `data\`。

pub(crate) mod replacement;

use std::{cmp::Ordering, env, process::Command};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};
use url::Url;

const PORTABLE_MANIFEST_URL: &str =
    "https://github.com/haxsd/haxsd-byok/releases/latest/download/portable-latest.json";
const TAURI_CONFIG_JSON: &str = include_str!("../../tauri.conf.json");
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct PortableUpdateInfo {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    pub url: String,
    pub signature: String,
}

#[derive(Debug, Deserialize)]
struct PortableManifest {
    version: String,
    #[serde(default)]
    notes: String,
    platforms: std::collections::BTreeMap<String, PortablePlatformEntry>,
}

#[derive(Debug, Deserialize)]
struct PortablePlatformEntry {
    url: String,
    signature: String,
}

#[tauri::command]
pub(crate) async fn check_portable_update(
    app: tauri::AppHandle,
) -> Result<Option<PortableUpdateInfo>, String> {
    if !cfg!(windows) || !crate::portable::is_active() {
        return Ok(None);
    }
    let current_version = app.package_info().version.to_string();
    let manifest_text = fetch_text(PORTABLE_MANIFEST_URL).await?;
    parse_manifest_for_current(&manifest_text, &current_version)
}

#[tauri::command]
pub(crate) async fn install_portable_update(
    app: tauri::AppHandle,
    update: PortableUpdateInfo,
) -> Result<(), String> {
    if !cfg!(windows) || !crate::portable::is_active() {
        return Err("portable update is only available in Windows portable mode".into());
    }
    let current_version = app.package_info().version.to_string();
    let manifest_text = fetch_text(PORTABLE_MANIFEST_URL).await?;
    let authoritative =
        parse_manifest_for_current(&manifest_text, &current_version)?.ok_or_else(|| {
            format!("no newer portable update is available for version {current_version}")
        })?;
    let requested_version = update.version.trim().trim_start_matches('v');
    if authoritative.version != requested_version {
        return Err(format!(
            "portable update manifest version {} does not match requested version {requested_version}",
            authoritative.version
        ));
    }
    if !is_newer_version(&current_version, &authoritative.version)? {
        return Err(format!(
            "candidate version {} is not newer than current version {current_version}",
            authoritative.version
        ));
    }
    let download_url = validate_download_url(&authoritative.url)?;
    let pubkey = embedded_public_key()?;
    let signature = decode_signature(&authoritative.signature)?;

    let archive_bytes = fetch_bytes(download_url.as_str()).await?;
    let current_exe = env::current_exe().map_err(|error| format!("locate current exe: {error}"))?;
    let staged = tauri::async_runtime::spawn_blocking(move || {
        pubkey
            .verify(&archive_bytes, &signature, false)
            .map_err(|error| format!("portable update signature verification failed: {error:?}"))?;
        replacement::stage_archive(&archive_bytes, &current_exe)
    })
    .await
    .map_err(|error| format!("stage portable update: {error}"))??;

    let exe_again = env::current_exe().map_err(|error| format!("locate current exe: {error}"))?;
    if let Err(error) = Command::new(&staged.executable)
        .arg(replacement::APPLY_ARG)
        .arg(std::process::id().to_string())
        .arg(&exe_again)
        .spawn()
    {
        let _ = std::fs::remove_dir_all(&staged.stage_dir);
        return Err(format!("launch portable update helper: {error}"));
    }

    // 走 tauri::RESTART_EXIT_CODE：由 `desktop.rs` `ExitRequest::Restart` 原子写入优雅退出标记并落日志。
    app.exit(tauri::RESTART_EXIT_CODE);
    Ok(())
}

async fn read_response_limited(
    mut response: reqwest::Response,
    max_bytes: usize,
    url: &str,
) -> Result<Vec<u8>, String> {
    if let Some(length) = response.content_length() {
        if length > max_bytes as u64 {
            return Err(format!(
                "response from {url} exceeds {max_bytes} bytes (content-length {length})"
            ));
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("read {url}: {error}"))?
    {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response from {url} exceeds {max_bytes} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn build_http_client(timeout: std::time::Duration) -> Result<reqwest::Client, String> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if validate_download_url(attempt.url().as_str()).is_ok() {
            attempt.follow()
        } else {
            attempt.error("portable update redirect target is not allowed")
        }
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(policy)
        .build()
        .map_err(|error| format!("build HTTP client: {error}"))
}

async fn fetch_text(url: &str) -> Result<String, String> {
    let client = build_http_client(std::time::Duration::from_secs(30))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("request {url}: {error}"))?
        .error_for_status()
        .map_err(|error| format!("request {url} status: {error}"))?;
    let bytes = read_response_limited(response, MAX_MANIFEST_BYTES, url).await?;
    String::from_utf8(bytes).map_err(|error| format!("decode {url}: {error}"))
}

async fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let client = build_http_client(std::time::Duration::from_secs(180))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("download {url}: {error}"))?
        .error_for_status()
        .map_err(|error| format!("download {url} status: {error}"))?;
    read_response_limited(response, MAX_ARCHIVE_BYTES, url).await
}

fn embedded_public_key() -> Result<PublicKey, String> {
    parse_public_key_from_config(TAURI_CONFIG_JSON)
}

fn parse_public_key_from_config(config_json: &str) -> Result<PublicKey, String> {
    let config: serde_json::Value = serde_json::from_str(config_json)
        .map_err(|error| format!("parse embedded tauri.conf.json: {error}"))?;
    let encoded = config
        .pointer("/plugins/updater/pubkey")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "embedded tauri.conf.json has no plugins.updater.pubkey".to_string())?;
    let decoded_bytes = BASE64
        .decode(encoded.trim())
        .map_err(|error| format!("decode embedded updater public key base64: {error}"))?;
    let decoded_text = String::from_utf8(decoded_bytes)
        .map_err(|error| format!("updater public key is not UTF-8: {error}"))?;
    PublicKey::decode(&decoded_text)
        .map_err(|error| format!("decode embedded updater public key: {error:?}"))
}

fn decode_signature(encoded_signature: &str) -> Result<Signature, String> {
    let decoded_bytes = BASE64
        .decode(encoded_signature.trim())
        .map_err(|error| format!("decode update signature base64: {error}"))?;
    let decoded_text = String::from_utf8(decoded_bytes)
        .map_err(|error| format!("update signature is not UTF-8: {error}"))?;
    Signature::decode(&decoded_text).map_err(|error| format!("decode update signature: {error:?}"))
}

fn validate_download_url(raw_url: &str) -> Result<Url, String> {
    let url = Url::parse(raw_url.trim())
        .map_err(|error| format!("invalid portable update URL {raw_url}: {error}"))?;
    if url.scheme() != "https" {
        return Err(format!("portable update URL must use https: {raw_url}"));
    }
    let Some(host) = url.host_str().map(|value| value.to_ascii_lowercase()) else {
        return Err(format!("portable update URL has no host: {raw_url}"));
    };
    let allowed = host == "github.com"
        || host == "objects.githubusercontent.com"
        || host == "release-assets.githubusercontent.com"
        || host.ends_with(".githubusercontent.com");
    if !allowed {
        return Err(format!("portable update host is not allowed: {host}"));
    }
    Ok(url)
}

fn parse_manifest_for_current(
    manifest_json: &str,
    current_version: &str,
) -> Result<Option<PortableUpdateInfo>, String> {
    let manifest: PortableManifest = serde_json::from_str(manifest_json)
        .map_err(|error| format!("parse portable manifest: {error}"))?;
    let version = manifest.version.trim().trim_start_matches('v').to_string();
    if !is_newer_version(current_version, &version)? {
        return Ok(None);
    }
    let Some(platform) = manifest.platforms.get("windows-x86_64") else {
        return Ok(None);
    };
    validate_download_url(&platform.url)?;
    decode_signature(&platform.signature)?;
    Ok(Some(PortableUpdateInfo {
        version,
        notes: manifest.notes,
        url: platform.url.clone(),
        signature: platform.signature.clone(),
    }))
}

#[derive(Debug, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<String>,
}

fn parse_semver(raw: &str) -> Result<SemVer, String> {
    let trimmed = raw.trim().trim_start_matches('v');
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, pre) = match without_build.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
        Some(_) => return Err(format!("invalid semantic version: {raw}")),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!("invalid semantic version: {raw}"));
    };
    let major = major
        .parse::<u64>()
        .map_err(|_| format!("invalid semantic version: {raw}"))?;
    let minor = minor
        .parse::<u64>()
        .map_err(|_| format!("invalid semantic version: {raw}"))?;
    let patch = patch
        .parse::<u64>()
        .map_err(|_| format!("invalid semantic version: {raw}"))?;
    let prerelease = pre
        .map(|value| value.split('.').map(ToString::to_string).collect())
        .unwrap_or_default();
    Ok(SemVer {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn compare_prerelease_id(left: &str, right: &str) -> Ordering {
    match (left.parse::<u64>(), right.parse::<u64>()) {
        (Ok(a), Ok(b)) => a.cmp(&b),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => left.cmp(right),
    }
}

fn compare_semver(left: &SemVer, right: &SemVer) -> Ordering {
    (left.major, left.minor, left.patch)
        .cmp(&(right.major, right.minor, right.patch))
        .then_with(
            || match (left.prerelease.is_empty(), right.prerelease.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in left.prerelease.iter().zip(&right.prerelease) {
                        let ord = compare_prerelease_id(a, b);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    left.prerelease.len().cmp(&right.prerelease.len())
                }
            },
        )
}

pub(crate) fn is_newer_version(current: &str, candidate: &str) -> Result<bool, String> {
    let current = parse_semver(current)?;
    let candidate = parse_semver(candidate)?;
    Ok(compare_semver(&candidate, &current) == Ordering::Greater)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_tauri_updater_public_key_decodes() {
        embedded_public_key().expect("tauri.conf.json pubkey must decode cleanly");
    }

    #[test]
    fn signature_verification_rejects_tampered_payload_or_bad_signature() {
        let pubkey = embedded_public_key().unwrap();
        let bad_sig =
            BASE64.encode("untrusted comment: test\nRWRpcmVzdGVzdHRlc3R0ZXN0dGVzdHRlc3R0ZXN0\n");
        let parsed = decode_signature(&bad_sig);
        if let Ok(sig) = parsed {
            assert!(pubkey.verify(b"tampered-zip", &sig, false).is_err());
        }
        assert!(decode_signature("not-base64!!!").is_err());
    }

    #[test]
    fn compares_semantic_versions_and_prereleases() {
        assert!(is_newer_version("1.9.7", "1.9.8").unwrap());
        assert!(is_newer_version("1.9.8-beta.1", "1.9.8-beta.2").unwrap());
        assert!(is_newer_version("1.9.8-rc.1", "1.9.8").unwrap());
        assert!(!is_newer_version("1.9.8", "1.9.8-rc.1").unwrap());
        assert!(!is_newer_version("1.9.8", "1.9.8").unwrap());
        assert!(!is_newer_version("1.10.0", "1.9.9").unwrap());
    }

    #[test]
    fn validates_download_urls_against_https_github_hosts() {
        assert!(validate_download_url(
            "https://github.com/haxsd/haxsd-byok/releases/download/haxsd-byok-v1.9.8/app.zip"
        )
        .is_ok());
        assert!(validate_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/foo.zip"
        )
        .is_ok());
        assert!(
            validate_download_url("https://release-assets.githubusercontent.com/foo.zip").is_ok()
        );
        assert!(validate_download_url("http://github.com/haxsd/haxsd-byok/app.zip").is_err());
        assert!(validate_download_url("https://evil.example.com/app.zip").is_err());
        assert!(validate_download_url("https://github.com.evil.example/app.zip").is_err());
        assert!(validate_download_url("https://evilgithubusercontent.com/app.zip").is_err());
    }

    #[test]
    fn manifest_parser_returns_update_when_newer_and_valid() {
        let valid_sig = BASE64.encode(
            "untrusted comment: signature from minisign secret key\n\
             RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n\
             trusted comment: timestamp:1556193335\tfile:test\n\
             y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==",
        );
        let archive_url = "https://github.com/haxsd/haxsd-byok/releases/download/haxsd-byok-v1.9.8/haxsd-byok-1.9.8-windows-x64-portable.zip";
        let manifest = format!(
            r#"{{
              "version": "v1.9.8",
              "notes": "release",
              "platforms": {{
                "windows-x86_64": {{
                  "url": "{archive_url}",
                  "signature": "{valid_sig}"
                }}
              }}
            }}"#,
        );
        let parsed = parse_manifest_for_current(&manifest, "1.9.7")
            .unwrap()
            .expect("newer manifest should return update info");
        assert_eq!(
            parsed,
            PortableUpdateInfo {
                version: "1.9.8".into(),
                notes: "release".into(),
                url: archive_url.into(),
                signature: valid_sig.clone(),
            }
        );
        assert!(parse_manifest_for_current(&manifest, "1.9.8")
            .unwrap()
            .is_none());
        assert!(parse_manifest_for_current(&manifest, "1.9.9")
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn read_response_limited_rejects_oversized_content_length_and_chunked_body() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        const DECLARED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n01234567890123456789012345678901";
        const CHUNKED: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n8\r\n12345678\r\n8\r\nabcdefgh\r\n3\r\nXYZ\r\n0\r\n\r\n";

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for response in [DECLARED, CHUNKED, CHUNKED] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request);
                stream.write_all(response).unwrap();
                stream.flush().unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let declared = client
            .get(format!("http://{addr}/declared"))
            .send()
            .await
            .unwrap();
        let error = read_response_limited(declared, 16, "declared")
            .await
            .unwrap_err();
        assert!(error.contains("content-length"), "{error}");

        let chunked = client
            .get(format!("http://{addr}/chunked"))
            .send()
            .await
            .unwrap();
        let error = read_response_limited(chunked, 16, "chunked")
            .await
            .unwrap_err();
        assert!(error.contains("exceeds 16 bytes"), "{error}");

        let ok = client
            .get(format!("http://{addr}/ok"))
            .send()
            .await
            .unwrap();
        let body = read_response_limited(ok, 19, "ok").await.unwrap();
        assert_eq!(body, b"12345678abcdefghXYZ");

        handle.join().unwrap();
    }
}
