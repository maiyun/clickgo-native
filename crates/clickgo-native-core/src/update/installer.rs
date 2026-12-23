use std::path::{Path, PathBuf};

/// Atomically replace a running Linux `.AppImage` file in place with a freshly verified update,
/// avoiding AppImageLauncher creating duplicate desktop entries from a temporary downloads path.
pub fn try_replace_appimage(downloaded: &Path, target_appimage: &Path) -> Result<(), std::io::Error> {
    if !target_appimage.is_absolute() || !target_appimage.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target AppImage path must be an existing absolute file",
        ));
    }
    let parent = target_appimage.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target AppImage has no parent directory")
    })?;
    let file_name = target_appimage
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("app.AppImage");
    let temp_sibling = parent.join(format!(".{file_name}.update.{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::copy(downloaded, &temp_sibling)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = std::fs::set_permissions(&temp_sibling, std::fs::Permissions::from_mode(0o755)) {
            let _ = std::fs::remove_file(&temp_sibling);
            return Err(err);
        }
    }
    if let Err(err) = std::fs::rename(&temp_sibling, target_appimage) {
        let _ = std::fs::remove_file(&temp_sibling);
        return Err(err);
    }
    Ok(())
}

/// Normalize a Linux `current_exe()` path captured before a package upgrade, stripping any
/// `" (deleted)"` suffix that `/proc/self/exe` may expose if the binary was already replaced.
pub fn normalize_linux_exe_path(exe: &Path) -> Option<PathBuf> {
    let raw = exe.to_string_lossy();
    let trimmed = raw.strip_suffix(" (deleted)").unwrap_or(&raw);
    let path = PathBuf::from(trimmed);
    if path.is_absolute() { Some(path) } else { None }
}

/// Outcome of attempting a silent elevated `.deb` installation on Linux via `pkexec dpkg -i`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebInstallOutcome {
    /// Package was installed successfully; caller should relaunch and quit.
    Installed,
    /// User cancelled elevation or `dpkg` returned a non-zero exit status; keep app open.
    Failed,
    /// System lacks `pkexec` or `dpkg`; caller should fall back to `open_path`.
    NotSupported,
}

#[cfg(target_os = "linux")]
fn has_executable(name: &str) -> bool {
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return candidate.is_file();
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
    })
}

/// Install a verified Linux `.deb` package via `pkexec dpkg -i -- <deb>` so the user only sees
/// the native Polkit password prompt instead of GNOME Software, with no network apt/flathub delay.
#[cfg(target_os = "linux")]
pub fn try_install_deb_via_pkexec(deb_path: &Path) -> DebInstallOutcome {
    let is_deb = deb_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("deb"));
    if !is_deb || !deb_path.is_file() || !has_executable("pkexec") || !has_executable("dpkg") {
        return DebInstallOutcome::NotSupported;
    }
    match std::process::Command::new("pkexec")
        .args(["dpkg", "-i", "--"])
        .arg(deb_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => DebInstallOutcome::Installed,
        Ok(_) => DebInstallOutcome::Failed,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => DebInstallOutcome::NotSupported,
        Err(_) => DebInstallOutcome::Failed,
    }
}

/// Detect the enclosing macOS `.app` bundle path when running from an installed
/// `<App>.app/Contents/MacOS/<binary>`, rejecting read-only `/Volumes/` mounts and
/// Gatekeeper `AppTranslocation` paths where in-place replacement is impossible.
pub fn detect_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle = contents_dir.parent()?;
    if !bundle.is_absolute()
        || !bundle
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
    {
        return None;
    }
    let bundle_str = bundle.to_string_lossy();
    if bundle.starts_with("/Volumes/") || bundle_str.contains("/AppTranslocation/") {
        return None;
    }
    Some(bundle.to_path_buf())
}

/// Locate a single valid `.app` bundle (containing `Contents/Info.plist`) directly inside `dir`.
pub fn find_app_bundle_in_dir(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            && path.join("Contents").join("Info.plist").is_file()
        {
            return Some(path);
        }
    }
    None
}

/// Atomically swap `staged_dir` (already located on the same filesystem as `target_dir`) into
/// `target_dir` using a sibling backup directory, rolling back automatically on error.
pub fn replace_directory_atomically(staged_dir: &Path, target_dir: &Path) -> Result<(), std::io::Error> {
    if !staged_dir.is_dir() || !target_dir.is_absolute() || !target_dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "staged and target paths must be existing directories",
        ));
    }
    let parent = target_dir.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target directory has no parent")
    })?;
    let name = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("app.app");
    let backup = parent.join(format!(".{name}.backup.{}", uuid::Uuid::new_v4().simple()));
    std::fs::rename(target_dir, &backup)?;
    if let Err(err) = std::fs::rename(staged_dir, target_dir) {
        let _ = std::fs::rename(&backup, target_dir);
        return Err(err);
    }
    let _ = std::fs::remove_dir_all(&backup);
    Ok(())
}

