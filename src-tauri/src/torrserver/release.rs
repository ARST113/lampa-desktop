use serde::Deserialize;
use std::path::Path;
use url::Url;

pub const MAX_RELEASE_ASSET_SIZE: u64 = 512 * 1024 * 1024;
const REPO_OWNER: &str = "YouROK";
const REPO_NAME: &str = "TorrServer";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetTarget {
    pub os: &'static str,
    pub arch: &'static str,
    pub extension: &'static str,
}

impl AssetTarget {
    pub const fn windows(arch: &'static str) -> Self {
        Self {
            os: "windows",
            arch,
            extension: "exe",
        }
    }

    pub fn asset_name(self, use_gst: bool) -> String {
        let gst = if use_gst { "-gst" } else { "" };
        format!(
            "TorrServer{gst}-{}-{}.{}",
            self.os, self.arch, self.extension
        )
    }
}

pub fn windows_target() -> Result<AssetTarget, String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "x86" => "386",
        "aarch64" => "arm64",
        other => return Err(format!("Неподдерживаемая архитектура Windows: {other}")),
    };
    Ok(AssetTarget::windows(arch))
}

#[derive(Debug, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(default)]
    pub size: Option<u64>,
}

#[derive(Debug)]
pub struct SelectedAsset {
    pub name: String,
    pub url: Url,
    pub size: Option<u64>,
    pub use_gst: bool,
    pub warning: Option<&'static str>,
}

pub fn valid_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 128
        && tag
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && tag
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
}

pub fn validate_release(release: &Release) -> Result<(), String> {
    if !valid_release_tag(&release.tag_name) {
        return Err("GitHub вернул некорректный тег релиза".to_string());
    }
    Ok(())
}

fn valid_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\', '\0'])
        && name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
}

fn find_asset<'a>(
    release: &'a Release,
    target: AssetTarget,
    use_gst: bool,
    extension: &'static str,
) -> Result<&'a ReleaseAsset, String> {
    let expected = AssetTarget {
        extension,
        ..target
    }
    .asset_name(use_gst);
    let mut matches = release.assets.iter().filter(|asset| asset.name == expected);
    let asset = matches
        .next()
        .ok_or_else(|| format!("Не найден файл {expected} в релизе"))?;
    if matches.next().is_some() {
        return Err("GitHub вернул несколько одинаковых файлов релиза".to_string());
    }
    if asset
        .size
        .is_some_and(|size| size == 0 || size > MAX_RELEASE_ASSET_SIZE)
    {
        return Err("Некорректный размер файла релиза".to_string());
    }
    Ok(asset)
}

fn find_variant(
    release: &Release,
    target: AssetTarget,
    use_gst: bool,
) -> Result<&ReleaseAsset, String> {
    match find_asset(release, target, use_gst, "exe") {
        Ok(asset) => Ok(asset),
        Err(direct_error) => find_asset(release, target, use_gst, "zip").map_err(|_| direct_error),
    }
}

pub fn select_asset(
    release: &Release,
    target: AssetTarget,
    requested_gst: bool,
    allow_fallback: bool,
) -> Result<SelectedAsset, String> {
    validate_release(release)?;
    let mut use_gst = requested_gst;
    let mut warning = None;
    let asset = match find_variant(release, target, use_gst) {
        Ok(asset) => asset,
        Err(_error) if requested_gst && allow_fallback => {
            let fallback = find_variant(release, target, false)?;
            use_gst = false;
            warning = Some("Файл с GST не найден, скачана версия без GST");
            fallback
        }
        Err(error) => return Err(error),
    };
    Ok(SelectedAsset {
        name: asset.name.clone(),
        url: release_download_url(&release.tag_name, &asset.name)?,
        size: asset.size,
        use_gst,
        warning,
    })
}

pub fn latest_release_url() -> Result<Url, String> {
    Url::parse("https://api.github.com/repos/YouROK/TorrServer/releases/latest")
        .map_err(|_| "invalid GitHub API URL".to_string())
}

pub fn tagged_release_url(tag: &str) -> Result<Url, String> {
    if !valid_release_tag(tag) {
        return Err("Некорректная версия TorrServer".to_string());
    }
    let mut url = latest_release_url()?;
    let mut segments = url
        .path_segments_mut()
        .map_err(|_| "invalid GitHub API URL")?;
    segments.clear();
    segments.extend(["repos", REPO_OWNER, REPO_NAME, "releases", "tags", tag]);
    drop(segments);
    Ok(url)
}

