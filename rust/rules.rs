//! What a pack may carry: licensed files are matched (BSAs and Creation Club plugins are sent by the host
//! when a friend's differ); logs, saves and executables never travel.
use crate::{
    files::{self, fold},
    Error, Result,
};
use std::path::Path;

/// The INIs under Documents/My Games/Skyrim Special Edition the pack carries (shared sections).
pub const DOCUMENTS: [&str; 3] = ["Skyrim.ini", "SkyrimPrefs.ini", "SkyrimCustom.ini"];
/// Licensed game content: the friend's own copy must match (except what `host_sends`).
pub fn protected(path: &str) -> bool {
    let name = fold(path);
    [
        "skyrimse.exe",
        "steam_api64.dll",
        "bink2w64.dll",
        "skyrim.ccc",
    ]
    .contains(&name.as_str())
        || ["skyrim", "update", "dawnguard", "hearthfires", "dragonborn"]
            .iter()
            .any(|n| {
                name == format!("data/{n}.esm")
                    || name == format!("data/{n}.bsa")
                    || name.starts_with(&format!("data/{n} - ")) && name.ends_with(".bsa")
            })
        || name.starts_with("data/cc")
            && (name.ends_with(".esm") || name.ends_with(".esl") || name.ends_with(".bsa"))
        || name == "data/_resourcepack.esl"
        || name == "data/_resourcepack.bsa"
}

/// Licensed files the host sends when a friend's is missing or another version: the game's plugins,
/// BSAs and executable (a pack made on a downgraded game needs that game version everywhere), the
/// Creation Club / Anniversary plugins and Skyrim.ccc, which names the cc plugins the game loads.
/// Steam's and Bink's DLLs never travel.
pub fn host_sends(path: &str) -> bool {
    protected(path) && !["steam_api64.dll", "bink2w64.dll"].contains(&fold(path).as_str())
}

/// Which kind of licensed game file, for the check's tree.
pub fn game_group(path: &str) -> &'static str {
    let n = fold(path);
    if n.starts_with("data/cc") || n.starts_with("data/_resourcepack") || n == "skyrim.ccc" {
        "Creation Club"
    } else if ["textures", "meshes", "sounds"]
        .iter()
        .any(|k| n.starts_with(&format!("data/skyrim - {k}")))
    {
        "Textures, meshes and sounds BSAs"
    } else if n.ends_with(".bsa") {
        "Other game BSAs"
    } else if n.ends_with(".esm") {
        "Game plugins"
    } else {
        "Game executable"
    }
}

/// A path against a pattern the player gave (case ignored, `*` any run of characters).
pub fn matches(pattern: &str, path: &str) -> bool {
    let (p, n) = (fold(pattern), fold(path));
    let mut parts = p.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = n.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Game executables and the launcher slot: no pack source may name one (except SkyrimSE.exe as base).
/// Covers saved copies such as SkyrimSE_1.6.1170.exe.
pub fn executable(path: &str) -> bool {
    let n = fold(path);
    !n.contains('/') && n.starts_with("skyrimse") && n.contains(".exe")
}

/// Skyrim Runtime Swapper's own files (it downgrades the game while it runs). A pack carries the
/// downgraded game files instead (`host_sends`), so the swapper stays out and Steam starts SKSE as usual.
/// Its version.dll is a common name: the converter leaves it out only beside these.
pub fn runtime_swapper(path: &str) -> bool {
    let n = fold(path);
    n == "skyrimruntimeswapper.exe"
        || n == "skyrimruntimeswapper.native"
        || n == "proton-experimental-instructions.txt"
        || n.starts_with("runtimeswap/")
}

/// What a game folder itself may contribute: the licensed files (matched, never sent) and SKSE's own
/// root files. Anything else there may be Bethesda's or private; it must be an MO2 mod to be shared.
pub fn from_game_folder(path: &str) -> bool {
    let n = fold(path);
    protected(path)
        || !n.contains('/')
            && n.starts_with("skse64_")
            && (n.ends_with(".dll") || n.ends_with(".exe"))
}

/// Data/ files that ship with the game or are its output: load leaves them where they are, and the
/// pack never names them. The voice BSA is the player's language (every other game BSA holds all of them).
pub fn stays(path: &str) -> bool {
    let n = fold(path);
    n == "data/marketplacetextures.bsa"
        || n.starts_with("data/skyrim - voices_") && n.ends_with(".bsa")
        || n.starts_with("data/video/")
        || n.starts_with("data/skse/plugins/logs/")
}

/// Lines of a small text file, without comments, blanks or a BOM.
pub fn lines(path: Option<&Path>) -> Result<Vec<String>> {
    let Some(path) = path else { return Ok(vec![]) };
    let bytes = std::fs::read(path)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| Error::new("invalid_configuration", "Configuration must use UTF-8."))?
        .trim_start_matches('\u{feff}');
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with(['#', ';']))
        .map(str::to_owned)
        .collect())
}

pub fn plugin_name(name: &str) -> Result<()> {
    files::relative(name)?;
    if name.contains('/')
        || !["esm", "esp", "esl"]
            .contains(&fold(name.rsplit('.').next().unwrap_or_default()).as_str())
    {
        return Err(Error::new(
            "invalid_configuration",
            format!("Invalid plugin filename: {name}"),
        ));
    }
    Ok(())
}

