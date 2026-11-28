//! Pluck's own settings (the Settings window), kept in ~/.config/pluck/settings.json.
//! config.toml stays the hand-written file for the Spotify app; this one Pluck writes itself.

use crate::config::config_dir;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Close the popup once a song is picked.
    pub close_after_pick: bool,
    /// Source shown on open: "recent", "playlists", "liked" or "last".
    pub open_on: String,
    /// The source used last time (for open_on = "last").
    pub last_source: i32,
    /// Volume change per key press or scroll step, in percent.
    pub volume_step: i32,
    /// The keybind opens every window at once instead of only the bar.
    pub open_expanded: bool,
    /// Side windows shown left of the main window.
    pub song_window: bool,
    pub queue_window: bool,
    pub volume_window: bool,
    pub lyrics_window: bool,
    /// The grid cell (column, row) of each window's top-left, set in edit mode.
    /// None: the default tiled layout, centred.
    pub cells: Option<BTreeMap<String, [i32; 2]>>,
    /// Window sizes in cells (columns, rows) changed in edit mode; others use the default.
    pub spans: Option<BTreeMap<String, [i32; 2]>>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            close_after_pick: true,
            open_on: "recent".into(),
            last_source: 0,
            volume_step: 5,
            open_expanded: false,
            song_window: true,
            queue_window: true,
            volume_window: true,
            lyrics_window: true,
            cells: None,
            spans: None,
        }
    }
}

impl Settings {
    pub fn load() -> Settings {
        std::fs::read_to_string(config_dir().join("settings.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("can't save settings: {e}"))?;
        let text = serde_json::to_string_pretty(self).unwrap_or_default();
        std::fs::write(dir.join("settings.json"), text)
            .map_err(|e| format!("can't save settings: {e}"))
    }

    /// Source to show when Pluck opens: 0 Recent, 1 Playlists, 2 Liked (the dock's order).
    pub fn start_source(&self) -> i32 {
        match self.open_on.as_str() {
            "playlists" => 1,
            "liked" => 2,
            "last" => self.last_source.clamp(0, 2),
            _ => 0,
        }
    }

    pub fn open_on_label(&self) -> &'static str {
        match self.open_on.as_str() {
            "playlists" => "Playlists",
            "liked" => "Liked",
            "last" => "Last used",
            _ => "Recent",
        }
    }

    /// Next value for a setting, in the order Enter steps through them.
    pub fn step(&mut self, key: &str) {
        match key {
            "close" => self.close_after_pick = !self.close_after_pick,
            "open_on" => {
                self.open_on = match self.open_on.as_str() {
                    "recent" => "playlists",
                    "playlists" => "liked",
                    "liked" => "last",
                    _ => "recent",
                }
                .into()
            }
            "volume_step" => self.volume_step = if self.volume_step == 5 { 10 } else { 5 },
            "open_expanded" => self.open_expanded = !self.open_expanded,
            "song_window" => self.song_window = !self.song_window,
            "queue_window" => self.queue_window = !self.queue_window,
            "volume_window" => self.volume_window = !self.volume_window,
            "lyrics_window" => self.lyrics_window = !self.lyrics_window,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;
    use std::collections::BTreeMap;

    #[test]
    fn open_on_steps_through_every_choice_and_back() {
        let mut s = Settings::default();
        let mut seen = vec![s.open_on_label()];
        for _ in 0..4 {
            s.step("open_on");
            seen.push(s.open_on_label());
        }
        assert_eq!(
            seen,
            ["Recent", "Playlists", "Liked", "Last used", "Recent"]
        );
    }

    #[test]
    fn start_source_follows_open_on() {
        let mut s = Settings {
            open_on: "liked".into(),
            ..Settings::default()
        };
        assert_eq!(s.start_source(), 2);
        s.open_on = "last".into();
        s.last_source = 1;
        assert_eq!(s.start_source(), 1);
        s.last_source = 9; // a broken file can't pick a source that doesn't exist
        assert_eq!(s.start_source(), 2);
    }

    #[test]
    fn missing_fields_use_defaults() {
        let s: Settings = serde_json::from_str(r#"{"volume_step": 10}"#).unwrap();
        assert!(s.close_after_pick);
        assert_eq!(s.volume_step, 10);
        assert_eq!(s.start_source(), 0);
        assert!(!s.open_expanded);
        assert!(s.song_window && s.queue_window && s.volume_window);
    }

    #[test]
    fn layout_round_trips() {
        let mut s = Settings::default();
        let mut l = BTreeMap::new();
        l.insert("main".to_string(), [6, 1]);
        s.cells = Some(l);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.cells.unwrap()["main"], [6, 1]);
    }

    #[test]
    fn window_settings_toggle() {
        let mut s = Settings::default();
        s.step("queue_window");
        s.step("open_expanded");
        assert!(!s.queue_window);
        assert!(s.open_expanded);
        s.step("queue_window");
        assert!(s.queue_window);
    }
}
