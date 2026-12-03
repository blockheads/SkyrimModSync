//! Updating sms itself: the newest GitHub release, checked at every start; with the person's
//! yes, its binary for this system (checked against SHA256SUMS) replaces the running one.
use crate::{Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const REPO: &str = "blockheads/SkyrimModSync";
/// The release asset for this system: an AppImage updates to the AppImage.
pub fn asset_name() -> &'static str {
    asset_for(cfg!(windows), appimage().is_some())
}

fn asset_for(windows: bool, appimage: bool) -> &'static str {
    match (windows, appimage) {
        (true, _) => "sms-windows-x86_64.exe",
        (false, true) => "sms-linux-x86_64.AppImage",
        (false, false) => "sms-linux-x86_64",
    }
}

/// The AppImage this program runs from, as its runtime says (`$APPIMAGE`, mounted at `$APPDIR`).
fn appimage() -> Option<PathBuf> {
    let dir = std::env::var_os("APPDIR")?;
    let dir = std::fs::canonicalize(&dir).map_or(dir, |d| d.into_os_string());
    appimage_from(
        std::env::var_os("APPIMAGE"),
        Some(dir),
        &std::env::current_exe().ok()?,
    )
}

/// Only when this program sits in the mount: programs started from another AppImage (a terminal)
/// inherit its variables.
fn appimage_from(
    image: Option<std::ffi::OsString>,
    dir: Option<std::ffi::OsString>,
    exe: &Path,
) -> Option<PathBuf> {
    let (image, dir) = (PathBuf::from(image?), PathBuf::from(dir?));
    (image.is_absolute() && dir.is_absolute() && exe.starts_with(&dir)).then_some(image)
}

/// Whether the AppImage was started with `--appimage-extract-and-run` (no FUSE): its runtime
/// unpacks it to `appimage_extracted_<hash>` and passes the mode on to nothing.
fn extracted(appdir: &Path) -> bool {
    appdir
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("appimage_extracted_"))
}

/// The command that starts the program again after an update, the same way it was started.
pub fn relaunch() -> std::io::Result<std::process::Command> {
    let mut command = std::process::Command::new(program()?);
    let appdir = std::env::var_os("APPDIR").map(PathBuf::from);
    if appimage().is_some() && appdir.is_some_and(|d| extracted(&d)) {
        command.env("APPIMAGE_EXTRACT_AND_RUN", "1");
    }
    Ok(command)
}

