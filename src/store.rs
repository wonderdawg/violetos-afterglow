//! Persistent local storage (/data/afterglow, kept compact within VioletOS's 4 KiB limit).
use serde::{Deserialize, Serialize};

use crate::api::Media;

const DATA_PATH: &str = "/data/afterglow";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedItem {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub poster: Option<String>,
    pub backdrop: Option<String>,
    pub year: Option<i32>,
    pub play_url: Option<String>,
}

impl SavedItem {
    pub fn from_media(m: &Media) -> Self {
        Self {
            id: m.id,
            kind: m.kind().to_string(),
            title: m.display_title().to_string(),
            poster: m.poster_path.clone(),
            backdrop: m.backdrop_path.clone(),
            year: m.year,
            play_url: m.play_url.clone(),
        }
    }

    pub fn to_media(&self) -> Media {
        Media {
            id: self.id,
            media_type: Some(self.kind.clone()),
            title: if self.kind == "movie" { Some(self.title.clone()) } else { None },
            name: if self.kind == "tv" { Some(self.title.clone()) } else { None },
            overview: None,
            poster_path: self.poster.clone(),
            backdrop_path: self.backdrop.clone(),
            year: self.year,
            runtime: None,
            certification: None,
            vote_average: None,
            play_url: self.play_url.clone(),
            url: None,
            seasons: None,
            genre_ids: None,
        }
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.kind, self.id)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeEntry {
    pub item: SavedItem,
    pub path: String,
    pub label: String,
    pub seconds: u32,
    pub duration: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Store {
    pub service_url: String,
    pub landscape_player: bool,
    pub audio_boost: bool,
    pub saved: Vec<SavedItem>,
    pub history: Vec<ResumeEntry>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            service_url: "https://bingebang.sx".to_string(),
            landscape_player: true,
            audio_boost: true,
            saved: Vec::new(),
            history: Vec::new(),
        }
    }
}

impl Store {
    pub fn load() -> Self {
        std::fs::read_to_string(DATA_PATH)
            .ok()
            .and_then(|s| serde_json::from_str::<Store>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&mut self) {
        // Keep well within VioletOS's 4096-byte /data file limit.
        self.saved.truncate(12);
        self.history.truncate(8);
        loop {
            if let Ok(json) = serde_json::to_string(self) {
                if json.len() <= 3900 {
                    let _ = std::fs::write(DATA_PATH, json);
                    return;
                }
            }
            if self.history.len() > 2 {
                self.history.pop();
            } else if self.saved.len() > 2 {
                self.saved.pop();
            } else {
                break;
            }
        }
    }

    pub fn contains(&self, m: &Media) -> bool {
        let k = m.key();
        self.saved.iter().any(|s| s.key() == k)
    }

    pub fn toggle_saved(&mut self, m: &Media) {
        let k = m.key();
        if let Some(pos) = self.saved.iter().position(|s| s.key() == k) {
            self.saved.remove(pos);
        } else {
            self.saved.insert(0, SavedItem::from_media(m));
        }
        self.save();
    }

    pub fn resume_secs(&self, path: &str) -> u32 {
        self.history
            .iter()
            .find(|e| e.path == path)
            .map(|e| e.seconds)
            .unwrap_or(0)
    }

    pub fn record_progress(&mut self, m: &Media, path: &str, label: &str, seconds: u32, duration: u32) {
        if seconds < 5 {
            return;
        }
        self.history.retain(|e| e.path != path && e.item.key() != m.key());
        // If essentially finished (>94%), clear from continue watching
        if duration > 60 && seconds * 100 >= duration * 94 {
            self.save();
            return;
        }
        self.history.insert(
            0,
            ResumeEntry {
                item: SavedItem::from_media(m),
                path: path.to_string(),
                label: label.to_string(),
                seconds,
                duration,
            },
        );
        self.save();
    }

    pub fn remove_history(&mut self, path: &str) {
        self.history.retain(|e| e.path != path);
        self.save();
    }
}
