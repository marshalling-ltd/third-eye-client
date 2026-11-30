//! Linux desktop integration: the window icon.
//!
//! Wayland compositors (and most X11 taskbars) ignore the icon the app sets
//! on its window. They look up a `.desktop` file whose name matches the
//! window's app id and show that file's `Icon=`. With no match, KDE shows a
//! generic yellow "W" and GNOME a cog. An AppImage's own `.desktop` file
//! stays inside the image, so on startup we write a user-level entry and
//! icon under `$XDG_DATA_HOME` (usually `~/.local/share`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Wayland app id / X11 `WM_CLASS`. Must equal the `.desktop` file stem.
pub const APP_ID: &str = "third-eye-client";

const ICON_PNG: &[u8] = include_bytes!("../assets/logo.png");

/// Entry installed by the `.deb` (see `scripts/build_deb.sh`).
const SYSTEM_ENTRY: &str = "/usr/share/applications/third-eye-client.desktop";

/// Writes `applications/third-eye-client.desktop` and the app icon under the
/// user's data dir, skipping files whose contents are already current.
///
/// `Exec=` points at the AppImage when running from one (`$APPIMAGE`), else
/// at the current executable. Outside an AppImage (e.g. `cargo run`) the
/// entry is marked `NoDisplay` so dev builds don't show up in the app menu
/// but still get the right taskbar icon.
///
/// # Errors
/// Returns an error if the data dir can't be resolved or written.
pub fn install() -> io::Result<()> {
    let data_dir = directories::BaseDirs::new()
        .map(|d| d.data_dir().to_path_buf())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?;
    let appimage = std::env::var_os("APPIMAGE")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    install_into(
        &data_dir,
        appimage,
        Path::new(SYSTEM_ENTRY).exists(),
        std::env::current_exe,
    )
}

/// [`install`] with its environment lookups injected, so it can be tested
/// against a temp dir.
fn install_into(
    data_dir: &Path,
    appimage: Option<PathBuf>,
    system_entry_exists: bool,
    current_exe: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<()> {
    let entry_path = data_dir
        .join("applications")
        .join(format!("{APP_ID}.desktop"));

    // Installed from the .deb: the system entry already carries the icon, and
    // a user-level entry (ours is NoDisplay outside an AppImage) would shadow
    // it and hide the app from the menu.
    if appimage.is_none() && system_entry_exists {
        return match fs::remove_file(&entry_path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }

    let icon_path = data_dir.join(APP_ID).join(format!("{APP_ID}.png"));
    write_if_changed(&icon_path, ICON_PNG)?;

    let (exec, no_display) = match appimage {
        Some(p) => (p, false),
        None => (current_exe()?, true),
    };
    let entry = render(&exec, &icon_path, no_display);
    write_if_changed(&entry_path, entry.as_bytes())
}

fn write_if_changed(path: &Path, contents: &[u8]) -> io::Result<()> {
    if fs::read(path).is_ok_and(|old| old == contents) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents)
}

/// Renders the `.desktop` file body.
fn render(exec: &Path, icon: &Path, no_display: bool) -> String {
    let mut s = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Third Eye\n\
         Comment=Map, telemetry and live video for Third Eye devices\n\
         Exec={}\n\
         Icon={}\n\
         StartupWMClass={APP_ID}\n\
         Categories=Utility;\n",
        quote_exec(&exec.to_string_lossy()),
        icon.display(),
    );
    if no_display {
        s.push_str("NoDisplay=true\n");
    }
    s
}

