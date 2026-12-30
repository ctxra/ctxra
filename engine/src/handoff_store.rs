//! Append-only JSONL store for handoff packets (`.ctxra/handoffs.jsonl`).
//!
//! JSONL was chosen over SQLite for v0.1 so there is no native build step and
//! packets stay diffable in git.

use crate::handoff::HandoffPacket;
use std::fs::{self, OpenOptions};
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct HandoffStore {
    pub file_path: PathBuf,
}

impl HandoffStore {
    pub fn new(file_path: impl Into<PathBuf>) -> Self {
        HandoffStore {
            file_path: file_path.into(),
        }
    }

    pub fn save(&self, packet: &HandoffPacket) -> Result<(), String> {
        if self.get(&packet.id).is_some() {
            return Err(format!(
                "Handoff packet {} already exists in {}",
                packet.id,
                self.file_path.display()
            ));
        }
        if let Some(parent) = self.file_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file_path)
            .map_err(|e| e.to_string())?;
        let line = serde_json::to_string(packet).map_err(|e| e.to_string())?;
        file.write_all(format!("{}\n", line).as_bytes())
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// All saved packets, oldest first. Torn or non-object lines are skipped.
    pub fn all(&self) -> Vec<HandoffPacket> {
        let raw = match fs::read_to_string(&self.file_path) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let mut packets: Vec<HandoffPacket> = Vec::new();
        for line in raw.split('\n') {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: serde_json::Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => continue, // skip torn line
            };
            let is_object_with_id = parsed.as_object().map_or(false, |o| {
                matches!(o.get("id"), Some(serde_json::Value::String(_)))
            });
            if !is_object_with_id {
                continue;
            }
            if let Ok(packet) = serde_json::from_value::<HandoffPacket>(parsed) {
                packets.push(packet);
            }
        }
        packets
    }

    /// Newest first, capped at `limit`.
    pub fn list(&self, limit: i64) -> Vec<HandoffPacket> {
        let packets = self.all();
        let newest_first: Vec<HandoffPacket> = packets.into_iter().rev().collect();
        if limit <= 0 {
            return Vec::new();
        }
        newest_first.into_iter().take(limit as usize).collect()
    }

    pub fn get(&self, id: &str) -> Option<HandoffPacket> {
        // Later lines win, so a re-saved id resolves to the newest copy.
        let packets = self.all();
        packets.into_iter().rev().find(|packet| packet.id == id)
    }

    pub fn latest(&self) -> Option<HandoffPacket> {
        self.all().pop()
    }
}

impl HandoffStore {
    pub fn path(&self) -> &Path {
        &self.file_path
    }
}
