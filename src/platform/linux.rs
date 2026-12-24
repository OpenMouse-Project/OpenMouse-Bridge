use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use directories::BaseDirs;

const DESKTOP_FILE_NAME: &str = "io.openmouse.bridge.desktop";

pub const fn platform_name() -> &'static str {
    "linux"
}

pub fn linux_distribution() -> Option<String> {
    let contents = std::fs::read_to_string("/etc/os-release").ok()?;
    let values = contents
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| *key == "ID" || *key == "ID_LIKE")
        .map(|(_, value)| value.trim_matches('"').to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    (!values.is_empty()).then_some(values)
}

pub fn autostart_enabled() -> bool {
    autostart_path().is_ok_and(|path| autostart_entry_active(&path))
}

/// Whether the autostart desktop entry exists and its `Exec=` target is still
/// present (a garbage-collected Nix store path is not).
fn autostart_entry_active(path: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    if desktop_entry_disabled(&contents) {
        return false;
    }
    let Some(exec) = desktop_entry_exec(&contents) else {
        return false;
    };
    if exec.starts_with('/') {
        Path::new(&exec).is_file()
    } else {
        !exec.is_empty()
    }
}

/// Whether the `[Desktop Entry]` section hides the entry or turns it off.
fn desktop_entry_disabled(contents: &str) -> bool {
    let mut desktop = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            desktop = trimmed == "[Desktop Entry]";
            continue;
        }
        if !desktop {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim();
            let value = value.trim();
            if (key == "Hidden" && value.eq_ignore_ascii_case("true"))
                || (key == "X-GNOME-Autostart-enabled" && value.eq_ignore_ascii_case("false"))
            {
                return true;
            }
        }
    }
    false
}

fn desktop_entry_exec(contents: &str) -> Option<String> {
    let mut desktop = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            desktop = trimmed == "[Desktop Entry]";
            continue;
        }
        if desktop
            && let Some((key, rest)) = trimmed.split_once('=')
            && key.trim() == "Exec"
        {
            // Desktop Entry spec: unescape key-value escapes (\\ -> \) before Exec quoting.
            let unescaped = rest.trim().replace(r"\\", r"\");
            if let Some(quoted) = unescaped.strip_prefix('"') {
                let mut out = String::new();
                let mut chars = quoted.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            if let Some(next) = chars.next() {
                                out.push(next);
                            }
                        }
                        '%' => {
                            if let Some(next) = chars.next() {
                                if next == '%' {
                                    out.push('%');
                                } else {
                                    out.push('%');
                                    out.push(next);
                                }
                            }
                        }
                        _ => out.push(c),
                    }
                }
                return Some(out);
            }
            return unescaped
                .split_whitespace()
                .next()
                .map(|token| token.replace("%%", "%"));
        }
    }
    None
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    let path = autostart_path()?;
    if !enabled {
        if path.exists() {
            fs::remove_file(&path)
                .with_context(|| format!("could not remove {}", path.display()))?;
        }
        return Ok(());
    }
    let desktop = launch_entry()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    fs::write(&path, desktop).with_context(|| format!("could not write {}", path.display()))
}

/// Points an existing login entry at the Bridge that is running, when it
/// names something else: an AppImage entry written before the `$APPIMAGE`
/// fix names a `/tmp/.mount_…` path that is gone by the next login, and an
/// AppImage moved or renamed leaves its entry behind. Leaves a turned-off
/// entry (none) alone. Returns whether it rewrote the entry.
pub fn repair_autostart() -> Result<bool> {
    let path = autostart_path()?;
    let Ok(current) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    let wanted = repair_entry(&current, &launch_entry()?);
    if current == wanted {
        return Ok(false);
    }
    fs::write(&path, wanted).with_context(|| format!("could not write {}", path.display()))?;
    Ok(true)
}