/// Quotes a path for `Exec=` per the Desktop Entry spec: wrap in double
/// quotes and backslash-escape `"`, `` ` ``, `$` and `\`.
fn quote_exec(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for c in path.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_special_characters() {
        assert_eq!(quote_exec("/a b/c"), "\"/a b/c\"");
        assert_eq!(quote_exec("/x$y\"z`\\"), "\"/x\\$y\\\"z\\`\\\\\"");
    }

    #[test]
    fn render_matches_app_id_and_hides_dev_builds() {
        let e = render(
            Path::new("/opt/Third Eye.AppImage"),
            Path::new("/i.png"),
            false,
        );
        assert!(e.contains("Exec=\"/opt/Third Eye.AppImage\"\n"));
        assert!(e.contains("Icon=/i.png\n"));
        assert!(e.contains("StartupWMClass=third-eye-client\n"));
        assert!(!e.contains("NoDisplay"));
        assert!(render(Path::new("/b"), Path::new("/i.png"), true).ends_with("NoDisplay=true\n"));
    }

    #[test]
    fn write_if_changed_creates_and_skips() {
        let dir = std::env::temp_dir().join(format!("te-desktop-{}", std::process::id()));
        let p = dir.join("sub/f.txt");
        write_if_changed(&p, b"a").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"a");
        write_if_changed(&p, b"a").unwrap();
        write_if_changed(&p, b"b").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"b");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn install_writes_under_xdg_data_home() {
        let dir = temp_data_dir("xdg");
        // SAFETY: no other test in this crate reads XDG_DATA_HOME or APPIMAGE.
        unsafe {
            std::env::set_var("XDG_DATA_HOME", &dir);
            std::env::set_var("APPIMAGE", "/opt/T.AppImage");
        }
        let result = install();
        // SAFETY: as above.
        unsafe {
            std::env::remove_var("XDG_DATA_HOME");
            std::env::remove_var("APPIMAGE");
        }
        result.unwrap();
        assert!(entry(&dir).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn write_if_changed_fails_when_parent_is_a_file() {
        let dir = temp_data_dir("parent-file");
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("blocker");
        fs::write(&blocker, b"x").unwrap();
        assert!(write_if_changed(&blocker.join("f.txt"), b"a").is_err());
        let _ = fs::remove_dir_all(dir);
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("te-desktop-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn entry(dir: &Path) -> PathBuf {
        dir.join("applications").join("third-eye-client.desktop")
    }

    #[test]
    fn install_from_appimage_writes_visible_entry_and_icon() {
        let dir = temp_data_dir("appimage");
        // The Exec= assertion below proves current_exe wasn't used.
        install_into(
            &dir,
            Some(PathBuf::from("/opt/T.AppImage")),
            true,
            std::env::current_exe,
        )
        .unwrap();
        let body = fs::read_to_string(entry(&dir)).unwrap();
        assert!(body.contains("Exec=\"/opt/T.AppImage\"\n"));
        assert!(!body.contains("NoDisplay"));
        let icon = dir.join(APP_ID).join("third-eye-client.png");
        assert_eq!(fs::read(icon).unwrap(), ICON_PNG);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn install_dev_build_hides_entry() {
        let dir = temp_data_dir("dev");
        install_into(&dir, None, false, || Ok(PathBuf::from("/b/app"))).unwrap();
        let body = fs::read_to_string(entry(&dir)).unwrap();
        assert!(body.contains("Exec=\"/b/app\"\n"));
        assert!(body.ends_with("NoDisplay=true\n"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn install_propagates_current_exe_error() {
        let dir = temp_data_dir("exe-err");
        let err = install_into(&dir, None, false, || Err(io::Error::other("boom"))).unwrap_err();
        assert_eq!(err.to_string(), "boom");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn install_with_system_entry_removes_user_entry() {
        let dir = temp_data_dir("deb");
        // Nothing to remove yet: still fine.
        install_into(&dir, None, true, || unreachable!()).unwrap();
        write_if_changed(&entry(&dir), b"stale").unwrap();
        install_into(&dir, None, true, || unreachable!()).unwrap();
        assert!(!entry(&dir).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn install_with_system_entry_reports_removal_errors() {
        let dir = temp_data_dir("deb-err");
        // A directory where the entry file should be can't be removed as a file.
        fs::create_dir_all(entry(&dir)).unwrap();
        assert!(install_into(&dir, None, true, || unreachable!()).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