/// The file the person started: the AppImage itself (the running binary sits in its read-only
/// mount), else this program. Updates replace it; its folder is where sms looks for the game.
pub fn program() -> std::io::Result<PathBuf> {
    match appimage() {
        Some(p) => Ok(p),
        None => std::env::current_exe(),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub binary: String,
    pub sums: String,
}

/// x.y.z compared as numbers; true when `latest` is above `current`.
pub fn newer(latest: &str, current: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        v.trim_start_matches('v')
            .split(['.', '-'])
            .take(3)
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    parts(latest) > parts(current)
}

fn client() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .user_agent(concat!("SkyrimModSync/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// The newest release, when it is newer than this program and has a binary for this system.
pub fn check(api: &str) -> Result<Option<Release>> {
    let v: Value = client()?
        .get(format!("{api}/repos/{REPO}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(5))
        .send()?
        .error_for_status()?
        .json()?;
    let version = v["tag_name"]
        .as_str()
        .unwrap_or_default()
        .trim_start_matches('v')
        .to_owned();
    if !newer(&version, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let url = |name: &str| {
        v["assets"].as_array().into_iter().flatten().find_map(|a| {
            (a["name"] == name).then(|| {
                a["browser_download_url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
        })
    };
    Ok(match (url(asset_name()), url("SHA256SUMS")) {
        (Some(binary), Some(sums)) => Some(Release {
            version,
            binary,
            sums,
        }),
        _ => None,
    })
}

/// Whether to look for a newer release at start (`SMS_NO_UPDATE` turns it off).
pub fn enabled() -> bool {
    std::env::var_os("SMS_NO_UPDATE").is_none()
}

/// `binary` when SHA256SUMS lists it under `name` with its hash.
pub fn verify(binary: &[u8], sums: &str, name: &str) -> Result<()> {
    let want = sums
        .lines()
        .find_map(|l| {
            let (hash, file) = l.split_once(char::is_whitespace)?;
            (file.trim().trim_start_matches('*') == name).then(|| hash.to_lowercase())
        })
        .ok_or_else(|| Error::new("update_failed", format!("SHA256SUMS has no {name}.")))?;
    let got = Sha256::digest(binary)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if got != want {
        return Err(Error::new(
            "update_failed",
            "The download does not match SHA256SUMS.",
        ));
    }
    Ok(())
}

/// How an update got in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Replaced {
    /// The new program is in place.
    Now,
    /// Windows refused to move the running program (os error 50 on some drives): a helper puts the
    /// new one in place once this program has closed.
    AfterExit,
}

/// Puts `binary` where `exe` is. Windows cannot overwrite a running program, but can usually rename
/// it: the old one becomes `<exe>.old`, removed on the next start. Where it cannot, the swap waits
/// for this program to close (`relaunch` starts the new one then).
pub fn replace(exe: &Path, binary: &[u8], relaunch: bool) -> Result<Replaced> {
    let dir = exe
        .parent()
        .ok_or_else(|| Error::new("update_failed", "No folder for sms."))?;
    let fresh = dir.join(format!(".sms-update-{}", std::process::id()));
    std::fs::write(&fresh, binary).map_err(|e| {
        Error::new(
            "update_failed",
            format!(
                "Can't write in {} ({e}): update by hand from the releases page.",
                dir.display()
            ),
        )
    })?;
    #[cfg(unix)]
    std::fs::set_permissions(&fresh, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let step = |what: &str, e: std::io::Error| {
        let _ = std::fs::remove_file(&fresh);
        Error::new(
            "update_failed",
            format!("Can't {what} ({e}): update by hand from the releases page."),
        )
    };
    if cfg!(windows) {
        let old = old_path(exe);
        let _ = std::fs::remove_file(&old);
        let swapped = move_file(exe, &old).and_then(|()| {
            move_file(&fresh, exe).inspect_err(|_| {
                let _ = move_file(&old, exe);
            })
        });
        if let Err(e) = swapped {
            return match after_exit(&fresh, exe, relaunch) {
                Ok(()) => Ok(Replaced::AfterExit),
                Err(_) => Err(step("replace the running sms", e)),
            };
        }
    } else {
        move_file(&fresh, exe).map_err(|e| step("put the new sms in place", e))?;
    }
    let _ = relaunch;
    Ok(Replaced::Now)
}

/// The helper script that swaps `fresh` in for `exe` once nothing holds `exe` open: it retries for
/// a minute, then starts the new program if asked, and deletes itself.
pub fn swap_script(fresh: &Path, exe: &Path, relaunch: bool) -> String {
    let start = if relaunch {
        format!("start \"\" \"{}\"\r\n", exe.display())
    } else {
        String::new()
    };
    format!(
        "@echo off\r\nset tries=0\r\n:again\r\nmove /y \"{fresh}\" \"{exe}\" >nul 2>&1\r\nif not exist \"{fresh}\" goto done\r\nset /a tries+=1\r\nif %tries% geq 60 goto end\r\nping -n 2 127.0.0.1 >nul\r\ngoto again\r\n:done\r\n{start}:end\r\ndel \"%~f0\"\r\n",
        fresh = fresh.display(),
        exe = exe.display(),
    )
}

/// Starts the helper script, hidden; it outlives this program.
fn after_exit(fresh: &Path, exe: &Path, relaunch: bool) -> std::io::Result<()> {
    let script = fresh.with_extension("cmd");
    std::fs::write(&script, swap_script(fresh, exe, relaunch))?;
    let mut command = std::process::Command::new("cmd");
    command
        .arg("/c")
        .arg(&script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn().map(|_| ())
}

/// A rename that replaces `to`. On Windows, MoveFileExW: std's rename can fail with
/// ERROR_NOT_SUPPORTED (os error 50) on some file systems.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};
        let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
        let (f, t) = (wide(from), wide(to));
        // SAFETY: both are NUL-terminated wide strings that outlive the call.
        if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), MOVEFILE_REPLACE_EXISTING) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    std::fs::rename(from, to)
}

fn old_path(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(".old");
    PathBuf::from(name)
}

/// Downloads `release`, checks it and replaces this program (see `replace`).
pub fn install(release: &Release, relaunch: bool) -> Result<Replaced> {
    crate::say(
        "updating",
        &format!("Downloading sms {}...", release.version),
        serde_json::json!({"version": release.version}),
    );
    let c = client()?;
    let binary = c.get(&release.binary).send()?.error_for_status()?.bytes()?;
    let sums = c.get(&release.sums).send()?.error_for_status()?.text()?;
    verify(&binary, &sums, asset_name())?;
    let replaced = replace(&program()?, &binary, relaunch)?;
    let text = match replaced {
        Replaced::Now => format!("Updated to sms {}.", release.version),
        Replaced::AfterExit => format!(
            "sms {} goes in as soon as this one closes.",
            release.version
        ),
    };
    crate::say(
        "updated",
        &text,
        serde_json::json!({"version": release.version, "after_exit": replaced == Replaced::AfterExit}),
    );
    Ok(replaced)
}

/// Runs `again` (the updated sms, from `relaunch` taken before the update) with this command line
/// and waits; its exit code. Never goes on in this process: the old code would misread what newer
/// versions wrote. A start that fails asks the person to start sms again.
pub fn run_again(again: std::io::Result<std::process::Command>) -> i32 {
    let status = again.and_then(|mut c| {
        c.args(std::env::args_os().skip(1))
            .env("SMS_NO_UPDATE", "1")
            .status()
    });
    match status {
        Ok(s) => s.code().unwrap_or(2),
        Err(e) => {
            eprintln!("error: sms is updated but did not start again ({e}): start it again.");
            2
        }
    }
}

/// The previous binary left by an update on Windows.
pub fn tidy() {
    if let Ok(exe) = program() {
        let _ = std::fs::remove_file(old_path(&exe));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_updated_sms_that_does_not_start_ends_this_run() {
        let dir = tempfile::tempdir().unwrap();
        let gone = std::process::Command::new(dir.path().join("gone"));
        assert_eq!(run_again(Ok(gone)), 2);
        assert_eq!(run_again(Err(std::io::Error::other("no path"))), 2);
    }
    #[test]
    fn versions_compare_as_numbers() {
        assert!(newer("0.10.0", "0.9.1"));
        assert!(newer("v1.0.0", "0.99.0"));
        assert!(!newer("0.9.0", "0.9.0"));
        assert!(!newer("0.8.9", "0.9.0"));
    }
    #[test]
    fn each_system_updates_from_its_own_asset() {
        assert_eq!(asset_for(false, true), "sms-linux-x86_64.AppImage");
        assert_eq!(asset_for(false, false), "sms-linux-x86_64");
        assert_eq!(asset_for(true, false), "sms-windows-x86_64.exe");
    }
    #[test]
    fn an_appimage_run_without_fuse_starts_again_without_fuse() {
        let tmp = Path::new("/tmp");
        assert!(extracted(&tmp.join("appimage_extracted_c8de469e")));
        assert!(!extracted(&tmp.join(".mount_sms.AppIFBDEIe")));
    }
    #[cfg(unix)]
    #[test]
    fn an_appimage_updates_itself_from_the_appimage_asset() {
        let mount = || Some("/tmp/.mount_sms1".into());
        let inside = Path::new("/tmp/.mount_sms1/usr/bin/sms");
        assert_eq!(
            appimage_from(Some("/home/a/Apps/sms.AppImage".into()), mount(), inside),
            Some(PathBuf::from("/home/a/Apps/sms.AppImage"))
        );
        // A terminal that is itself an AppImage passes its variables on to a plain sms run in it.
        assert_eq!(
            appimage_from(
                Some("/opt/Ghostty.AppImage".into()),
                Some("/tmp/.mount_Ghost1".into()),
                Path::new("/home/a/bin/sms")
            ),
            None
        );
        assert_eq!(appimage_from(Some("".into()), mount(), inside), None);
        assert_eq!(
            appimage_from(Some("sms.AppImage".into()), mount(), inside),
            None
        );
        assert_eq!(appimage_from(None, mount(), inside), None);
        assert_eq!(
            appimage_from(Some("/a/sms.AppImage".into()), None, inside),
            None
        );
        // Replaced as any program: the running copy keeps its mount, the file is the new one.
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("sms-linux-x86_64.AppImage");
        std::fs::write(&image, b"old image").unwrap();
        assert_eq!(replace(&image, b"new image", true).unwrap(), Replaced::Now);
        assert_eq!(std::fs::read(&image).unwrap(), b"new image");
    }
    #[test]
    fn a_checked_binary_replaces_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("sms");
        std::fs::write(&exe, b"old").unwrap();
        let new = b"new build";
        let hash: String = Sha256::digest(new)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let sums = format!("{hash}  {}\n{}  other\n", asset_name(), "0".repeat(64));
        verify(new, &sums, asset_name()).unwrap();
        assert_eq!(
            verify(b"tampered", &sums, asset_name()).unwrap_err().code,
            "update_failed"
        );
        assert_eq!(replace(&exe, new, false).unwrap(), Replaced::Now);
        assert_eq!(std::fs::read(&exe).unwrap(), new);
    }
    #[test]
    fn the_swap_script_moves_the_new_program_in_and_starts_it_if_asked() {
        let (fresh, exe) = (
            Path::new(r"C:\Games\Skyrim\.sms-update-7"),
            Path::new(r"C:\Games\Skyrim\sms.exe"),
        );
        let script = swap_script(fresh, exe, true);
        assert!(
            script.contains(r#"move /y "C:\Games\Skyrim\.sms-update-7" "C:\Games\Skyrim\sms.exe""#)
        );
        assert!(script.contains(r#"start "" "C:\Games\Skyrim\sms.exe""#));
        assert!(!swap_script(fresh, exe, false).contains("start "));
    }
}