/// Preserve desktop startup preferences and custom keys; only refresh Exec.
fn repair_entry(current: &str, launch: &str) -> String {
    let exec = launch
        .lines()
        .find_map(|line| line.trim().strip_prefix("Exec="))
        .unwrap();
    let mut desktop = false;
    current
        .split_inclusive('\n')
        .map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                desktop = trimmed == "[Desktop Entry]";
            }
            if desktop
                && let Some((key, _)) = trimmed.split_once('=')
                && key.trim() == "Exec"
            {
                format!("Exec={exec}{}", if line.ends_with('\n') { "\n" } else { "" })
            } else {
                line.to_owned()
            }
        })
        .collect()
}

/// The login entry for the Bridge that is running.
fn launch_entry() -> Result<String> {
    let executable = launch_path(
        env::var_os("APPIMAGE"),
        env::current_exe(),
        env::var_os("PATH"),
    )?;
    desktop_entry(
        executable
            .to_str()
            .context("Bridge executable path is not Unicode")?,
    )
}

/// What starts this Bridge again. In an AppImage the executable is inside a
/// mount under `/tmp` that only exists while it runs; the runtime sets
/// `$APPIMAGE` to the image file itself, which is what has to be launched.
/// On NixOS / Nix profiles, `current_exe()` resolves into `/nix/store/...`,
/// which pins a generation; prefer a stable profile symlink on `PATH` that
/// resolves to the same binary so upgrades and rollbacks are followed.
fn launch_path(
    appimage: Option<std::ffi::OsString>,
    current_exe: std::io::Result<PathBuf>,
    path_env: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    if let Some(image) = appimage.map(PathBuf::from)
        && image.is_absolute()
        && image.is_file()
    {
        return Ok(image);
    }
    let exe = current_exe.context("could not locate the Bridge executable")?;
    if exe.starts_with("/nix/store/")
        && let Some(name) = exe.file_name()
        && let Some(stable) = stable_nix_profile_path(&exe, name, path_env.as_deref())
    {
        return Ok(stable);
    }
    Ok(exe)
}

fn stable_nix_profile_path(exe: &Path, name: &OsStr, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let canonical_exe = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    for dir in env::split_paths(path_env?) {
        if !dir.is_absolute() || dir.starts_with("/nix/store/") {
            continue;
        }
        let candidate = dir.join(name);
        if candidate != canonical_exe
            && fs::canonicalize(&candidate).ok().as_deref() == Some(canonical_exe.as_path())
        {
            return Some(candidate);
        }
    }
    None
}

fn autostart_path() -> Result<PathBuf> {
    let home = BaseDirs::new().context("the operating system did not provide a home directory")?;
    Ok(home.config_dir().join("autostart").join(DESKTOP_FILE_NAME))
}

