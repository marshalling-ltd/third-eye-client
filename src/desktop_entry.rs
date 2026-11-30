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

    let icon_path = data_dir.join(APP_ID).join(format!("{APP_ID}.png"));
    write_if_changed(&icon_path, ICON_PNG)?;

    let (exec, no_display) = match std::env::var_os("APPIMAGE") {
        Some(p) if !p.is_empty() => (PathBuf::from(p), false),
        _ => (std::env::current_exe()?, true),
    };
    let entry = render(&exec, &icon_path, no_display);
    let entry_path = data_dir
        .join("applications")
        .join(format!("{APP_ID}.desktop"));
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
}
