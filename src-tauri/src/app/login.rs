//! Opening the app at login: a launch agent on macOS, an autostart entry on Linux. The file is the setting.

use crate::error::{Error, Result};
use std::path::{Path, PathBuf};
use tauri::AppHandle;

/// Where the entry goes, and what it says to open the app at `exe`.
fn entry(home: &Path, id: &str, exe: &Path) -> Result<(PathBuf, String)> {
    if cfg!(target_os = "macos") {
        let bundle = exe
            .ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .ok_or(Error::Invalid("only the installed app can open at login"))?;
        let path = bundle.display().to_string().replace('&', "&amp;").replace('<', "&lt;");
        let text = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\"><dict>\n  <key>Label</key><string>{id}.login</string>\n  \
             <key>ProgramArguments</key><array><string>/usr/bin/open</string><string>{path}</string></array>\n  \
             <key>RunAtLoad</key><true/>\n</dict></plist>\n"
        );
        return Ok((home.join(format!("Library/LaunchAgents/{id}.login.plist")), text));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
    let exe = exe.display().to_string();
    // The desktop entry format's quoting: a backslash is escaped for the string, then for the argument.
    let quoted: String = exe
        .chars()
        .flat_map(|c| match c {
            '\\' => r"\\\\".chars().collect(),
            '"' | '`' | '$' => vec!['\\', '\\', c],
            '%' => vec!['%', '%'],
            c => vec![c],
        })
        .collect();
    let text = format!("[Desktop Entry]\nType=Application\nName=TableMinus\nExec=\"{quoted}\"\n");
    Ok((config.join(format!("autostart/{id}.desktop")), text))
}

fn this_app(app: &AppHandle) -> Result<(PathBuf, String)> {
    let home = dirs::home_dir().ok_or(Error::Invalid("there's no home folder"))?;
    // An AppImage runs from a mount that's gone after it quits; the variable names the file itself.
    let exe = std::env::var_os("APPIMAGE").map_or_else(std::env::current_exe, |p| Ok(p.into()))?;
    entry(&home, &app.config().identifier, &exe)
}

/// Whether the app opens at login; None where it can't be set (a development build).
#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn opens_at_login(app: AppHandle) -> Option<bool> {
    this_app(&app).ok().map(|(path, _)| path.is_file())
}

#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn open_at_login(app: AppHandle, on: bool) -> Result<()> {
    let (path, text) = this_app(&app)?;
    if on {
        return super::locations::write_safely(&path, text.as_bytes());
    }
    match std::fs::remove_file(&path) {
        Err(source) if source.kind() != std::io::ErrorKind::NotFound => {
            Err(Error::Write { path: path.display().to_string(), source })
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::entry;
    use std::path::Path;

    #[test]
    fn entry_should_open_the_installed_app() {
        let home = Path::new("/h");
        if cfg!(target_os = "macos") {
            let exe = Path::new("/Applications/A & B.app/Contents/MacOS/table-minus");
            let (path, text) = entry(home, "x.y", exe).unwrap();
            assert_eq!(path, Path::new("/h/Library/LaunchAgents/x.y.login.plist"));
            assert!(text.contains("<string>/Applications/A &amp; B.app</string>"), "{text}");
            assert!(entry(home, "x.y", Path::new("/src/target/debug/table-minus")).is_err());
        } else {
            let (path, text) = entry(home, "x.y", Path::new("/opt/a b%")).unwrap();
            assert!(path.ends_with("autostart/x.y.desktop") && text.contains("Exec=\"/opt/a b%%\""), "{text}");
        }
    }
}
