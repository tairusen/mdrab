//! Saved choices, in a plain `key = value` file that a person can read and
//! edit. Anything missing or malformed falls back to the default.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

use crate::link::DEFAULT_PORT;

/// Buffer depth to start with, in milliseconds.
pub const DEFAULT_BUFFER_MS: u32 = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub send: bool,
    pub receive: bool,
    /// Capture device, by platform identifier.
    pub send_device: String,
    /// Playback device for received audio (a loopback driver on macOS).
    pub receive_device: String,
    /// The other computer, as a host name or IP address.
    pub host: String,
    pub port: u16,
    /// How much audio to keep in hand before playing it, in milliseconds.
    pub buffer_ms: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            send: false,
            receive: false,
            send_device: String::new(),
            receive_device: String::new(),
            host: String::new(),
            port: DEFAULT_PORT,
            buffer_ms: DEFAULT_BUFFER_MS,
        }
    }
}

/// Where the settings live on this platform.
fn path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if cfg!(target_os = "macos") {
        Some(PathBuf::from(home).join("Library/Application Support/mdrab/settings.conf"))
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| PathBuf::from(home).join(".config"), PathBuf::from);
        Some(base.join("mdrab/settings.conf"))
    }
}

/// Reads the settings, or returns the defaults if there is no file yet.
pub fn load() -> (Settings, Option<String>) {
    let Some(path) = path() else {
        return (Settings::default(), Some("HOME is not set; settings won't be saved.".into()));
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => (parse(&text), None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Settings::default(), None),
        Err(e) => (Settings::default(), Some(format!("couldn't read {}: {e}", path.display()))),
    }
}

fn parse(text: &str) -> Settings {
    let mut values = HashMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some((key, value)) = line.split_once('=') {
            values.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    let mut settings = Settings::default();
    let flag = |key: &str| values.get(key).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    settings.send = flag("send");
    settings.receive = flag("receive");
    if let Some(v) = values.get("send_device") {
        settings.send_device.clone_from(v);
    }
    if let Some(v) = values.get("receive_device") {
        settings.receive_device.clone_from(v);
    }
    if let Some(v) = values.get("host") {
        settings.host.clone_from(v);
    }
    if let Some(v) = values.get("port").and_then(|v| v.parse().ok()) {
        settings.port = v;
    }
    if let Some(v) = values.get("buffer_ms").and_then(|v| v.parse().ok()) {
        settings.buffer_ms = v;
    }
    settings
}

impl Settings {
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = path() else {
            return Err("HOME is not set; nowhere to save settings.".into());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
        }
        std::fs::write(&path, self.to_text()).map_err(|e| format!("couldn't write {}: {e}", path.display()))
    }

    fn to_text(&self) -> String {
        let mut text = String::from(
            "# mdrab settings. Edited by the program whenever you change something in its window.\n\
             # send_device / receive_device are the platform's own device identifiers.\n",
        );
        let _ = writeln!(text, "send = {}", u8::from(self.send));
        let _ = writeln!(text, "receive = {}", u8::from(self.receive));
        let _ = writeln!(text, "send_device = {}", self.send_device);
        let _ = writeln!(text, "receive_device = {}", self.receive_device);
        let _ = writeln!(text, "host = {}", self.host);
        let _ = writeln!(text, "port = {}", self.port);
        let _ = writeln!(text, "buffer_ms = {}", self.buffer_ms);
        text
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn round_trips_through_the_file_format() {
        let settings = Settings {
            send: true,
            receive: false,
            send_device: "BlackHole2ch_UID".into(),
            receive_device: "out".into(),
            host: "10.77.0.2".into(),
            port: 5005,
            buffer_ms: 25,
        };
        assert_eq!(parse(&settings.to_text()), settings);
    }

    #[test]
    fn ignores_comments_blanks_and_rubbish() {
        let text = "# a comment\n\nsend = true\nport = banana\nbuffer_ms = -5\nhost = desktop.local\nunknown = 7\n";
        let settings = parse(text);
        assert!(settings.send);
        assert_eq!(settings.port, DEFAULT_PORT, "unparsable values keep the default");
        assert_eq!(settings.buffer_ms, DEFAULT_BUFFER_MS);
        assert_eq!(settings.host, "desktop.local");
    }

    #[test]
    fn starts_with_defaults() {
        assert_eq!(parse(""), Settings::default());
    }
}
