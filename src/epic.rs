//! Epic Games Launcher: installation, installed games, launching them.
//!
//! Its interface (CEF, like Steam's) displays fine under Wine: no shim here.
//! Each game it installs is described by a JSON manifest in
//! C:\ProgramData\Epic\EpicGamesLauncher\Data\Manifests, and the launcher
//! starts it itself, handling sign-in and DRM, from a
//! com.epicgames.launcher://apps/… address.

use crate::bottle::Bottle;
use crate::config::{cache_dir, download};
use crate::processes::{self, Processes};
use crate::runner::{run_exe, run_in_bottle, RunResult};
use crate::tr;
use anyhow::{bail, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const INSTALLER_URL: &str =
    "https://launcher-public-service-prod06.ol.epicgames.com/launcher/api/installer/download/EpicGamesLauncherInstaller.msi";

/// The launcher's folder in the bottle.
pub fn launcher_dir(bottle: &Bottle) -> PathBuf {
    bottle.prefix().join("drive_c/Program Files/Epic Games/Launcher")
}

pub fn launcher_exe(bottle: &Bottle) -> PathBuf {
    launcher_dir(bottle).join("Portal/Binaries/Win64/EpicGamesLauncher.exe")
}

pub fn is_installed(bottle: &Bottle) -> bool {
    launcher_exe(bottle).is_file()
}

/// A game installed by the launcher.
#[derive(Debug, Clone, PartialEq)]
pub struct Game {
    /// Epic's identifier of the installed app, stable: "6ad6da19…".
    pub app_name: String,
    pub name: String,
    pub namespace: String,
    pub item_id: String,
    /// Install folder, as a macOS path.
    pub dir: PathBuf,
}

/// The fields of a manifest (.item) that cave uses.
#[derive(serde::Deserialize)]
struct Manifest {
    #[serde(rename = "DisplayName")]
    display_name: String,
    #[serde(rename = "AppName")]
    app_name: String,
    #[serde(rename = "CatalogNamespace", default)]
    namespace: String,
    #[serde(rename = "CatalogItemId", default)]
    item_id: String,
    #[serde(rename = "InstallLocation")]
    install_location: String,
    #[serde(rename = "bIsIncompleteInstall", default)]
    incomplete: bool,
    #[serde(rename = "AppCategories", default)]
    categories: Vec<String>,
    /// Set for a DLC: the game it belongs to.
    #[serde(rename = "MainGameAppName", default)]
    main_game: String,
}

fn manifests_dir(bottle: &Bottle) -> PathBuf {
    bottle.prefix().join("drive_c/ProgramData/Epic/EpicGamesLauncher/Data/Manifests")
}

/// Games installed by the launcher, by name. DLC and unfinished
/// installations are left out.
pub fn installed(bottle: &Bottle) -> Vec<Game> {
    let Ok(entries) = fs::read_dir(manifests_dir(bottle)) else {
        return vec![];
    };
    let mut games: Vec<Game> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "item"))
        .filter_map(|p| parse_manifest(&fs::read_to_string(p).ok()?))
        .filter_map(|m| {
            Some(Game {
                dir: bottle.unix_path(&m.install_location)?,
                app_name: m.app_name,
                name: m.display_name,
                namespace: m.namespace,
                item_id: m.item_id,
            })
        })
        .collect();
    games.sort_by_key(|g| g.name.to_lowercase());
    games
}

fn parse_manifest(text: &str) -> Option<Manifest> {
    let m: Manifest = serde_json::from_str(text).ok()?;
    let is_game = m.categories.iter().any(|c| c == "games");
    (is_game && !m.incomplete && m.main_game.is_empty()).then_some(m)
}