/// POSIX single-quote escaping for safely embedding literal paths in elevated shell commands.
pub fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Escape a string for embedding inside an AppleScript double-quoted string literal.
pub fn escape_applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Outcome of attempting an automatic in-place macOS `.app` replacement from `.dmg` or `.zip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacInstallOutcome {
    /// Target `.app` bundle was replaced successfully; caller should relaunch it and quit.
    Installed(PathBuf),
    /// Extraction, elevation, or replacement failed (or user cancelled password prompt).
    Failed,
    /// Archive format or running environment is not eligible for in-place replacement.
    NotSupported,
}

#[cfg(target_os = "macos")]
fn run_silent(program: &str, args: &[&std::ffi::OsStr]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Extract a verified macOS `.dmg` or `.zip` update and replace `target_app` in place without
/// opening a Finder window. Uses atomic user-level swap when `target_app`'s parent is writable,
/// falling back to a single native macOS admin authorization prompt when needed.
#[cfg(target_os = "macos")]
pub fn try_install_macos_bundle(archive: &Path, target_app: &Path) -> MacInstallOutcome {
    use std::ffi::OsStr;

    let ext = match archive.extension().and_then(|e| e.to_str()) {
        Some(e) if e.eq_ignore_ascii_case("dmg") => "dmg",
        Some(e) if e.eq_ignore_ascii_case("zip") => "zip",
        _ => return MacInstallOutcome::NotSupported,
    };
    if !archive.is_file() || !target_app.is_absolute() || !target_app.is_dir() {
        return MacInstallOutcome::NotSupported;
    }
    let Some(target_parent) = target_app.parent() else {
        return MacInstallOutcome::NotSupported;
    };
    let stage_root = archive
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join(format!("mac-stage-{}", uuid::Uuid::new_v4().simple()));
    if std::fs::create_dir_all(&stage_root).is_err() {
        return MacInstallOutcome::Failed;
    }
    let staged_app = stage_root.join("App.app");

    let extracted_ok = if ext == "dmg" {
        let mount_dir = stage_root.join("mnt");
        if std::fs::create_dir_all(&mount_dir).is_err() {
            let _ = std::fs::remove_dir_all(&stage_root);
            return MacInstallOutcome::Failed;
        }
        let attached = run_silent(
            "hdiutil",
            &[
                OsStr::new("attach"),
                OsStr::new("-nobrowse"),
                OsStr::new("-readonly"),
                OsStr::new("-noautoopen"),
                OsStr::new("-mountpoint"),
                mount_dir.as_os_str(),
                archive.as_os_str(),
            ],
        );
        let copied = attached
            && find_app_bundle_in_dir(&mount_dir)
                .is_some_and(|src| run_silent("ditto", &[src.as_os_str(), staged_app.as_os_str()]));
        if attached {
            let _ = run_silent(
                "hdiutil",
                &[OsStr::new("detach"), OsStr::new("-force"), mount_dir.as_os_str()],
            );
        }
        copied
    } else {
        let extract_dir = stage_root.join("unzip");
        if std::fs::create_dir_all(&extract_dir).is_err() {
            let _ = std::fs::remove_dir_all(&stage_root);
            return MacInstallOutcome::Failed;
        }
        let unzipped = run_silent(
            "ditto",
            &[
                OsStr::new("-x"),
                OsStr::new("-k"),
                archive.as_os_str(),
                extract_dir.as_os_str(),
            ],
        );
        unzipped
            && find_app_bundle_in_dir(&extract_dir)
                .is_some_and(|src| std::fs::rename(&src, &staged_app).is_ok())
    };

    if !extracted_ok || !staged_app.join("Contents").join("Info.plist").is_file() {
        let _ = std::fs::remove_dir_all(&stage_root);
        return MacInstallOutcome::Failed;
    }

    // Best-effort removal of quarantine attribute so Gatekeeper doesn't block self-update.
    let _ = run_silent(
        "xattr",
        &[
            OsStr::new("-dr"),
            OsStr::new("com.apple.quarantine"),
            staged_app.as_os_str(),
        ],
    );

    let bundle_name = target_app
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("App.app");
    let sibling_new = target_parent.join(format!(".{bundle_name}.new.{}", uuid::Uuid::new_v4().simple()));

    // First try unprivileged copy + atomic swap in target_parent (works for ~/Applications and admin users).
    if run_silent("ditto", &[staged_app.as_os_str(), sibling_new.as_os_str()]) {
        let swapped = replace_directory_atomically(&sibling_new, target_app).is_ok();
        let _ = std::fs::remove_dir_all(&sibling_new);
        let _ = std::fs::remove_dir_all(&stage_root);
        return if swapped {
            MacInstallOutcome::Installed(target_app.to_path_buf())
        } else {
            MacInstallOutcome::Failed
        };
    }
    let _ = std::fs::remove_dir_all(&sibling_new);

    // Parent directory requires admin privileges (e.g. non-admin user on /Applications):
    // prompt once via native macOS administrator authorization dialog.
    let backup = target_parent.join(format!(".{bundle_name}.backup.{}", uuid::Uuid::new_v4().simple()));
    let q_staged = shell_single_quote(&staged_app.to_string_lossy());
    let q_new = shell_single_quote(&sibling_new.to_string_lossy());
    let q_target = shell_single_quote(&target_app.to_string_lossy());
    let q_backup = shell_single_quote(&backup.to_string_lossy());
    let shell_cmd = format!(
        "set -e; ditto {q_staged} {q_new}; mv {q_target} {q_backup}; \
         if ! mv {q_new} {q_target}; then mv {q_backup} {q_target}; rm -rf {q_new}; exit 1; fi; \
         rm -rf {q_backup}"
    );
    let script = format!(
        "do shell script \"{}\" with administrator privileges",
        escape_applescript_string(&shell_cmd)
    );
    let elevated_ok = run_silent("osascript", &[OsStr::new("-e"), OsStr::new(&script)]);
    let _ = std::fs::remove_dir_all(&stage_root);
    if elevated_ok {
        MacInstallOutcome::Installed(target_app.to_path_buf())
    } else {
        MacInstallOutcome::Failed
    }
}