fn desktop_entry(executable: &str) -> Result<String> {
    anyhow::ensure!(
        !executable
            .chars()
            .any(|character| character.is_control() || character == '='),
        "Bridge executable path cannot be represented in a desktop entry"
    );
    let executable = executable
        .chars()
        .fold(String::new(), |mut value, character| {
            match character {
                '%' => value.push_str("%%"),
                '\\' => value.push_str(r"\\\\"),
                '"' | '$' | '`' => {
                    value.push_str(r"\\");
                    value.push(character);
                }
                _ => value.push(character),
            }
            value
        });
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=OpenMouse Bridge\nExec=\"{executable}\"\nHidden=false\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_preserves_literal_exec_metacharacters() {
        let entry = desktop_entry("/opt/50%/A \"$`B\\bridge").unwrap();
        assert!(
            entry.contains(r#"Exec="/opt/50%%/A \\"\\$\\`B\\\\bridge""#),
            "{entry}"
        );
        assert!(desktop_entry("/opt/bad\nentry").is_err());
    }

    #[test]
    fn desktop_entry_exec_decodes_percent_escapes_in_unquoted_paths() {
        assert_eq!(
            desktop_entry_exec("[Desktop Entry]\nExec=/opt/50%%/openmouse-bridge --minimized\n"),
            Some("/opt/50%/openmouse-bridge".to_owned())
        );
    }

    #[test]
    fn repair_preserves_disabled_flags_and_custom_keys() {
        let entry = "[Desktop Entry]\nExec=/old\nHidden=true\nX-GNOME-Autostart-enabled=false\nOnlyShowIn=KDE;\n";
        assert_eq!(
            repair_entry(entry, "[Desktop Entry]\nExec=/new\n"),
            entry.replace("Exec=/old", "Exec=/new")
        );
    }

    #[test]
    fn an_appimage_launches_the_image_not_its_mount() {
        let image = std::env::temp_dir().join(format!("openmouse-{}.AppImage", std::process::id()));
        fs::write(&image, b"").unwrap();
        let mount = PathBuf::from("/tmp/.mount_AbC123/usr/bin/openmouse-bridge");
        assert_eq!(
            launch_path(Some(image.clone().into()), Ok(mount.clone()), None).unwrap(),
            image
        );
        // Not an AppImage, or a `$APPIMAGE` that names no file: the executable.
        assert_eq!(launch_path(None, Ok(mount.clone()), None).unwrap(), mount);
        assert_eq!(
            launch_path(Some("/nowhere/x.AppImage".into()), Ok(mount.clone()), None).unwrap(),
            mount
        );
        assert_eq!(
            launch_path(Some("relative.AppImage".into()), Ok(mount.clone()), None).unwrap(),
            mount
        );
        let _ = fs::remove_file(image);
    }

    #[test]
    fn autostart_entry_active_checks_exec_target_exists() {
        let root = std::env::temp_dir().join(format!("openmouse-autostart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = root.join("openmouse-bridge");
        let entry = root.join(DESKTOP_FILE_NAME);
        fs::write(&bin, b"").unwrap();
        fs::write(&entry, desktop_entry(bin.to_str().unwrap()).unwrap()).unwrap();
        assert!(autostart_entry_active(&entry));
        for flags in ["Hidden=true", "X-GNOME-Autostart-enabled=false"] {
            fs::write(
                &entry,
                format!("[Desktop Entry]\nExec=\"{}\"\n{flags}\n", bin.display()),
            )
            .unwrap();
            assert!(!autostart_entry_active(&entry), "{flags}");
        }
        fs::write(&entry, desktop_entry(bin.to_str().unwrap()).unwrap()).unwrap();
        fs::remove_file(&bin).unwrap();
        assert!(!autostart_entry_active(&entry));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn desktop_entry_accepts_whitespace_before_equals() {
        let entry = "[Desktop Entry]\nExec =/opt/openmouse-bridge --minimized\n";
        assert_eq!(
            desktop_entry_exec(entry),
            Some("/opt/openmouse-bridge".to_owned())
        );
        assert!(desktop_entry_disabled("[Desktop Entry]\nHidden =true\n"));
        assert!(desktop_entry_disabled(
            "[Desktop Entry]\nX-GNOME-Autostart-enabled = false\n"
        ));
        assert_eq!(
            repair_entry(entry, "[Desktop Entry]\nExec=/new\n"),
            "[Desktop Entry]\nExec=/new\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stable_nix_profile_path_prefers_profile_symlink_over_store() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("openmouse-nixpath-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store_bin = root.join("store-bin");
        let profile_bin = root.join("profile-bin");
        fs::create_dir_all(&store_bin).unwrap();
        fs::create_dir_all(&profile_bin).unwrap();
        let exe = store_bin.join("openmouse-bridge");
        fs::write(&exe, b"").unwrap();
        let link = profile_bin.join("openmouse-bridge");
        symlink(&exe, &link).unwrap();
        let path_env = env::join_paths([&store_bin, &profile_bin]).unwrap();
        assert_eq!(
            stable_nix_profile_path(&exe, OsStr::new("openmouse-bridge"), Some(&path_env)),
            Some(link)
        );
        let _ = fs::remove_dir_all(&root);
    }
}