/// The game whose identifier is `query`, or the only one whose name
/// contains it.
pub fn find(bottle: &Bottle, query: &str) -> Result<Game> {
    let games = installed(bottle);
    if let Some(g) = games.iter().find(|g| g.app_name == query) {
        return Ok(g.clone());
    }
    let q = query.to_lowercase();
    let matches: Vec<&Game> = games.iter().filter(|g| g.name.to_lowercase().contains(&q)).collect();
    match matches.as_slice() {
        [g] => Ok((*g).clone()),
        [] => bail!(tr!(
            "aucun jeu Epic installé ne correspond à « {query} »",
            "no installed Epic game matches “{query}”"
        )),
        _ => bail!(tr!(
            "plusieurs jeux Epic correspondent à « {query} » : {}",
            "several Epic games match “{query}”: {}",
            matches.iter().map(|g| g.name.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Address that asks the launcher to start the game, as its "Launch" button
/// does (sign-in tokens included); `silent`: without showing the launcher.
fn launch_uri(game: &Game) -> String {
    format!(
        "com.epicgames.launcher://apps/{}%3A{}%3A{}?action=launch&silent=true",
        game.namespace, game.item_id, game.app_name
    )
}

/// Key of a game in the bottle's launch dates (bottle.toml, `launched`).
pub fn launched_key(game: &Game) -> String {
    format!("epic:{}", game.app_name)
}

/// Launches a game through the launcher (which starts if needed); returns
/// when the launcher exits, or right away if it was already running.
pub fn play(bottle: &Bottle, game: &Game, quiet: bool) -> Result<RunResult> {
    let mut fresh = Bottle::load(&bottle.config.name)?;
    fresh.config.launched.insert(launched_key(game), chrono::Local::now().timestamp());
    fresh.save()?;
    let wine = bottle.wine()?;
    run_exe(&wine, bottle, &launcher_exe(bottle), &[launch_uri(game)], &dock_names(bottle), quiet)
}

/// Asks the game to close: its running programs are those from its folder.
/// The launcher stays open.
pub fn quit(bottle: &Bottle, game: &Game) -> Result<()> {
    let exes = if bottle.is_running() {
        Processes::list()?.exes_from(bottle, &game.dir)
    } else {
        vec![]
    };
    if exes.is_empty() {
        bail!(tr!("{} n'est pas lancé", "{} is not running", game.name));
    }
    for exe in exes {
        processes::close(bottle, &exe)?;
    }
    Ok(())
}

/// Names shown in the Dock (see runner::run_exe): "Epic Games Launcher" for
/// its folder, and each game's name for its folder.
pub fn dock_names(bottle: &Bottle) -> Vec<(String, String)> {
    let mut names = vec![];
    let mut add = |dir: &Path, name: String| {
        if let Some(windows) = bottle.windows_path(dir) {
            names.push((format!("{windows}\\"), name));
        }
    };
    add(&launcher_dir(bottle), "Epic Games Launcher".to_string());
    for game in installed(bottle) {
        add(&game.dir, game.name);
    }
    names
}

/// Installs the launcher in the bottle: the official installer in silent
/// mode, then a first start, during which it updates itself.
pub fn install(bottle: &Bottle, progress: &dyn Fn(&str)) -> Result<()> {
    let wine = bottle.wine()?;

    progress(&tr!("Téléchargement de l'Epic Games Launcher", "Downloading the Epic Games Launcher"));
    let msi = cache_dir()?.join("EpicInstaller.msi");
    if !msi.is_file() {
        download(INSTALLER_URL, &msi)?;
    }

    progress(&tr!("Installation de l'Epic Games Launcher", "Installing the Epic Games Launcher"));
    // msiexec would take `/Users/…` for an option: Windows path, through Z:.
    let windows = format!("Z:{}", msi.to_string_lossy().replace('/', "\\"));
    let res = run_in_bottle(&wine, bottle, "msiexec", &["/i".into(), windows, "/qn".into()], true)?;
    if !res.status.success() || !is_installed(bottle) {
        bail!(tr!(
            "l'installateur de l'Epic Games Launcher a échoué, voir {}",
            "the Epic Games Launcher installer failed, see {}",
            res.log_file.display()
        ));
    }

    progress(&tr!(
        "Premier démarrage : mise à jour de l'Epic Games Launcher (quelques minutes)",
        "First start: updating the Epic Games Launcher (a few minutes)"
    ));
    bootstrap(bottle)
}

/// First start: freshly installed, the launcher looks for its update,
/// downloads it, restarts to apply it, then quits; without this, the user's
/// first launch would seem to do nothing. Its log says when it is done: "up
/// to date" (nothing, or nothing more, to update: it is stopped), or the
/// bottle stops by itself after the update.
fn bootstrap(bottle: &Bottle) -> Result<()> {
    let since = SystemTime::now();
    let (wine, exe) = (bottle.wine()?, launcher_exe(bottle));
    let copy = Bottle::load(&bottle.config.name)?;
    let launcher = std::thread::spawn(move || run_exe(&wine, &copy, &exe, &["-silent".into()], &[], true));
    let deadline = Instant::now() + Duration::from_secs(15 * 60);
    // Wine takes a moment to start: the bottle is not running yet.
    std::thread::sleep(Duration::from_secs(5));
    loop {
        if launcher.is_finished() && !bottle.is_running() {
            break;
        }
        if up_to_date(bottle, since) || Instant::now() > deadline {
            bottle.kill()?;
            bottle.wait_stopped()?;
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    let _ = launcher.join();
    Ok(())
}

/// Has the launcher, started after `since`, found itself up to date? Each
/// start writes a new EpicGamesLauncher.log (the previous one becomes a
/// backup): an older file does not count.
fn up_to_date(bottle: &Bottle, since: SystemTime) -> bool {
    launcher_logs(bottle).iter().any(|log| {
        let fresh = fs::metadata(log).and_then(|m| m.modified()).is_ok_and(|t| t >= since);
        fresh && fs::read_to_string(log).is_ok_and(|text| says_up_to_date(&text))
    })
}

fn says_up_to_date(log: &str) -> bool {
    log.contains("LogSelfUpdateService: Launcher is up-to-date with the latest available version")
}

/// The launcher's current log, in every user profile.
fn launcher_logs(bottle: &Bottle) -> Vec<PathBuf> {
    let Ok(profiles) = fs::read_dir(bottle.prefix().join("drive_c/users")) else {
        return vec![];
    };
    profiles
        .flatten()
        .map(|p| p.path().join("AppData/Local/EpicGamesLauncher/Saved/Logs/EpicGamesLauncher.log"))
        .filter(|log| log.is_file())
        .collect()
}

/// The game's cover art: Epic's tall image (DieselGameBoxTall), downloaded
/// once into the bottle's icons/. Its address comes from the launcher's
/// store data (IndexedDB of its web pages), written when it shows the game.
pub fn cover(bottle: &Bottle, game: &Game) -> Option<PathBuf> {
    let path = bottle.root.join("icons").join(format!("epic-{}.jpg", game.app_name));
    if path.is_file() {
        return Some(path);
    }
    let url = store_files(bottle)
        .iter()
        .filter_map(|f| fs::read(f).ok())
        .find_map(|data| cover_url_in(&data, &game.item_id))?;
    download(&url, &path).ok()?;
    Some(path)
}

/// IndexedDB files of the launcher's store pages, in every user profile.
fn store_files(bottle: &Bottle) -> Vec<PathBuf> {
    let users = bottle.prefix().join("drive_c/users");
    let Ok(profiles) = fs::read_dir(users) else {
        return vec![];
    };
    let mut files = vec![];
    for profile in profiles.flatten() {
        let saved = profile.path().join("AppData/Local/EpicGamesLauncher/Saved");
        let Ok(caches) = fs::read_dir(saved) else { continue };
        for cache in caches.flatten().filter(|c| c.file_name().to_string_lossy().starts_with("webcache")) {
            let db = cache.path().join("IndexedDB/https_launcher.store.epicgames.com_0.indexeddb.leveldb");
            if let Ok(entries) = fs::read_dir(db) {
                files.extend(entries.flatten().map(|e| e.path()).filter(|p| {
                    p.extension().is_some_and(|ext| ext == "log" || ext == "ldb")
                }));
            }
        }
    }
    files
}

/// In the launcher's store data, the DieselGameBoxTall address closest to
/// the game's catalog identifier. The records are serialized objects: the
/// image list sits a few hundred bytes from the game's identifiers.
fn cover_url_in(data: &[u8], item_id: &str) -> Option<String> {
    const TAG: &[u8] = b"DieselGameBoxTall";
    const NEAR: usize = 2000;
    let id = item_id.as_bytes();
    if id.is_empty() {
        return None;
    }
    let mut best: Option<(usize, String)> = None;
    let mut from = 0;
    while let Some(pos) = find_bytes(&data[from..], TAG).map(|p| p + from) {
        from = pos + TAG.len();
        let Some(url) = url_after(&data[from..(from + 300).min(data.len())]) else { continue };
        let window = pos.saturating_sub(NEAR)..(pos + NEAR).min(data.len());
        let Some(distance) = find_all_bytes(&data[window.clone()], id)
            .map(|p| (window.start + p).abs_diff(pos))
            .min()
        else {
            continue;
        };
        if best.as_ref().is_none_or(|(d, _)| distance < *d) {
            best = Some((distance, url));
        }
    }
    best.map(|(_, url)| url)
}

/// The first https:// address in `bytes`, up to the first byte that cannot
/// be part of it.
fn url_after(bytes: &[u8]) -> Option<String> {
    let start = find_bytes(bytes, b"https://")?;
    let len = bytes[start..]
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&b))
        .count();
    let url = std::str::from_utf8(&bytes[start..start + len]).ok()?;
    (url.len() > "https://".len()).then(|| url.to_string())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_all_bytes<'a>(haystack: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    haystack.windows(needle.len()).enumerate().filter(move |(_, w)| *w == needle).map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    // From a real manifest (End of Abyss Demo), trimmed.
    const MANIFEST: &str = r#"{
        "FormatVersion": 0,
        "bIsIncompleteInstall": false,
        "LaunchExecutable": "EndOfAbyss/Binaries/Win64/EndOfAbyss.exe",
        "AppCategories": ["games", "applications"],
        "DisplayName": "End of Abyss Demo",
        "InstallLocation": "C:\\Program Files\\Epic Games\\EndofAbyss",
        "CatalogNamespace": "68eb3279026c4aa2ab6ec1395d7b7b77",
        "CatalogItemId": "6c97ca7277754e7b9e86975f10e29c31",
        "AppName": "6ad6da199d0c44c49a57d36d8b990bf8",
        "MainGameAppName": ""
    }"#;

    #[test]
    fn reads_game_manifests_only() {
        let m = parse_manifest(MANIFEST).unwrap();
        assert_eq!(m.display_name, "End of Abyss Demo");
        assert_eq!(m.install_location, r"C:\Program Files\Epic Games\EndofAbyss");
        let dlc = MANIFEST.replace(r#""MainGameAppName": """#, r#""MainGameAppName": "base""#);
        assert!(parse_manifest(&dlc).is_none(), "DLC");
        let partial = MANIFEST.replace(r#""bIsIncompleteInstall": false"#, r#""bIsIncompleteInstall": true"#);
        assert!(parse_manifest(&partial).is_none(), "unfinished installation");
        let tool = MANIFEST.replace(r#"["games", "applications"]"#, r#"["applications"]"#);
        assert!(parse_manifest(&tool).is_none(), "not a game");
        assert!(parse_manifest("not json").is_none());
    }

    #[test]
    fn reads_the_update_state_in_the_log() {
        let updating = "[2026.10.18-09.57.13:061][  2]LogSelfUpdateService: Launcher is out of date, continuing with install.";
        let current = "[2026.10.18-10.01.41:802][  1]LogSelfUpdateService: Launcher is up-to-date with the latest available version.";
        assert!(!says_up_to_date(updating));
        assert!(says_up_to_date(&format!("{updating}\n{current}\n")));
    }

    #[test]
    fn builds_the_launch_address() {
        let game = Game {
            app_name: "app".into(),
            name: "Game".into(),
            namespace: "ns".into(),
            item_id: "item".into(),
            dir: PathBuf::from("/g"),
        };
        assert_eq!(launch_uri(&game), "com.epicgames.launcher://apps/ns%3Aitem%3Aapp?action=launch&silent=true");
        assert_eq!(launched_key(&game), "epic:app");
    }

    #[test]
    fn finds_the_cover_next_to_the_game() {
        // Shaped like the launcher's IndexedDB records: binary bytes around
        // the strings, other games' images nearby.
        let mut data = b"\x01\x02other\"id\"\x20aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec();
        data.extend_from_slice(b"\"type\"\x11DieselGameBoxTall\"url\"\x5bhttps://cdn1.epicgames.com/other-tall.jpg{@");
        data.extend(std::iter::repeat_n(0u8, 3000));
        data.extend_from_slice(b"\"id\"\x206c97ca7277754e7b9e86975f10e29c31\"title\"\x11End of Abyss");
        data.extend(std::iter::repeat_n(7u8, 200));
        data.extend_from_slice(b"\"type\"\x11DieselGameBoxTall\"url\"\x5dhttps://cdn1.epicgames.com/spt-assets/c94/end-of-abyss-121z2.jpg{@\"");
        assert_eq!(
            cover_url_in(&data, "6c97ca7277754e7b9e86975f10e29c31").as_deref(),
            Some("https://cdn1.epicgames.com/spt-assets/c94/end-of-abyss-121z2.jpg")
        );
        assert_eq!(cover_url_in(&data, "absent"), None);
        assert_eq!(cover_url_in(&data, ""), None);
    }
}
