#![allow(dead_code, unused_imports)]
use std::collections::HashMap;
use chrono::{Datelike, Local, TimeZone};
use serde::{Deserialize, Serialize};
use crate::core::identity::{discover_all_local_identities, resolve_identity_for_game, LocalLauncherIdentity};
use super::models::{
    clean_hero_display_name, clean_weapon_display_name, compute_headshot_kill_percentage,
    compute_hit_percentages, compute_kd, compute_win_rate, is_non_game_or_desktop_app,
    is_sports_or_football_game, normalize_game_mode, role_column_label_for_game, AcsSource, ScoreKind, MatchStatsRecord,
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct YearWrappedSummary {
    pub year: i32,
    pub game_filter: String,
    pub player_identity: Option<String>,
    pub total_matches: u32,
    pub total_hours: f64,
    pub wins: u32,
    pub losses: u32,
    pub win_rate_pct: f64,
    pub total_kills: u32,
    pub total_deaths: u32,
    pub total_assists: u32,
    pub kd_ratio: f64,
    pub total_headshots: u32,
    pub total_bodyshots: Option<u32>,
    pub total_legshots: Option<u32>,
    pub headshot_pct: Option<f64>,
    pub bodyshot_pct: Option<f64>,
    pub legshot_pct: Option<f64>,
    pub headshot_kill_pct: Option<f64>,
    pub total_aces: u32,
    pub total_clutches: u32,
    pub total_multikills: u32,
    pub total_mvps: u32,
    pub total_goals: u32,
    pub total_saves: u32,
    pub top_game: Option<String>,
    pub top_character_label: String,
    pub top_character_name: Option<String>,
    pub favorite_weapon: Option<String>,
    pub favorite_map: Option<String>,
    pub best_match_kills: u32,
    pub best_match_map: Option<String>,
    pub peak_kills_in_match: u32,
    pub playstyle_title: String,
    pub playstyle_subtitle: String,
    #[serde(alias = "identities", rename = "identities")]
    pub identites: Vec<LocalLauncherIdentity>,
}

fn is_side_only_token(s: &str) -> bool {
    let t = s.trim();
    t.eq_ignore_ascii_case("ct") || t.eq_ignore_ascii_case("t")
}

fn local_year_bounds_ms(year: i32) -> (u64, u64) {
    let start_ms = Local
        .with_ymd_and_hms(year, 1, 1, 0, 0, 0)
        .single()
        .map(|dt| dt.timestamp_millis().max(0) as u64)
        .unwrap_or(0);
    let end_ms = Local
        .with_ymd_and_hms(year + 1, 1, 1, 0, 0, 0)
        .single()
        .map(|dt| dt.timestamp_millis().max(0) as u64)
        .unwrap_or(u64::MAX);
    (start_ms, end_ms)
}

pub fn compute_year_wrapped(
    records: &[MatchStatsRecord],
    year_filter: Option<i32>,
    game_filter: Option<&str>,
) -> YearWrappedSummary {
    let g_filter = game_filter
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("all")
                && !s.eq_ignore_ascii_case("all games")
                && !s.eq_ignore_ascii_case("all played games")
        })
        .map(crate::games::definitions::canonical_game_key);

    let current_year = Local::now().year();
    let target_year = year_filter.unwrap_or(current_year);

    let identities = discover_all_local_identities();
    let mut summary = YearWrappedSummary {
        year: target_year,
        game_filter: g_filter
            .clone()
            .unwrap_or_else(|| "All Games".to_string()),
        top_character_label: g_filter
            .as_deref()
            .map(role_column_label_for_game)
            .unwrap_or("PRIMARY AGENT / HERO")
            .to_string(),
        identites: identities.clone(),
        ..Default::default()
    };

    let (year_start_ms, year_end_ms) = if let Some(yr) = year_filter.filter(|&y| y >= 2020) {
        local_year_bounds_ms(yr)
    } else {
        (0u64, u64::MAX)
    };

    let mut game_playtime: HashMap<String, (u64, u32)> = HashMap::new();
    let mut char_stats: HashMap<String, (u32, u32, u64)> = HashMap::new();
    let mut weapon_counts: HashMap<String, u32> = HashMap::new();
    let mut map_counts: HashMap<String, u32> = HashMap::new();
    let mut identity_counts: HashMap<String, u32> = HashMap::new();
    let mut total_dur_secs = 0u64;
    let mut sum_bodyshots = 0u32;
    let mut has_bodyshots = false;
    let mut sum_legshots = 0u32;
    let mut has_legshots = false;
    let mut zoned_headshots = 0u32;
    let mut has_zoned_hits = false;
    let mut hs_kill_num = 0u32;
    let mut hs_kill_den = 0u32;
    let mut shooter_kills = 0u32;
    let mut shooter_deaths = 0u32;
    let mut total_goals_conceded = 0u32;

    for rec in records {
        if is_non_game_or_desktop_app(&rec.game) {
            continue;
        }
        if year_filter.is_some()
            && (rec.ended_at_ms == 0
                || rec.ended_at_ms < year_start_ms
                || rec.ended_at_ms >= year_end_ms)
        {
            continue;
        }
        let rec_game = crate::games::definitions::canonical_game_key(&rec.game);
        if let Some(ref gf) = g_filter {
            if !rec_game.eq_ignore_ascii_case(gf) && !rec.game.eq_ignore_ascii_case(gf) {
                continue;
            }
        }

        summary.total_matches += 1;
        total_dur_secs = total_dur_secs.saturating_add(rec.duration_secs);
        match rec.won {
            Some(true) => summary.wins += 1,
            Some(false) => summary.losses += 1,
            None => {}
        }
        let is_sports = is_sports_or_football_game(&rec_game);
        if is_sports {
            summary.total_goals = summary.total_goals.saturating_add(rec.goals);
            total_goals_conceded = total_goals_conceded.saturating_add(rec.goals_conceded);
            summary.total_saves = summary.total_saves.saturating_add(rec.saves);
            summary.total_assists = summary.total_assists.saturating_add(rec.assists);
        } else {
            summary.total_kills = summary.total_kills.saturating_add(rec.kills);
            summary.total_deaths = summary.total_deaths.saturating_add(rec.deaths);
            summary.total_assists = summary.total_assists.saturating_add(rec.assists);
            shooter_kills = shooter_kills.saturating_add(rec.kills);
            shooter_deaths = shooter_deaths.saturating_add(rec.deaths);
            summary.total_headshots = summary.total_headshots.saturating_add(rec.headshots);
            if rec.bodyshots.is_none() && rec.legshots.is_none() && rec.kills > 0 && rec.headshots <= rec.kills {
                hs_kill_num = hs_kill_num.saturating_add(rec.headshots);
                hs_kill_den = hs_kill_den.saturating_add(rec.kills);
            }
            if let (Some(bs), Some(ls)) = (rec.bodyshots, rec.legshots) {
                if rec.headshots.saturating_add(bs).saturating_add(ls) > 0 {
                    zoned_headshots = zoned_headshots.saturating_add(rec.headshots);
                    sum_bodyshots = sum_bodyshots.saturating_add(bs);
                    sum_legshots = sum_legshots.saturating_add(ls);
                    has_bodyshots = true;
                    has_legshots = true;
                    has_zoned_hits = true;
                }
            } else {
                if let Some(bs) = rec.bodyshots {
                    sum_bodyshots = sum_bodyshots.saturating_add(bs);
                    has_bodyshots = true;
                }
                if let Some(ls) = rec.legshots {
                    sum_legshots = sum_legshots.saturating_add(ls);
                    has_legshots = true;
                }
            }
        }
        summary.total_aces = summary.total_aces.saturating_add(rec.aces);
        summary.total_clutches = summary.total_clutches.saturating_add(rec.clutches);
        summary.total_multikills = summary.total_multikills.saturating_add(rec.multikills);
        summary.total_mvps = summary.total_mvps.saturating_add(rec.mvps);

        let impact = if is_sports { rec.goals } else { rec.kills };
        if impact > summary.peak_kills_in_match
            || (impact == summary.peak_kills_in_match && summary.best_match_map.is_none())
        {
            summary.peak_kills_in_match = impact;
            summary.best_match_kills = impact;
            if !rec.map.is_empty() {
                summary.best_match_map = Some(rec.map.clone());
            }
        }

        let gp = game_playtime.entry(rec_game).or_insert((0, 0));
        gp.0 = gp.0.saturating_add(rec.duration_secs);
        gp.1 = gp.1.saturating_add(1);

        let map_trim = rec.map.trim();
        if !map_trim.is_empty()
            && !map_trim.eq_ignore_ascii_case("unknown")
            && !map_trim.eq_ignore_ascii_case("standard")
        {
            *map_counts.entry(map_trim.to_string()).or_insert(0) += 1;
        }
        if let Some(ref hero) = rec.hero_or_team {
            let cleaned = clean_hero_display_name(&rec.game, hero);
            if !cleaned.is_empty() {
                let entry = char_stats.entry(cleaned).or_insert((0, 0, 0));
                entry.0 += 1;
                if rec.won == Some(true) {
                    entry.1 += 1;
                }
                entry.2 = entry.2.max(rec.ended_at_ms);
            }
        }
        if let Some(ref weap) = rec.favorite_weapon {
            let cleaned_w = clean_weapon_display_name(weap);
            if !cleaned_w.is_empty() {
                *weapon_counts.entry(cleaned_w).or_insert(0) += 1;
            }
        }
        if let Some(ref pid) = rec.player_identity {
            let t = pid.trim();
            if !t.is_empty() {
                *identity_counts.entry(t.to_string()).or_insert(0) += 1;
            }
        }
    }

    summary.total_hours = ((total_dur_secs as f64) / 3600.0 * 10.0).round() / 10.0;
    summary.win_rate_pct = compute_win_rate(summary.wins, summary.losses);
    summary.kd_ratio = if shooter_kills > 0 || shooter_deaths > 0 {
        compute_kd(shooter_kills, shooter_deaths)
    } else if summary.total_goals > 0 || total_goals_conceded > 0 {
        compute_kd(summary.total_goals, total_goals_conceded)
    } else {
        0.0
    };
    summary.total_bodyshots = has_bodyshots.then_some(sum_bodyshots);
    summary.total_legshots = has_legshots.then_some(sum_legshots);
    let hits = compute_hit_percentages(
        if has_zoned_hits {
            Some(zoned_headshots)
        } else {
            (has_bodyshots && has_legshots).then_some(summary.total_headshots)
        },
        summary.total_bodyshots,
        summary.total_legshots,
    );
    summary.headshot_pct = hits.headshot_pct;
    summary.bodyshot_pct = hits.bodyshot_pct;
    summary.legshot_pct = hits.legshot_pct;
    summary.headshot_kill_pct = compute_headshot_kill_percentage(hs_kill_num, hs_kill_den);

    summary.top_game = game_playtime
        .into_iter()
        .max_by(|a, b| {
            a.1 .0
                .cmp(&b.1 .0)
                .then_with(|| a.1 .1.cmp(&b.1 .1))
                .then_with(|| b.0.cmp(&a.0))
        })
        .map(|(g, _)| g);

    if g_filter.is_none() {
        if let Some(ref tg) = summary.top_game {
            summary.top_character_label = role_column_label_for_game(tg).to_string();
        }
    }

    let has_non_side_hero = char_stats.keys().any(|k| !is_side_only_token(k));
    summary.top_character_name = char_stats
        .into_iter()
        .filter(|(k, _)| {
            !has_non_side_hero || g_filter.as_deref() == Some("cs2") || !is_side_only_token(k)
        })
        .max_by(|a, b| {
            a.1 .0
                .cmp(&b.1 .0)
                .then_with(|| a.1 .2.cmp(&b.1 .2))
                .then_with(|| a.1 .1.cmp(&b.1 .1))
                .then_with(|| b.0.cmp(&a.0))
        })
        .map(|(c, _)| c);

    summary.favorite_weapon = weapon_counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(w, _)| w);

    summary.favorite_map = map_counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(m, _)| m);

    let effective_game_for_id = g_filter
        .as_deref()
        .or(summary.top_game.as_deref())
        .unwrap_or("all");
    summary.player_identity = identity_counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(id, _)| id)
        .or_else(|| resolve_identity_for_game(effective_game_for_id, &identities));

    let genre = crate::games::definitions::genre_template_for_game(effective_game_for_id);
    let (title, sub) = if summary.total_matches == 0 {
        (
            "No Verified Matches Recorded Yet".to_string(),
            "Play with Clotch running or click Sync All Games to pull verified match telemetry."
                .to_string(),
        )
    } else if matches!(genre, crate::games::definitions::GameGenreTemplate::Sports) {
        (
            format!(
                "{} Verified Sports Matches · {:.1}h Played",
                summary.total_matches, summary.total_hours
            ),
            format!(
                "{} Goals · {} Saves · {} Assists ({:.1}% Win Rate)",
                summary.total_goals,
                summary.total_saves,
                summary.total_assists,
                summary.win_rate_pct
            ),
        )
    } else if matches!(genre, crate::games::definitions::GameGenreTemplate::Moba) {
        (
            format!(
                "{} Verified MOBA Matches · {:.1}h Played",
                summary.total_matches, summary.total_hours
            ),
            format!(
                "{} Kills · {} Assists · {} Deaths ({:.1}% Win Rate)",
                summary.total_kills,
                summary.total_assists,
                summary.total_deaths,
                summary.win_rate_pct
            ),
        )
    } else {
        (
            format!(
                "{} Verified Matches · {:.1}h Recorded",
                summary.total_matches, summary.total_hours
            ),
            format!(
                "{} Kills · {} Deaths · {} Clutches · {} Aces ({:.1}% Win Rate)",
                summary.total_kills,
                summary.total_deaths,
                summary.total_clutches,
                summary.total_aces,
                summary.win_rate_pct
            ),
        )
    };
    summary.playstyle_title = title;
    summary.playstyle_subtitle = sub;

    summary
}