/// Paths (relative to the game folder) a pack never carries: saves, logs, our own state.
pub fn ignored(name: &str) -> bool {
    let n = fold(name);
    n == "data/skse/plugins/openanimationreplacer_imgui.ini"
        || n.starts_with("saves/")
        || n.starts_with(".skyrim-mod-sync/")
        || (n.starts_with("logs/") && (n.ends_with(".log") || n.ends_with(".dmp")))
        || n.starts_with("data/skse/plugins/logs/")
        || n.starts_with("data/logs/")
        || n.ends_with(".log")
        || n.ends_with(".dmp")
        || n.ends_with(".pdb")
        || n.ends_with(".ess")
        || n.ends_with(".skse")
        || n.ends_with(".mohidden")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_names_the_licensed_files_only() {
        assert!(protected("Data/Skyrim.esm"));
        assert!(protected("data/Skyrim - Textures0.bsa"));
        assert!(protected("Data/ccBGSSSE001-Fish.esm"));
        assert!(protected("SkyrimSE.exe"));
        assert!(!protected("Data/SkyrimCoopStart.esp"));
        assert!(!protected("skse64_loader.exe"));
    }
    #[test]
    fn patterns_match_paths_case_ignored() {
        assert!(matches(
            "Data/Skyrim - Textures*.bsa",
            "data/skyrim - textures8.BSA"
        ));
        assert!(matches("data/skyrim.esm", "Data/Skyrim.esm"));
        assert!(matches("*", "SkyrimSE.exe"));
        assert!(matches("Data/*Meshes*", "Data/Skyrim - Meshes1.bsa"));
        assert!(!matches(
            "Data/Skyrim - Textures*.bsa",
            "Data/Skyrim - Interface.bsa"
        ));
        assert!(!matches("Data/Skyrim.esm", "Data/Skyrim.esm.bak"));
        assert_eq!(
            game_group("Data/Skyrim - Sounds.bsa"),
            "Textures, meshes and sounds BSAs"
        );
        assert_eq!(game_group("Data/Skyrim - Interface.bsa"), "Other game BSAs");
        assert_eq!(game_group("Data/ccBGSSSE001-Fish.bsa"), "Creation Club");
        assert_eq!(game_group("Data/Update.esm"), "Game plugins");
        assert_eq!(game_group("SkyrimSE.exe"), "Game executable");
    }
    #[test]
    fn the_voice_bsa_stays_the_players_own() {
        assert!(stays("Data/Skyrim - Voices_en0.bsa") && stays("data/skyrim - voices_de0.BSA"));
        assert!(!stays("Data/Skyrim - Interface.bsa"));
    }
    #[test]
    fn the_host_sends_licensed_game_files_but_not_steams_dlls() {
        for p in [
            "Data/Skyrim - Textures0.bsa",
            "data/ccBGSSSE001-Fish.BSA",
            "Data/ccBGSSSE001-Fish.esm",
            "Data/ccQDRSSE001-SurvivalMode.esl",
            "Data/_ResourcePack.esl",
            "skyrim.CCC",
            "Data/Skyrim.esm",
            "Data/Update.esm",
            "SkyrimSE.exe",
        ] {
            assert!(host_sends(p), "{p}");
        }
        for p in [
            "steam_api64.dll",
            "bink2w64.dll",
            "SkyrimSELauncher.exe",
            "Data/SomeMod.bsa",
            "Data/ccMine.esp",
        ] {
            assert!(!host_sends(p), "{p}");
        }
    }
    #[test]
    fn ignored_skips_saves_logs_and_our_state() {
        assert!(ignored("Data/SKSE/Plugins/BugFixesSSE.log"));
        assert!(ignored("Saves/a.ess"));
        assert!(ignored(".skyrim-mod-sync/journal"));
        assert!(!ignored("Data/SKSE/Plugins/BugFixesSSE.dll"));
        assert!(ignored("Data/SKSE/Plugins/logs/tp_client.1.log"));
        assert!(ignored("Data/SKSE/Plugins/logs/tp_client.log.1"));
    }
    #[test]
    fn the_runtime_swappers_own_files() {
        for p in [
            "SKYRIMRUNTIMESWAPPER.EXE",
            "SkyrimRuntimeSwapper.Native",
            "RuntimeSwap/patches/forward/a.hdiff",
        ] {
            assert!(runtime_swapper(p), "{p}");
        }
        for p in [
            "version.dll",
            "skse64_loader.exe",
            "Data/SkyrimRuntimeSwapper.exe",
        ] {
            assert!(!runtime_swapper(p), "{p}");
        }
    }
    #[test]
    fn a_game_folder_gives_only_licensed_matches_and_skse() {
        assert!(from_game_folder("skse64_1_7_104.dll") && from_game_folder("skse64_loader.exe"));
        assert!(from_game_folder("Data/Skyrim.esm"));
        for p in [
            "SkyrimSE_1.7.104.exe",
            "SkyrimSELauncher.exe",
            "Data/Video/BGS_Logo.bik",
            "Data/Mine.esp",
            "notes.txt",
        ] {
            assert!(!from_game_folder(p), "{p}");
        }
        assert!(executable("SkyrimSE_1.7.104.exe") && executable("SkyrimSELauncher.exe"));
    }
}
