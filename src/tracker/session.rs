#![allow(dead_code, unused_imports)]
use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct ActiveMatchAccumulator {
    pub game: String,
    pub map: String,
    pub mode: String,
    pub hero_or_team: Option<String>,
    pub favorite_weapon: Option<String>,
    pub player_identity: Option<String>,
    pub rank_or_tier: Option<String>,
    pub started_at_ms: u64,
    pub kills: u32,
    pub deaths: u32,
    pub assists: u32,
    pub headshots: u32,
    pub bodyshots: Option<u32>,
    pub legshots: Option<u32>,
    pub damage_dealt: Option<u32>,
    pub combat_score: Option<u32>,
    pub shots_fired: Option<u32>,
    pub multikills: u32,
    pub aces: u32,
    pub clutches: u32,
    pub mvps: u32,
    pub goals: u32,
    pub goals_conceded: u32,
    pub saves: u32,
    pub objectives: u32,
    pub score_for: Option<i64>,
    pub score_against: Option<i64>,
    pub won: Option<bool>,
    pub hero_counts: HashMap<String, u32>,
    pub weapon_counts: HashMap<String, u32>,
    pub event_counts: HashMap<String, u32>,
    pub has_activity: bool,
    pub pid: Option<u32>,
}

impl ActiveMatchAccumulator {
    pub fn ingest_canonical_event(&mut self, canonical_kind: &str, count: u32) {
        let key = canonical_kind.trim().to_ascii_lowercase();
        if key.is_empty() || count == 0 {
            return;
        }
        let entry = self.event_counts.entry(key).or_insert(0);
        *entry = entry.saturating_add(count);
        self.has_activity = true;
    }

    pub fn canonical_event_count(&self, canonical_kind: &str) -> u32 {
        let key = canonical_kind.trim().to_ascii_lowercase();
        self.event_counts.get(&key).copied().unwrap_or(0)
    }
}