pub fn compute_data_driven_clip_stats(
    clips: &[crate::clips::ClipItem],
    matches: &[MatchStatsRecord],
    game_filter: Option<&str>,
    window_days: u32,
    now_secs: u64,
) -> super::models::ClipStatsBreakdown {
    use crate::clips::CanonicalHighlightKind;
    use crate::games::definitions::{canonical_game_key, GameCategory, StatEvalFormula};
    use super::models::{ClipStatsBreakdown, EvaluatedStatDescriptor, StatDataSource};

    let g_filter = game_filter
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("all")
                && !s.eq_ignore_ascii_case("all games")
                && !s.eq_ignore_ascii_case("all played games")
        })
        .map(canonical_game_key);

    let window_secs = if window_days == 0 {
        u64::MAX
    } else {
        (window_days as u64).saturating_mul(86_400)
    };
    let cutoff_secs = if window_days == 0 {
        0
    } else {
        now_secs.saturating_sub(window_secs)
    };
    let prev_cutoff_secs = if window_days == 0 {
        0
    } else {
        cutoff_secs.saturating_sub(window_secs)
    };

    let filtered_clips: Vec<&crate::clips::ClipItem> = clips
        .iter()
        .filter(|c| {
            if is_non_game_or_desktop_app(&c.game) {
                return false;
            }
            if c.mtime_secs < cutoff_secs {
                return false;
            }
            if let Some(ref gf) = g_filter {
                canonical_game_key(&c.game) == *gf
            } else {
                true
            }
        })
        .collect();

    let prev_clips: Vec<&crate::clips::ClipItem> = if window_days > 0 {
        clips
            .iter()
            .filter(|c| {
                if is_non_game_or_desktop_app(&c.game) {
                    return false;
                }
                if c.mtime_secs < prev_cutoff_secs || c.mtime_secs >= cutoff_secs {
                    return false;
                }
                if let Some(ref gf) = g_filter {
                    canonical_game_key(&c.game) == *gf
                } else {
                    true
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let cutoff_ms = cutoff_secs.saturating_mul(1000);
    let filtered_matches: Vec<&MatchStatsRecord> = matches
        .iter()
        .filter(|m| {
            if is_non_game_or_desktop_app(&m.game) || m.ended_at_ms < cutoff_ms {
                return false;
            }
            if let Some(ref gf) = g_filter {
                canonical_game_key(&m.game) == *gf
            } else {
                true
            }
        })
        .collect();

    let mut per_map: HashMap<String, u32> = HashMap::new();
    let mut per_weapon_or_hero: HashMap<String, u32> = HashMap::new();
    let mut per_weapon: HashMap<String, u32> = HashMap::new();
    let mut per_hero: HashMap<String, u32> = HashMap::new();
    let mut per_mode: HashMap<String, u32> = HashMap::new();
    let mut personal_bests: HashMap<String, u32> = HashMap::new();

    for c in &filtered_clips {
        let mp = c.map.trim();
        if !mp.is_empty() && !mp.eq_ignore_ascii_case("unknown") {
            *per_map.entry(mp.to_string()).or_insert(0) += 1;
        }
        let md = normalize_game_mode(&c.game, &c.mode);
        if !md.is_empty() {
            *per_mode.entry(md).or_insert(0) += 1;
        }
        let wp_clean = clean_weapon_display_name(&c.weapon);
        if !wp_clean.is_empty() {
            *per_weapon.entry(wp_clean.clone()).or_insert(0) += 1;
            *per_weapon_or_hero.entry(wp_clean).or_insert(0) += 1;
        } else {
            let hc = clean_hero_display_name(&c.game, &c.weapon);
            if !hc.is_empty() {
                *per_hero.entry(hc.clone()).or_insert(0) += 1;
                *per_weapon_or_hero.entry(hc).or_insert(0) += 1;
            }
        }
        let k = c.kills.unwrap_or(0);
        let pb_k = personal_bests.entry("max_clip_kills".to_string()).or_insert(0);
        if k > *pb_k {
            *pb_k = k;
        }
    }

    for m in &filtered_matches {
        let mp = m.map.trim();
        if !mp.is_empty() && !mp.eq_ignore_ascii_case("unknown") {
            *per_map.entry(mp.to_string()).or_insert(0) += 1;
        }
        let md = normalize_game_mode(&m.game, &m.mode);
        if !md.is_empty() {
            *per_mode.entry(md).or_insert(0) += 1;
        }
        if let Some(ref h) = m.hero_or_team {
            let hc = clean_hero_display_name(&m.game, h);
            if !hc.is_empty() {
                *per_hero.entry(hc.clone()).or_insert(0) += 1;
                *per_weapon_or_hero.entry(hc).or_insert(0) += 1;
            }
        }
        if let Some(ref w) = m.favorite_weapon {
            let wc = clean_weapon_display_name(w);
            if !wc.is_empty() {
                *per_weapon.entry(wc.clone()).or_insert(0) += 1;
                *per_weapon_or_hero.entry(wc).or_insert(0) += 1;
            }
        }
        let pb_mk = personal_bests.entry("max_match_kills".to_string()).or_insert(0);
        if m.kills > *pb_mk {
            *pb_mk = m.kills;
        }
        let pb_mg = personal_bests.entry("max_match_goals".to_string()).or_insert(0);
        if m.goals > *pb_mg {
            *pb_mg = m.goals;
        }
    }

    let mut sorted_mtimes: Vec<u64> = filtered_clips.iter().map(|c| c.mtime_secs).collect();
    sorted_mtimes.sort_unstable();
    let mut per_session_counts: Vec<u32> = Vec::new();
    let mut last_ts: Option<u64> = None;
    for ts in sorted_mtimes {
        if let Some(prev) = last_ts {
            if ts.saturating_sub(prev) <= 5400 {
                if let Some(last_cnt) = per_session_counts.last_mut() {
                    *last_cnt += 1;
                }
            } else {
                per_session_counts.push(1);
            }
        } else {
            per_session_counts.push(1);
        }
        last_ts = Some(ts);
    }

    let non_synthesized_matches: Vec<&MatchStatsRecord> = filtered_matches
        .iter()
        .copied()
        .filter(|m| !m.match_id.starts_with("clip_session_"))
        .collect();

    let unlinked_clips: Vec<&crate::clips::ClipItem> = if non_synthesized_matches.is_empty() {
        filtered_clips.clone()
    } else {
        Vec::new()
    };

    let data_source = match (!non_synthesized_matches.is_empty(), !filtered_clips.is_empty()) {
        (true, true) => StatDataSource::MatchAndClipsReconciled,
        (true, false) => StatDataSource::MatchTelemetryOnly,
        (false, _) => StatDataSource::ClipHighlightsOnly,
    };

    let active_game_key = g_filter.clone().unwrap_or_else(|| {
        filtered_matches
            .first()
            .map(|m| canonical_game_key(&m.game))
            .or_else(|| filtered_clips.first().map(|c| canonical_game_key(&c.game)))
            .unwrap_or_else(|| "valorant".to_string())
    });

    let schemas = crate::games::definitions::stat_schemas_for_game(&active_game_key);

    let count_clip_matches = |pool: &[&crate::clips::ClipItem],
                              event_kinds: &[&str],
                              hl_kinds: &[CanonicalHighlightKind]|
     -> f64 {
        let mut sum = 0.0;
        for cl in pool {
            let mut ev_hits = 0u32;
            for ev in &cl.events {
                let ek = ev.kind.to_lowercase();
                if event_kinds.iter().any(|k| ek == *k) {
                    ev_hits += 1;
                }
            }
            if ev_hits > 0 {
                if event_kinds.contains(&"player.kill") || event_kinds.contains(&"champion_kill") {
                    sum += cl.kills.unwrap_or(ev_hits).max(ev_hits) as f64;
                } else {
                    sum += ev_hits as f64;
                }
            } else if hl_kinds.contains(&cl.primary_highlight) {
                if event_kinds.contains(&"player.kill") || event_kinds.contains(&"champion_kill") {
                    sum += cl.kills.unwrap_or(1).max(1) as f64;
                } else {
                    sum += 1.0;
                }
            } else if (event_kinds.contains(&"player.kill")
                || event_kinds.contains(&"champion_kill"))
                && cl.kills.unwrap_or(0) > 0
            {
                sum += cl.kills.unwrap_or(0) as f64;
            }
        }
        sum
    };

    let eval_match_metric = |id: &str, pool: &[&MatchStatsRecord]| -> f64 {
        match id {
            "kills" | "eliminations" => pool.iter().map(|m| m.kills as f64).sum(),
            "takedowns" => pool.iter().map(|m| (m.kills + m.assists) as f64).sum(),
            "aces" | "pentakills" | "hat_tricks" => pool.iter().map(|m| m.aces as f64).sum(),
            "clutches" | "victory_royales" | "squad_wipes" => {
                pool.iter().map(|m| m.clutches as f64).sum()
            }
            "multikills" => pool.iter().map(|m| m.multikills as f64).sum(),
            "goals" => pool.iter().map(|m| m.goals as f64).sum(),
            "saves" => pool.iter().map(|m| m.saves as f64).sum(),
            "objectives" => pool.iter().map(|m| m.objectives as f64).sum(),
            "mvps" => pool.iter().map(|m| m.mvps as f64).sum(),
            _ => 0.0,
        }
    };

    let mut descriptors = Vec::new();
    for schema in schemas {
        let val = match schema.formula {
            StatEvalFormula::CountEvents => {
                let m_val = eval_match_metric(schema.id, &non_synthesized_matches);
                let c_val =
                    count_clip_matches(&unlinked_clips, schema.event_kinds, schema.highlight_kinds);
                m_val + c_val
            }
            StatEvalFormula::SumField(field) => {
                if field == "kills" {
                    let m_val = eval_match_metric(schema.id, &non_synthesized_matches);
                    let c_val = count_clip_matches(
                        &unlinked_clips,
                        schema.event_kinds,
                        schema.highlight_kinds,
                    );
                    m_val + c_val
                } else {
                    count_clip_matches(&unlinked_clips, schema.event_kinds, schema.highlight_kinds)
                }
            }
            StatEvalFormula::MaxField(field) => {
                if field == "kills" {
                    let m_max = filtered_matches.iter().map(|m| m.kills).max().unwrap_or(0);
                    let c_max = filtered_clips
                        .iter()
                        .map(|c| c.kills.unwrap_or(0))
                        .max()
                        .unwrap_or(0);
                    m_max.max(c_max) as f64
                } else {
                    0.0
                }
            }
            StatEvalFormula::RatePerMinute(field) => {
                let total_k = if field == "kills" {
                    eval_match_metric("kills", &non_synthesized_matches)
                        + count_clip_matches(
                            &unlinked_clips,
                            schema.event_kinds,
                            schema.highlight_kinds,
                        )
                } else {
                    count_clip_matches(&unlinked_clips, schema.event_kinds, schema.highlight_kinds)
                };
                let dur_secs: f64 = non_synthesized_matches
                    .iter()
                    .map(|m| m.duration_secs as f64)
                    .sum::<f64>()
                    + unlinked_clips.iter().map(|c| c.duration_secs).sum::<f64>();
                let mins = (dur_secs / 60.0).max(1.0);
                ((total_k / mins) * 100.0).round() / 100.0
            }
            StatEvalFormula::RatioPercent {
                numerator_kind,
                denominator_kind,
            } => {
                let m_num: f64 = non_synthesized_matches.iter().map(|m| m.headshots as f64).sum();
                let m_den: f64 = non_synthesized_matches.iter().map(|m| m.kills as f64).sum();
                let c_num = count_clip_matches(&unlinked_clips, &[numerator_kind], &[]);
                let c_den = count_clip_matches(
                    &unlinked_clips,
                    &[denominator_kind],
                    &[
                        CanonicalHighlightKind::Kill,
                        CanonicalHighlightKind::Multikill,
                        CanonicalHighlightKind::Ace,
                    ],
                );
                let tot_den = m_den + c_den;
                if tot_den <= 0.0 {
                    0.0
                } else {
                    (((m_num + c_num).min(tot_den) / tot_den) * 1000.0).round() / 10.0
                }
            }
        };

        let formatted = match schema.unit_suffix {
            "%" => format!("{val:.1}%"),
            "/m" => format!("{val:.2}/m"),
            _ => format!("{}", val.round() as i64),
        };

        descriptors.push(EvaluatedStatDescriptor {
            id: schema.id.to_string(),
            label: schema.label.to_string(),
            value: val,
            formatted,
            source: data_source,
        });
    }

    let trend_delta_pct = if window_days > 0 && !prev_clips.is_empty() {
        let cur_total = filtered_clips.len() as f64;
        let prev_total = prev_clips.len() as f64;
        if prev_total >= 5.0 {
            let raw_pct = (((cur_total - prev_total) / prev_total) * 1000.0).round() / 10.0;
            Some(raw_pct.clamp(-100.0, 999.0))
        } else {
            None
        }
    } else {
        None
    };

    let _ = GameCategory::TacticalShooter;

    let total_clips = filtered_clips.len() as u32;
    let total_duration_secs: f64 = filtered_clips.iter().map(|c| c.duration_secs).sum();
    let genre = crate::games::definitions::genre_for_game(&active_game_key);

    ClipStatsBreakdown {
        game: active_game_key,
        genre,
        window_days,
        data_source,
        clip_count: total_clips,
        total_clips,
        total_duration_secs,
        match_count: filtered_matches.len() as u32,
        descriptors,
        per_map,
        per_weapon_or_hero,
        per_weapon,
        per_hero,
        per_mode,
        per_session_counts,
        personal_bests,
        trend_delta_pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_wrapped_separates_headshot_kill_pct_from_zoned_hit_accuracy() {
        let rec = MatchStatsRecord {
            match_id: "cs2_1".to_string(),
            game: "cs2".to_string(),
            map: "Mirage".to_string(),
            mode: "Competitive".to_string(),
            hero_or_team: None,
            started_at_ms: 1_770_000_000_000,
            ended_at_ms: 1_770_001_800_000,
            duration_secs: 1800,
            kills: 20,
            deaths: 10,
            assists: 3,
            headshots: 10,
            bodyshots: None,
            legshots: None,
            damage_dealt: None,
            combat_score: None,
            shots_fired: None,
            favorite_weapon: Some("AK-47".to_string()),
            player_identity: Some("PlayerOne".to_string()),
            rank_or_tier: None,
            multikills: 2,
            aces: 1,
            clutches: 1,
            mvps: 3,
            goals: 0,
            goals_conceded: 0,
            saves: 0,
            objectives: 2,
            won: Some(true),
            score_for: Some(13),
            score_against: Some(7),
            kd_ratio: 2.0,
            headshot_kill_pct: Some(50.0),
            rounds_played: None,
            score_kind: ScoreKind::Unknown,
            acs: None,
            acs_source: AcsSource::Unavailable,
        };
        let wrapped = compute_year_wrapped(&[rec], Some(2026), Some("cs2"));
        assert_eq!(wrapped.headshot_pct, None);
        assert_eq!(wrapped.bodyshot_pct, None);
        assert_eq!(wrapped.legshot_pct, None);
        assert_eq!(wrapped.headshot_kill_pct, Some(50.0));
    }
}