pub fn release_download_url(tag: &str, asset: &str) -> Result<Url, String> {
    if !valid_release_tag(tag) || !valid_asset_name(asset) {
        return Err("Некорректный URL официального релиза".to_string());
    }
    let mut url = Url::parse("https://github.com/YouROK/TorrServer/releases/download/")
        .map_err(|_| "invalid GitHub download URL".to_string())?;
    let mut segments = url
        .path_segments_mut()
        .map_err(|_| "invalid GitHub download URL")?;
    segments.clear();
    segments.extend(["YouROK", REPO_NAME, "releases", "download", tag, asset]);
    drop(segments);
    Ok(url)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficialKind {
    Api,
    Download,
}

fn has_allowed_port(url: &Url) -> bool {
    url.port_or_known_default() == Some(443)
}

/// Validate every redirect, not only the first URL. Signed CDN query strings
/// are accepted only on GitHub's release asset hosts and are never logged.
pub fn validate_official_url(url: &Url, kind: OfficialKind) -> Result<(), String> {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || !url.password().is_none()
        || url.fragment().is_some()
        || !has_allowed_port(url)
    {
        return Err("Разрешены только официальные HTTPS-ресурсы GitHub".to_string());
    }
    match url.host_str() {
        Some("api.github.com") if kind == OfficialKind::Api => {
            if url.query().is_some() {
                return Err("Недопустимый GitHub API URL".to_string());
            }
            let segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
            let valid_tagged = segments.len() == 6
                && segments[0] == "repos"
                && segments[1] == "YouROK"
                && segments[2] == "TorrServer"
                && segments[3] == "releases"
                && segments[4] == "tags"
                && valid_release_tag(segments[5]);
            if url.path() == "/repos/YouROK/TorrServer/releases/latest" || valid_tagged {
                Ok(())
            } else {
                Err("Недопустимый GitHub API URL".to_string())
            }
        }
        Some("github.com") if kind == OfficialKind::Download => {
            if url.query().is_some() {
                return Err("Недопустимый URL загрузки GitHub".to_string());
            }
            let segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
            if segments.len() == 6
                && segments[0] == "YouROK"
                && segments[1] == "TorrServer"
                && segments[2] == "releases"
                && segments[3] == "download"
                && valid_release_tag(segments[4])
                && valid_asset_name(segments[5])
            {
                Ok(())
            } else {
                Err("Разрешены только релизы YouROK/TorrServer".to_string())
            }
        }
        Some("objects.githubusercontent.com" | "release-assets.githubusercontent.com")
            if kind == OfficialKind::Download =>
        {
            Ok(())
        }
        _ => Err("Разрешены только официальные хосты GitHub".to_string()),
    }
}

pub fn archive_executable_name(asset_name: &str) -> Result<String, String> {
    if !valid_asset_name(asset_name) {
        return Err("Некорректное имя архива".to_string());
    }
    let path = Path::new(asset_name);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "Некорректное имя архива".to_string())?;
    Ok(format!("{stem}.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str, names: &[&str]) -> Release {
        Release {
            tag_name: tag.into(),
            assets: names
                .iter()
                .map(|name| ReleaseAsset {
                    name: (*name).into(),
                    size: Some(1024),
                })
                .collect(),
        }
    }

    #[test]
    fn selects_exact_windows_architecture_and_gst_variant() {
        let target = AssetTarget::windows("amd64");
        assert_eq!(target.asset_name(false), "TorrServer-windows-amd64.exe");
        assert_eq!(target.asset_name(true), "TorrServer-gst-windows-amd64.exe");
        let release = release(
            "MatriX.151",
            &[
                "TorrServer-windows-386.exe",
                "TorrServer-windows-amd64.exe",
                "TorrServer-gst-windows-amd64.exe",
                "SHA256SUMS.txt",
            ],
        );
        let selected = select_asset(&release, target, true, false).unwrap();
        assert_eq!(selected.name, "TorrServer-gst-windows-amd64.exe");
        assert!(selected.use_gst);
        assert_eq!(selected.url.host_str(), Some("github.com"));
        assert_eq!(
            selected.url.path(),
            "/YouROK/TorrServer/releases/download/MatriX.151/TorrServer-gst-windows-amd64.exe"
        );
    }

    #[test]
    fn selects_official_zip_when_direct_exe_is_absent() {
        let release = release("Silo.3", &["TorrServer-windows-amd64.zip"]);
        let selected = select_asset(&release, AssetTarget::windows("amd64"), false, false).unwrap();
        assert_eq!(selected.name, "TorrServer-windows-amd64.zip");
        assert_eq!(
            archive_executable_name(&selected.name).unwrap(),
            "TorrServer-windows-amd64.exe"
        );
    }

    #[test]
    fn gst_fallback_is_explicit_and_never_selects_another_architecture() {
        let target = AssetTarget::windows("amd64");
        let release = release(
            "Silo.3",
            &[
                "TorrServer-windows-amd64.exe",
                "TorrServer-gst-windows-386.exe",
            ],
        );
        let selected = select_asset(&release, target, true, true).unwrap();
        assert!(!selected.use_gst);
        assert!(selected.warning.is_some());
        assert_eq!(selected.name, "TorrServer-windows-amd64.exe");
        assert!(select_asset(&release, target, true, false).is_err());
    }

    #[test]
    fn rejects_duplicate_assets_and_invalid_sizes() {
        let target = AssetTarget::windows("amd64");
        let duplicate = release(
            "Silo.3",
            &[
                "TorrServer-windows-amd64.exe",
                "TorrServer-windows-amd64.exe",
            ],
        );
        assert!(select_asset(&duplicate, target, false, false).is_err());
        let mut oversized = release("Silo.3", &["TorrServer-windows-amd64.exe"]);
        oversized.assets[0].size = Some(MAX_RELEASE_ASSET_SIZE + 1);
        assert!(select_asset(&oversized, target, false, false).is_err());
    }

    #[test]
    fn release_tags_and_api_urls_reject_injection() {
        assert!(tagged_release_url("MatriX.151").is_ok());
        for invalid in [
            "../latest",
            "v1/../../evil",
            "v1?token=secret",
            "v1; calc",
            "v1\\evil",
            "",
        ] {
            assert!(tagged_release_url(invalid).is_err(), "accepted {invalid}");
        }
        assert!(validate_release(&release("bad/tag", &[])).is_err());
        for invalid in ["../evil.exe", "..", ".hidden.exe", "bad/name.exe"] {
            assert!(
                release_download_url("Silo.3", invalid).is_err(),
                "accepted {invalid}"
            );
            assert!(
                archive_executable_name(invalid).is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[test]
    fn official_urls_reject_other_hosts_repos_and_signed_initial_urls() {
        let download = release_download_url("Silo.3", "TorrServer-windows-amd64.exe").unwrap();
        validate_official_url(&download, OfficialKind::Download).unwrap();
        validate_official_url(&latest_release_url().unwrap(), OfficialKind::Api).unwrap();
        let tagged = tagged_release_url("Silo.3").unwrap();
        validate_official_url(&tagged, OfficialKind::Api).unwrap();
        for invalid in [
            "http://github.com/YouROK/TorrServer/releases/download/Silo.3/TorrServer-windows-amd64.exe",
            "https://evil.example/YouROK/TorrServer/releases/download/Silo.3/TorrServer-windows-amd64.exe",
            "https://github.com/Other/TorrServer/releases/download/Silo.3/TorrServer-windows-amd64.exe",
            "https://github.com/YouROK/TorrServer/releases/download/Silo.3/TorrServer-windows-amd64.exe?token=secret",
            "https://user:secret@github.com/YouROK/TorrServer/releases/download/Silo.3/TorrServer-windows-amd64.exe",
        ] {
            assert!(validate_official_url(&Url::parse(invalid).unwrap(), OfficialKind::Download).is_err());
        }
        let cdn = Url::parse("https://objects.githubusercontent.com/github-production-release-asset/1?signature=secret").unwrap();
        validate_official_url(&cdn, OfficialKind::Download).unwrap();
        assert!(validate_official_url(&cdn, OfficialKind::Api).is_err());
    }

    #[test]
    fn metadata_can_be_deserialized_without_trusting_browser_urls() {
        let release: Release = serde_json::from_value(json!({
            "tag_name": "Silo.3",
            "assets": [{
                "name": "TorrServer-windows-amd64.exe",
                "size": 100,
                "browser_download_url": "https://evil.example/payload"
            }]
        }))
        .unwrap();
        let selected = select_asset(&release, AssetTarget::windows("amd64"), false, false).unwrap();
        assert_eq!(selected.url.host_str(), Some("github.com"));
    }
}
