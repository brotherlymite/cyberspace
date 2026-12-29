//! Puts text you copied in a terminal on the laptop's clipboard (SPEC 8.3).
//! The webview cannot: it writes the clipboard only while it handles a
//! click, and a copy in a pane comes back from the VPS after that.

use deck_proto::text::clean_paste;

/// The longest text one copy puts on the clipboard.
const MAX_COPY: usize = 1 << 20;

/// The text as it may go on the clipboard: line ends and tabs stay, every
/// other control character goes, so a later paste into a terminal presses
/// no keys.
pub fn checked(text: &str) -> Result<String, String> {
    if text.len() > MAX_COPY {
        return Err("the copy is larger than 1 MiB".into());
    }
    let text = clean_paste(text, MAX_COPY);
    if text.is_empty() {
        return Err("there is no text to copy".into());
    }
    Ok(text)
}

/// `pbcopy` reads the text on stdin, so it never shows in a process list.
#[cfg(target_os = "macos")]
pub fn write(_app: &tauri::AppHandle, text: String) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new("/usr/bin/pbcopy")
        // An app opened from the Finder has no locale, and pbcopy then
        // breaks every letter outside ASCII.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start pbcopy: {e}"))?;
    let sent = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    let status = child
        .wait()
        .map_err(|e| format!("could not wait for pbcopy: {e}"))?;
    sent.map_err(|e| format!("could not hand the text to pbcopy: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("pbcopy failed ({status})"))
    }
}

/// GTK owns the clipboard of the app, on X11 and Wayland, and takes calls
/// on the main thread only.
#[cfg(target_os = "linux")]
pub fn write(app: &tauri::AppHandle, text: String) -> Result<(), String> {
    let (done, wait) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
        clipboard.set_text(&text);
        let _ = done.send(());
    })
    .map_err(|e| format!("could not reach the clipboard: {e}"))?;
    wait.recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| "the clipboard did not answer".to_owned())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn write(_app: &tauri::AppHandle, _text: String) -> Result<(), String> {
    Err("copying works on macOS and Linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_keeps_its_lines_and_loses_its_keys() {
        assert_eq!(
            checked("é one\r\n\ttwo\x1b[201~\x03\n").unwrap(),
            "é one\n\ttwo[201~\n"
        );
        assert!(checked("\x1b\x07").is_err(), "nothing is left to copy");
        assert!(checked(&"x".repeat(MAX_COPY + 1)).is_err());
    }
}
