//! Updates of Cave itself. Its releases on GitHub are tagged v<version> and
//! carry Cave.zip (.github/workflows/release.yml): the app compares its
//! version with the latest one and, on request, replaces itself.
//!
//! A file downloaded by Cave gets no quarantine mark (only browsers and
//! apps that ask for it set one): the new Cave.app opens without macOS
//! asking for "Open Anyway" again, signed or not.

use crate::config::cache_dir;
use crate::runtimes::{self, download_checked, version_key, InstallStep, Release};
use crate::tr;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

/// A release of the app.
#[derive(Debug, PartialEq)]
pub struct AppRelease {
    /// "0.5.0"
    pub version: String,
    /// "v0.5.0"
    pub tag: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    /// Release notes (Markdown).
    pub notes: String,
}

/// The latest release of the app, if newer than `current` ("0.4.0").
pub fn available(current: &str) -> Result<Option<AppRelease>> {
    let latest = latest_app(&runtimes::fetch_releases()?)?;
    Ok(latest.filter(|r| runtimes::is_newer(&r.version, current)))
}

/// In the list of releases (GitHub API), the app's with the highest
/// version: a v<version> tag with Cave.zip, outside drafts and pre-releases.
fn latest_app(releases: &str) -> Result<Option<AppRelease>> {
    let releases: Vec<Release> = serde_json::from_str(releases).context("GitHub releases")?;
    Ok(releases
        .iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let version = r.tag_name.strip_prefix('v')?;
            let zip = r.assets.iter().find(|a| a.name == "Cave.zip")?;
            Some(AppRelease {
                version: version.to_string(),
                tag: r.tag_name.clone(),
                url: zip.browser_download_url.clone(),
                size: zip.size,
                sha256: zip.digest.as_deref()?.strip_prefix("sha256:")?.to_string(),
                notes: r.body.clone().unwrap_or_default(),
            })
        })
        .max_by_key(|r| version_key(&r.version)))
}

/// Can the app at `bundle` (…/Cave.app) be replaced where it is? Its
/// folder must be writable: Applications is, for an administrator.
pub fn can_replace(bundle: &Path) -> bool {
    let Some(dir) = bundle.parent() else { return false };
    let probe = dir.join(format!(".cave-write-test-{}", std::process::id()));
    let writable = fs::write(&probe, b"").is_ok();
    let _ = fs::remove_file(&probe);
    writable
}

/// Downloads the release's Cave.zip, checks it, and puts its Cave.app in
/// place of `bundle`. The running app keeps working from its files until it
/// restarts. None if `cancel` stopped the download.
pub fn install(
    release: &AppRelease,
    bundle: &Path,
    progress: &dyn Fn(InstallStep),
    cancel: &AtomicBool,
) -> Result<Option<()>> {
    let dir = bundle.parent().with_context(|| tr!("dossier de l'application", "the app's folder"))?;
    let cache = cache_dir()?.join("app");
    fs::create_dir_all(&cache)?;
    let zip = cache.join(format!("Cave-{}.zip", release.version));
    if !zip.is_file() && !download_checked(&release.url, release.size, &release.sha256, &zip, progress, cancel)? {
        return Ok(None);
    }

    progress(InstallStep::Extract);
    // Unpacked next to the app: on the same volume, the switch is a rename.
    let staging = dir.join(format!(".Cave-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let result = replace(release, bundle, &zip, &staging);
    let _ = fs::remove_dir_all(&staging);
    if result.is_ok() {
        let _ = fs::remove_file(&zip);
    }
    result.map(Some)
}

fn replace(release: &AppRelease, bundle: &Path, zip: &Path, staging: &Path) -> Result<()> {
    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(zip)
        .arg(staging)
        .status()
        .context("starting ditto")?;
    let new = staging.join("Cave.app");
    if !status.success() || !new.join("Contents/MacOS").is_dir() {
        bail!(tr!("Cave.zip ne contient pas Cave.app", "Cave.zip does not contain Cave.app"));
    }
    let version = bundle_version(&new);
    if version.as_deref() != Some(release.version.as_str()) {
        bail!(tr!(
            "Cave.zip contient la version {}, pas {}",
            "Cave.zip holds version {}, not {}",
            version.unwrap_or_default(),
            release.version
        ));
    }
    // In case the archive came marked from elsewhere.
    let _ = Command::new("/usr/bin/xattr").args(["-dr", "com.apple.quarantine"]).arg(&new).status();

    let old = staging.join("Cave-old.app");
    fs::rename(bundle, &old).with_context(|| tr!("mise de côté de {}", "moving aside {}", bundle.display()))?;
    if let Err(e) = fs::rename(&new, bundle) {
        let _ = fs::rename(&old, bundle);
        bail!(tr!("remplacement de {} impossible : {e}", "could not replace {}: {e}", bundle.display()));
    }
    Ok(())
}

/// CFBundleShortVersionString of an app bundle ("0.5.0").
fn bundle_version(bundle: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleShortVersionString", "raw", "-o", "-"])
        .arg(bundle.join("Contents/Info.plist"))
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_latest_app_release() {
        let release = |tag: &str, draft: bool, assets: &str| {
            format!(r#"{{"tag_name":"{tag}","published_at":"2026-10-18T10:00:00Z","draft":{draft},"prerelease":false,"body":"notes {tag}","assets":[{assets}]}}"#)
        };
        let zip = |digest: &str| {
            format!(r#"{{"name":"Cave.zip","browser_download_url":"https://example.com/Cave.zip","size":7,"digest":"{digest}"}}"#)
        };
        let runtime = r#"{"name":"wine-cx-27.0.0.tar.xz","browser_download_url":"https://example.com/r","size":9,"digest":"sha256:r"}"#;
        let releases = format!(
            "[{},{},{},{}]",
            release("v0.10.0", true, &zip("sha256:draft")),
            release("wine-cx-27.0.0", false, runtime),
            release("v0.9.1", false, &zip("sha256:abc")),
            release("v0.4.0", false, &zip("sha256:old")),
        );
        let latest = latest_app(&releases).unwrap().unwrap();
        assert_eq!(latest.version, "0.9.1", "drafts and runtime releases left out; 0.9.1 > 0.4.0");
        assert_eq!(latest.sha256, "abc");
        assert_eq!(latest.notes, "notes v0.9.1");
        assert!(runtimes::is_newer(&latest.version, "0.4.0"));
        assert!(!runtimes::is_newer(&latest.version, "0.9.1"));
    }

    #[test]
    fn sees_whether_the_app_folder_is_writable() {
        let dir = std::env::temp_dir().join(format!("cave-replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(can_replace(&dir.join("Cave.app")));
        assert!(!can_replace(Path::new("/System/Applications/Cave.app")));
        fs::remove_dir_all(&dir).unwrap();
    }
}
