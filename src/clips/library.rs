#![allow(dead_code, unused_imports)]
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::metadata::{
    compute_stable_clip_id, enforce_thumbnail_disk_quota, load_versioned_clip_index,
    migrate_or_read_clip_sidecar, persist_clip_sidecar, resolve_cache_dir,
    resolve_clip_meta_cache_dir, resolve_clip_sidecar_path, resolve_clips_index_path,
    resolve_filmstrips_cache_dir, resolve_icons_cache_dir, resolve_library_dir,
    resolve_thumb_cache_path, resolve_thumbs_cache_dir, resolve_tmp_dir,
    resolve_waveforms_cache_dir, sanitize_clip_metadata_fields, sanitize_stem_id, save_clip_index,
    save_clip_sidecar, CachedClipIndexEntry, CanonicalHighlightKind, ClipEventMarker, ClipItem,
    ClipSidecarMeta, ClipStemSidecarEntry, DEFAULT_THUMB_CACHE_QUOTA_BYTES,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageBreakdown {
    pub videos_bytes: u64,
    pub video_count: usize,
    pub library_index_bytes: u64,
    pub thumbs_cache_bytes: u64,
    pub waveforms_cache_bytes: u64,
    pub filmstrips_cache_bytes: u64,
    pub icons_cache_bytes: u64,
    pub tmp_bytes: u64,
}

impl StorageBreakdown {
    pub fn total_cache_bytes(&self) -> u64 {
        self.thumbs_cache_bytes
            .saturating_add(self.waveforms_cache_bytes)
            .saturating_add(self.filmstrips_cache_bytes)
            .saturating_add(self.icons_cache_bytes)
            .saturating_add(self.tmp_bytes)
    }

    pub fn total_bytes(&self) -> u64 {
        self.videos_bytes
            .saturating_add(self.library_index_bytes)
            .saturating_add(self.total_cache_bytes())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanReconcileReport {
    pub removed_index_entries: usize,
    pub removed_meta_files: usize,
    pub removed_thumb_files: usize,
    pub removed_tmp_files: usize,
    pub freed_bytes: u64,
}

impl ClipItem {
    pub fn is_highlight(&self) -> bool {
        is_highlight_clip_item(self)
    }
}

pub fn is_highlight_clip_item(clip: &ClipItem) -> bool {
    if clip.primary_highlight.is_highlight() {
        return true;
    }
    if CanonicalHighlightKind::from_event_kind_with_kills(&clip.tag, clip.kills.unwrap_or(0))
        .is_highlight()
    {
        return true;
    }
    if clip
        .tags
        .iter()
        .any(|t| CanonicalHighlightKind::from_event_kind(t).is_highlight())
    {
        return true;
    }
    if clip
        .events
        .iter()
        .any(|ev| ev.canonical_kind().is_highlight())
    {
        return true;
    }
    clip.kills.unwrap_or(0) > 0
}

pub fn scan_clips_directory_worker(clips_dir: &Path) -> Vec<ClipItem> {
    crate::recorder::priority::set_low_priority();
    let envelope = load_versioned_clip_index();
    let initial_index_len = envelope.entries.len();
    let mut cached_index: HashMap<String, CachedClipIndexEntry> = envelope
        .entries
        .into_iter()
        .map(|e| (e.path_str.clone(), e))
        .collect();

    let mut search_roots: Vec<PathBuf> = Vec::new();
    search_roots.push(clips_dir.to_path_buf());
    if let Some(parent) = clips_dir.parent() {
        if parent
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("ClotchClips"))
            .unwrap_or(false)
            && !search_roots.iter().any(|r| r == parent)
        {
            search_roots.push(parent.to_path_buf());
        }
    }

    let mut raw_paths: Vec<PathBuf> = Vec::new();
    for root in &search_roots {
        collect_video_files_recursive(root, 0, &mut raw_paths);
    }
    for key in cached_index.keys() {
        let p = PathBuf::from(key);
        if p.exists() {
            raw_paths.push(p);
        }
    }

    let thumbs_dir = resolve_thumbs_cache_dir();
    let _ = enforce_thumbnail_disk_quota(&thumbs_dir, DEFAULT_THUMB_CACHE_QUOTA_BYTES);

    let mut discovered: Vec<ClipItem> = Vec::with_capacity(raw_paths.len());
    let mut updated_index: HashMap<String, CachedClipIndexEntry> =
        HashMap::with_capacity(raw_paths.len());
    let mut seen_ids: HashSet<u64> = HashSet::with_capacity(raw_paths.len());

    for path in raw_paths {
        let cid = compute_stable_clip_id(&path);
        if !seen_ids.insert(cid) {
            continue;
        }
        if let Some(item) = build_clip_item_from_path(&path, &thumbs_dir, &mut cached_index) {
            let key = path.to_string_lossy().to_string();
            if let Some(entry) = cached_index.get(&key) {
                updated_index.insert(key, entry.clone());
            }
            discovered.push(item);
        }
    }

    let entries_vec: Vec<CachedClipIndexEntry> = updated_index.into_values().collect();
    let _ = save_clip_index(&entries_vec);

    discovered.sort_by(|a, b| b.mtime_secs.cmp(&a.mtime_secs));
    discovered
}

pub fn build_clip_item_from_path(
    path: &Path,
    thumbs_dir: &Path,
    index_map: &mut HashMap<String, CachedClipIndexEntry>,
) -> Option<ClipItem> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(not(test))]
    if meta.len() < 4096 {
        return None;
    }
    let file_size_bytes = meta.len();
    if file_size_bytes == 0 {
        return None;
    }
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let clip_id = compute_stable_clip_id(path);
    let _ = thumbs_dir;
    let thumb_path = resolve_thumb_cache_path(path, mtime_secs);
    let path_key = path.to_string_lossy().to_string();

    if !path.with_extension("json").exists() {
        if let Some(hit) = index_map.get(&path_key) {
            if hit.file_size_bytes == file_size_bytes
                && hit.mtime_secs == mtime_secs
                && hit.duration_secs > 0.1
            {
                let dur_secs = hit.duration_secs.max(1.0);
                let mut display_title = hit.display_title.clone();
                let mut map = hit.map.clone();
                let mut mode = hit.mode.clone();
                let mut weapon = hit.weapon.clone();
                let mut kills = hit.kills;
                let mut tag = hit.tag.clone();
                let mut primary_highlight = hit.primary_highlight;
                sanitize_clip_metadata_fields(
                    &hit.game,
                    &mut map,
                    &mut mode,
                    &mut weapon,
                    &mut kills,
                    &mut tag,
                    &mut primary_highlight,
                    &mut display_title,
                    &hit.events,
                );
                return Some(ClipItem {
                    id: clip_id,
                    display_title,
                    game: hit.game.clone(),
                    tag,
                    map,
                    mode,
                    weapon,
                    kills,
                    date_label: format_relative_mtime(mtime_secs),
                    duration_secs: dur_secs,
                    duration_label: format_mm_ss(dur_secs),
                    favorite: hit.favorite,
                    has_separate_stems: hit.has_separate_stems,
                    file_path: path.to_path_buf(),
                    thumb_path,
                    mtime_secs,
                    is_pending: false,
                    stem_names: hit.stem_names.clone(),
                    stem_sample_rates: hit.stem_sample_rates.clone(),
                    stems: hit.stems.clone(),
                    stem_fallback_reason: hit.stem_fallback_reason.clone(),
                    primary_highlight,
                    tags: hit.tags.clone(),
                    events: hit.events.clone(),
                });
            }
        }
    }

    let sidecar_path = resolve_clip_sidecar_path(path);
    let sidecar_opt: Option<ClipSidecarMeta> = migrate_or_read_clip_sidecar(path);
    let cached_hit = index_map.get(&path_key).filter(|e| {
        e.file_size_bytes == file_size_bytes && e.mtime_secs == mtime_secs && e.duration_secs > 0.1
    });

    let (dur_secs, has_stems) = if let Some(ref sc) = sidecar_opt {
        if let (Some(d), Some(st)) = (sc.duration_secs, sc.effective_has_separated_stems()) {
            (d.max(1.0), st)
        } else if let Some(hit) = cached_hit {
            (hit.duration_secs, hit.has_separate_stems)
        } else {
            probe_duration_and_stems(path)
        }
    } else if let Some(hit) = cached_hit {
        (hit.duration_secs, hit.has_separate_stems)
    } else {
        probe_duration_and_stems(path)
    };

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Clip");
    let parent_folder = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let (parsed_game, parsed_tag) = parse_legacy_filename_tokens(stem, parent_folder);
    let date_label = format_relative_mtime(mtime_secs);
    let clock_label = format_local_date_time(mtime_secs);

    let (
        display_title,
        game,
        tag,
        map,
        mode,
        weapon,
        kills,
        favorite,
        sc_stems,
        sc_stem_names,
        sc_rates,
        sc_fallback,
        primary_highlight,
        tags_vec,
        events_vec,
        keyframes_ms,
        vid_w,
        vid_h,
        vid_fps,
        vid_codec,
        aud_codec,
    ) = if let Some(sc) = sidecar_opt {
        let resolved_stems = sc.resolved_stems();
        let sc_best = sc.highest_highlight_kind();
        let parsed_best =
            CanonicalHighlightKind::from_event_kind_with_kills(&parsed_tag, sc.kills.unwrap_or(0));
        let best_hl = if sc_best >= parsed_best {
            sc_best
        } else {
            parsed_best
        };
        let g = if sc.game.trim().is_empty() {
            parsed_game
        } else {
            sc.game
        };
        let t = if best_hl.is_highlight() {
            best_hl.as_str().to_string()
        } else if !sc.tag.trim().is_empty()
            && !sc.tag.eq_ignore_ascii_case("replay")
            && !sc.tag.eq_ignore_ascii_case("clip")
        {
            sc.tag
        } else if parsed_tag.eq_ignore_ascii_case("Discord") || parsed_tag.eq_ignore_ascii_case("Edited") {
            parsed_tag.clone()
        } else {
            "manual".to_string()
        };
        let m = if sc.map.trim().is_empty() {
            detect_known_map_in_text(&sc.display_title)
                .or_else(|| detect_known_map_in_text(stem))
                .unwrap_or("")
                .to_string()
        } else {
            sc.map
        };
        let title = if sc.display_title.trim().is_empty() {
            let pretty_t = best_hl.display_tag();
            if m.is_empty() {
                format!("{g} {pretty_t}, {clock_label}")
            } else {
                format!("{g} {pretty_t} on {m}, {clock_label}")
            }
        } else {
            sc.display_title
        };
        let prim = sc.primary_highlight.unwrap_or(best_hl).max(best_hl);
        let mut t_list = sc.tags;
        if !t_list.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
            t_list.insert(0, t.clone());
        }
        if prim.is_highlight() && !t_list.iter().any(|x| x.eq_ignore_ascii_case("highlight")) {
            t_list.push("highlight".to_string());
        }
        (
            title,
            g,
            t,
            m,
            sc.mode,
            sc.weapon,
            sc.kills,
            sc.favorite,
            resolved_stems,
            sc.stem_names,
            sc.stem_sample_rates,
            sc.stem_fallback_reason,
            prim,
            t_list,
            sc.events,
            sc.keyframe_timestamps_ms,
            sc.video_width,
            sc.video_height,
            sc.video_fps,
            sc.video_codec,
            sc.audio_codec,
        )
    } else {
        let m = detect_known_map_in_text(stem).unwrap_or("").to_string();
        let best_hl = CanonicalHighlightKind::from_event_kind(&parsed_tag);
        let canon_t = if best_hl.is_highlight() {
            best_hl.as_str().to_string()
        } else if parsed_tag.eq_ignore_ascii_case("Discord") || parsed_tag.eq_ignore_ascii_case("Edited") {
            parsed_tag.clone()
        } else {
            best_hl.as_str().to_string()
        };
        let pretty_t = if parsed_tag.eq_ignore_ascii_case("Discord") {
            "Discord"
        } else if parsed_tag.eq_ignore_ascii_case("Edited") {
            "Edited"
        } else {
            best_hl.display_tag()
        };
        let default_title = if m.is_empty() {
            format!("{parsed_game} {pretty_t}, {clock_label}")
        } else {
            format!("{parsed_game} {pretty_t} on {m}, {clock_label}")
        };
        let mut tags = vec![canon_t.clone()];
        if best_hl.is_highlight() {
            tags.push("highlight".to_string());
        }
        (
            default_title,
            parsed_game,
            canon_t,
            m,
            String::new(),
            String::new(),
            None,
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            best_hl,
            tags,
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            None,
            None,
        )
    };

    let mut stems = if has_stems { sc_stems } else { Vec::new() };
    if has_stems && stems.is_empty() {
        if let Some(hit) = cached_hit {
            if !hit.stems.is_empty() {
                stems = hit.stems.clone();
            }
        }
    }
    if has_stems && stems.is_empty() {
        if let Ok(probed) = crate::editor::probe_clip(path) {
            if !probed.stems.is_empty() {
                stems = probed.stems;
            } else if probed.audio_tracks.len() > 1 {
                stems = probed
                    .audio_tracks
                    .iter()
                    .skip(1)
                    .map(|t| {
                        let id = sanitize_stem_id(&t.label);
                        ClipStemSidecarEntry {
                            id: id.clone(),
                            executable: format!("{id}.exe"),
                            display_name: t.label.clone(),
                            icon_path: None,
                        }
                    })
                    .collect();
            }
        }
    }

    let effective_has_stems = has_stems && !stems.is_empty();
    let stem_names = if !sc_stem_names.is_empty() && effective_has_stems {
        sc_stem_names
    } else if effective_has_stems {
        let mut names = Vec::with_capacity(stems.len() + 1);
        names.push("Master".to_string());
        for s in &stems {
            names.push(s.display_name.clone());
        }
        names
    } else {
        vec!["Master".to_string()]
    };

    let stem_sample_rates = if !sc_rates.is_empty() && effective_has_stems {
        sc_rates
    } else {
        vec![48_000; stem_names.len().max(1)]
    };

    index_map.insert(
        path_key.clone(),
        CachedClipIndexEntry {
            path_str: path_key,
            file_size_bytes,
            mtime_secs,
            duration_secs: dur_secs,
            has_separate_stems: effective_has_stems,
            display_title: display_title.clone(),
            game: game.clone(),
            tag: tag.clone(),
            map: map.clone(),
            mode: mode.clone(),
            weapon: weapon.clone(),
            kills,
            favorite,
            stem_names: stem_names.clone(),
            stem_sample_rates: stem_sample_rates.clone(),
            stems: stems.clone(),
            stem_fallback_reason: sc_fallback.clone(),
            primary_highlight,
            tags: tags_vec.clone(),
            events: events_vec.clone(),
            keyframe_timestamps_ms: keyframes_ms,
            video_width: vid_w,
            video_height: vid_h,
            video_fps: vid_fps,
            video_codec: vid_codec,
            audio_codec: aud_codec,
        },
    );

    let item = ClipItem {
        id: clip_id,
        display_title,
        game,
        tag,
        map,
        mode,
        weapon,
        kills,
        date_label,
        duration_secs: dur_secs,
        duration_label: format_mm_ss(dur_secs),
        favorite,
        has_separate_stems: effective_has_stems,
        file_path: path.to_path_buf(),
        thumb_path,
        mtime_secs,
        is_pending: false,
        stem_names,
        stem_sample_rates,
        stems,
        stem_fallback_reason: sc_fallback,
        primary_highlight,
        tags: tags_vec,
        events: events_vec,
    };

    if !sidecar_path.exists() {
        persist_clip_sidecar(&item);
    }

    Some(item)
}

pub fn rename_clip_transactional(video_path: &Path, new_title_or_stem: &str) -> io::Result<PathBuf> {
    if !video_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "source video does not exist",
        ));
    }
    let ext = video_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4");
    let mut clean_stem = String::with_capacity(new_title_or_stem.len());
    for ch in new_title_or_stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == ' ' {
            clean_stem.push(if ch == ' ' { '_' } else { ch });
        }
    }
    let clean_stem = clean_stem.trim_matches('_');
    if clean_stem.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "new filename stem is empty after sanitization",
        ));
    }
    let parent = video_path.parent().unwrap_or_else(|| Path::new("."));
    let target_path = parent.join(format!("{clean_stem}.{ext}"));
    if target_path == video_path {
        return Ok(target_path);
    }
    move_or_rename_clip_internal(video_path, &target_path, Some(new_title_or_stem))
}

pub fn move_clip_transactional(video_path: &Path, target_dir: &Path) -> io::Result<PathBuf> {
    if !video_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "source video does not exist",
        ));
    }
    std::fs::create_dir_all(target_dir)?;
    let fname = video_path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid file name"))?;
    let target_path = target_dir.join(fname);
    if target_path == video_path {
        return Ok(target_path);
    }
    move_or_rename_clip_internal(video_path, &target_path, None)
}

fn move_or_rename_clip_internal(
    old_path: &Path,
    new_path: &Path,
    override_title: Option<&str>,
) -> io::Result<PathBuf> {
    let old_meta = migrate_or_read_clip_sidecar(old_path);
    let old_sidecar_path = resolve_clip_sidecar_path(old_path);
    let old_mtime = std::fs::metadata(old_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let old_thumb = resolve_thumb_cache_path(old_path, old_mtime);

    if std::fs::rename(old_path, new_path).is_err() {
        std::fs::copy(old_path, new_path)?;
        let _ = std::fs::remove_file(old_path);
    }

    let new_mtime = std::fs::metadata(new_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(old_mtime);

    if let Some(mut meta) = old_meta {
        if let Some(title) = override_title {
            if !title.trim().is_empty() {
                meta.display_title = title.trim().to_string();
            }
        }
        let _ = save_clip_sidecar(new_path, &meta);
    }
    if old_sidecar_path.exists() && old_sidecar_path != resolve_clip_sidecar_path(new_path) {
        let _ = std::fs::remove_file(&old_sidecar_path);
    }
    let old_legacy = old_path.with_extension("json");
    if old_legacy.exists() {
        let _ = std::fs::remove_file(&old_legacy);
    }

    let new_thumb = resolve_thumb_cache_path(new_path, new_mtime);
    if old_thumb.exists() && old_thumb != new_thumb {
        if std::fs::rename(&old_thumb, &new_thumb).is_err() {
            let _ = std::fs::copy(&old_thumb, &new_thumb);
            let _ = std::fs::remove_file(&old_thumb);
        }
    }

    let mut envelope = load_versioned_clip_index();
    let old_str = old_path.to_string_lossy().to_string();
    let new_str = new_path.to_string_lossy().to_string();
    let mut updated = false;
    for entry in &mut envelope.entries {
        if entry.path_str.eq_ignore_ascii_case(&old_str) {
            entry.path_str = new_str.clone();
            entry.mtime_secs = new_mtime;
            if let Some(title) = override_title {
                if !title.trim().is_empty() {
                    entry.display_title = title.trim().to_string();
                }
            }
            updated = true;
        }
    }
    if updated {
        let _ = save_clip_index(&envelope.entries);
    }
    Ok(new_path.to_path_buf())
}

pub fn delete_clip_transactional(video_path: &Path) -> io::Result<()> {
    let mtime_secs = std::fs::metadata(video_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if video_path.exists() {
        std::fs::remove_file(video_path)?;
    }
    let sidecar_path = resolve_clip_sidecar_path(video_path);
    if sidecar_path.exists() {
        let _ = std::fs::remove_file(&sidecar_path);
    }
    let legacy_json = video_path.with_extension("json");
    if legacy_json.exists() {
        let _ = std::fs::remove_file(&legacy_json);
    }
    let thumb_path = resolve_thumb_cache_path(video_path, mtime_secs);
    if thumb_path.exists() {
        let _ = std::fs::remove_file(&thumb_path);
    }
    let cid_prefix = format!("{:016x}_", compute_stable_clip_id(video_path));
    for dir in [
        resolve_thumbs_cache_dir(),
        resolve_waveforms_cache_dir(),
        resolve_filmstrips_cache_dir(),
    ] {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if let Some(fname) = e.file_name().to_str() {
                    if fname.starts_with(&cid_prefix) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }

    let mut envelope = load_versioned_clip_index();
    let target_str = video_path.to_string_lossy().to_string();
    let before = envelope.entries.len();
    envelope
        .entries
        .retain(|e| !e.path_str.eq_ignore_ascii_case(&target_str));
    if envelope.entries.len() != before {
        let _ = save_clip_index(&envelope.entries);
    }
    Ok(())
}

pub fn reconcile_orphan_cache_and_index(clips_dir: &Path) -> OrphanReconcileReport {
    let mut report = OrphanReconcileReport::default();
    let mut video_paths = Vec::new();
    collect_video_files_recursive(clips_dir, 0, &mut video_paths);

    let mut valid_ids = HashSet::with_capacity(video_paths.len());
    for vp in &video_paths {
        valid_ids.insert(compute_stable_clip_id(vp));
    }

    let mut envelope = load_versioned_clip_index();
    let initial_len = envelope.entries.len();
    envelope.entries.retain(|e| {
        let p = Path::new(&e.path_str);
        if p.exists() {
            valid_ids.insert(compute_stable_clip_id(p));
            true
        } else {
            false
        }
    });
    if envelope.entries.len() < initial_len {
        report.removed_index_entries = initial_len - envelope.entries.len();
        let _ = save_clip_index(&envelope.entries);
    }

    let meta_dir = resolve_clip_meta_cache_dir();
    if let Ok(entries) = std::fs::read_dir(&meta_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(cid) = u64::from_str_radix(stem, 16) {
                if !valid_ids.contains(&cid) {
                    let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    if std::fs::remove_file(&p).is_ok() {
                        report.removed_meta_files += 1;
                        report.freed_bytes = report.freed_bytes.saturating_add(len);
                    }
                }
            }
        }
    }

    for cache_sub in [
        resolve_thumbs_cache_dir(),
        resolve_waveforms_cache_dir(),
        resolve_filmstrips_cache_dir(),
    ] {
        if let Ok(entries) = std::fs::read_dir(&cache_sub) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let hex_part = stem.split('_').next().unwrap_or(stem);
                if let Ok(cid) = u64::from_str_radix(hex_part, 16) {
                    if !valid_ids.contains(&cid) {
                        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        if std::fs::remove_file(&p).is_ok() {
                            report.removed_thumb_files += 1;
                            report.freed_bytes = report.freed_bytes.saturating_add(len);
                        }
                    }
                }
            }
        }
    }

    let tmp_dir = resolve_tmp_dir();
    if let Ok(entries) = std::fs::read_dir(&tmp_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if std::fs::remove_file(&p).is_ok() {
                    report.removed_tmp_files += 1;
                    report.freed_bytes = report.freed_bytes.saturating_add(len);
                }
            }
        }
    }

    report
}

fn dir_bytes_shallow_or_recursive(dir: &Path, max_depth: usize) -> u64 {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() && max_depth > 0 {
                total = total.saturating_add(dir_bytes_shallow_or_recursive(&p, max_depth - 1));
            }
        }
    }
    total
}

pub fn compute_storage_breakdown(clips_dir: &Path) -> StorageBreakdown {
    let mut video_files = Vec::new();
    collect_video_files_recursive(clips_dir, 0, &mut video_files);
    let mut videos_bytes = 0u64;
    for vp in &video_files {
        if let Ok(meta) = std::fs::metadata(vp) {
            videos_bytes = videos_bytes.saturating_add(meta.len());
        }
    }
    let library_index_bytes = dir_bytes_shallow_or_recursive(&resolve_library_dir(), 2);
    let thumbs_cache_bytes = dir_bytes_shallow_or_recursive(&resolve_thumbs_cache_dir(), 1);
    let waveforms_cache_bytes = dir_bytes_shallow_or_recursive(&resolve_waveforms_cache_dir(), 1);
    let filmstrips_cache_bytes = dir_bytes_shallow_or_recursive(&resolve_filmstrips_cache_dir(), 1);
    let icons_cache_bytes = dir_bytes_shallow_or_recursive(&resolve_icons_cache_dir(), 1);
    let tmp_bytes = dir_bytes_shallow_or_recursive(&resolve_tmp_dir(), 2);

    StorageBreakdown {
        videos_bytes,
        video_count: video_files.len(),
        library_index_bytes,
        thumbs_cache_bytes,
        waveforms_cache_bytes,
        filmstrips_cache_bytes,
        icons_cache_bytes,
        tmp_bytes,
    }
}

pub fn purge_cache_and_tmp_storage() -> io::Result<u64> {
    let mut freed = 0u64;
    for dir in [
        resolve_thumbs_cache_dir(),
        resolve_waveforms_cache_dir(),
        resolve_filmstrips_cache_dir(),
        resolve_tmp_dir(),
    ] {
        if !dir.exists() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        let len = meta.len();
                        if std::fs::remove_file(&p).is_ok() {
                            freed = freed.saturating_add(len);
                        }
                    }
                }
            }
        }
    }
    Ok(freed)
}

pub fn probe_duration_and_stems(path: &Path) -> (f64, bool) {
    match crate::editor::probe_clip_header_fast(path) {
        Ok((dur_secs, has_stems)) => (dur_secs.max(1.0), has_stems),
        Err(_) => (15.0, false),
    }
}

pub fn collect_video_files_recursive(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 2 || !dir.exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_video_files_recursive(&p, depth + 1, out);
        } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
            let fname = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if !fname.ends_with(".splicing_tmp.mp4")
                && (ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("mkv"))
            {
                out.push(p);
            } else if ext.eq_ignore_ascii_case("json") {
                let mp4_candidate = p.with_extension("mp4");
                let mkv_candidate = p.with_extension("mkv");
                if mp4_candidate.exists() {
                    let _ = migrate_or_read_clip_sidecar(&mp4_candidate);
                } else if mkv_candidate.exists() {
                    let _ = migrate_or_read_clip_sidecar(&mkv_candidate);
                } else if let Ok(raw) = std::fs::read_to_string(&p) {
                    if raw.contains("\"display_title\"") || raw.contains("\"created_epoch_secs\"") {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
        }
    }
}

pub fn detect_known_map_in_text(text: &str) -> Option<&'static str> {
    const KNOWN_MAPS: &[(&str, &str)] = &[
        ("ascent", "Ascent"),
        ("bind", "Bind"),
        ("haven", "Haven"),
        ("split", "Split"),
        ("lotus", "Lotus"),
        ("sunset", "Sunset"),
        ("icebox", "Icebox"),
        ("breeze", "Breeze"),
        ("fracture", "Fracture"),
        ("pearl", "Pearl"),
        ("abyss", "Abyss"),
        ("corrode", "Corrode"),
        ("mirage", "Mirage"),
        ("dust2", "Dust2"),
        ("de_dust2", "Dust2"),
        ("inferno", "Inferno"),
        ("nuke", "Nuke"),
        ("ancient", "Ancient"),
        ("anubis", "Anubis"),
        ("vertigo", "Vertigo"),
        ("overpass", "Overpass"),
        ("train", "Train"),
        ("cache", "Cache"),
        ("kingsrow", "Kings Row"),
        ("ilios", "Ilios"),
        ("lijang", "Lijiang Tower"),
        ("dorado", "Dorado"),
        ("eichenwalde", "Eichenwalde"),
        ("worldsedge", "Worlds Edge"),
        ("olympus", "Olympus"),
        ("kings_canyon", "Kings Canyon"),
        ("erangel", "Erangel"),
        ("miramar", "Miramar"),
        ("sanhok", "Sanhok"),
        ("clubhouse", "Clubhouse"),
        ("oregon", "Oregon"),
        ("chalet", "Chalet"),
        ("kafe", "Kafe"),
        ("border", "Border"),
    ];
    for tok in text.split(|c: char| !c.is_alphanumeric()) {
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_lowercase();
        for &(needle, canonical) in KNOWN_MAPS {
            if lower == needle {
                return Some(canonical);
            }
        }
    }
    None
}

pub fn compute_clip_search_score(clip: &ClipItem, raw_query: &str) -> Option<u32> {
    let tokens: Vec<String> = raw_query
        .split_whitespace()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return Some(1);
    }

    let title_l = clip.display_title.to_lowercase();
    let game_l = clip.game.to_lowercase();
    let tag_l = clip.tag.to_lowercase();
    let map_l = clip.map.to_lowercase();
    let mode_l = clip.mode.to_lowercase();
    let weapon_l = clip.weapon.to_lowercase();
    let date_l = clip.date_label.to_lowercase();
    let stem_l = clip
        .file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let mut total_score = 0u32;

    for tok in &tokens {
        let mut tok_score = 0u32;

        if tag_l == *tok || map_l == *tok || game_l == *tok {
            tok_score = tok_score.max(100);
        } else if tag_l.contains(tok) || (!map_l.is_empty() && map_l.contains(tok)) {
            tok_score = tok_score.max(85);
        }

        if title_l.split(|c: char| !c.is_alphanumeric()).any(|w| w == tok) {
            tok_score = tok_score.max(90);
        } else if title_l.contains(tok) {
            tok_score = tok_score.max(60);
        }

        if game_l.contains(tok)
            || (!mode_l.is_empty() && mode_l.contains(tok))
            || (!weapon_l.is_empty() && weapon_l.contains(tok))
            || date_l.contains(tok)
            || stem_l.contains(tok)
        {
            tok_score = tok_score.max(55);
        }

        if let Some(canon_game) = canonical_game_from_token(tok) {
            if clip.game.eq_ignore_ascii_case(canon_game) {
                tok_score = tok_score.max(90);
            }
        }

        if let Some(canon_tag) = canonical_tag_from_token(tok) {
            if clip.tag.eq_ignore_ascii_case(canon_tag) {
                tok_score = tok_score.max(92);
            }
        }

        if let Some(canon_map) = detect_known_map_in_text(tok) {
            if clip.map.eq_ignore_ascii_case(canon_map)
                || title_l.contains(&canon_map.to_lowercase())
                || stem_l.contains(&canon_map.to_lowercase())
            {
                tok_score = tok_score.max(95);
            }
        }

        match tok.as_str() {
            "ace" | "5k" | "penta" | "pentakill" | "teamwipe" => {
                if clip.tag.eq_ignore_ascii_case("Ace")
                    || clip.primary_highlight == CanonicalHighlightKind::Ace
                    || clip.kills.unwrap_or(0) >= 5
                    || title_l.contains("ace")
                    || title_l.contains("5k")
                    || title_l.contains("penta")
                {
                    tok_score = tok_score.max(98);
                }
            }
            "4k" | "quad" | "quadra" | "quadrakill" => {
                if clip.kills == Some(4)
                    || title_l.contains("4k")
                    || title_l.contains("quad")
                    || (clip.tag.eq_ignore_ascii_case("Multikill") && clip.kills.is_none())
                {
                    tok_score = tok_score.max(90);
                }
            }
            "3k" | "triple" | "triplekill" => {
                if clip.kills == Some(3)
                    || title_l.contains("3k")
                    || title_l.contains("triple")
                    || (clip.tag.eq_ignore_ascii_case("Multikill") && clip.kills.is_none())
                {
                    tok_score = tok_score.max(88);
                }
            }
            "2k" | "double" | "doublekill" => {
                if clip.kills == Some(2)
                    || title_l.contains("2k")
                    || title_l.contains("double")
                {
                    tok_score = tok_score.max(85);
                }
            }
            "multikill" | "multi" => {
                if clip.tag.eq_ignore_ascii_case("Multikill")
                    || clip.tag.eq_ignore_ascii_case("Ace")
                    || clip.kills.unwrap_or(0) >= 2
                {
                    tok_score = tok_score.max(90);
                }
            }
            "clutch" | "1v1" | "1v2" | "1v3" | "1v4" | "1v5" => {
                if clip.tag.eq_ignore_ascii_case("Clutch")
                    || clip.primary_highlight == CanonicalHighlightKind::Clutch
                    || title_l.contains("clutch")
                    || title_l.contains("1v")
                {
                    tok_score = tok_score.max(94);
                }
            }
            "hs" | "headshot" | "onetap" | "1tap" => {
                if clip.tag.eq_ignore_ascii_case("Headshot")
                    || title_l.contains("headshot")
                    || title_l.contains("hs")
                {
                    tok_score = tok_score.max(92);
                }
            }
            "kill" | "kills" | "frag" | "elim" => {
                if matches!(
                    tag_l.as_str(),
                    "kill" | "headshot" | "multikill" | "ace" | "clutch"
                ) || clip.kills.unwrap_or(0) >= 1
                {
                    tok_score = tok_score.max(75);
                }
            }
            "map" | "maps" => {
                if !clip.map.is_empty() || detect_known_map_in_text(&clip.display_title).is_some() {
                    tok_score = tok_score.max(80);
                }
            }
            "fav" | "favorite" | "favorites" | "star" | "starred" => {
                if clip.favorite {
                    tok_score = tok_score.max(95);
                }
            }
            "stem" | "stems" | "tracks" | "multitrack" => {
                if clip.has_separate_stems {
                    tok_score = tok_score.max(85);
                }
            }
            _ => {}
        }

        if tok_score == 0 {
            return None;
        }
        total_score += tok_score;
    }

    Some(total_score)
}

pub fn canonical_game_from_token(token: &str) -> Option<&'static str> {
    match token.trim().to_lowercase().as_str() {
        "cs" | "cs2" | "csgo" | "counterstrike" | "counter-strike" => Some("CS2"),
        "val" | "valo" | "valorant" => Some("Valorant"),
        "apex" | "apexlegends" => Some("Apex"),
        "rocketleague" | "rocket" | "rl" => Some("Rocket League"),
        "overwatch" | "overwatch2" | "ow" | "ow2" => Some("Overwatch 2"),
        "dota2" | "dota" => Some("Dota 2"),
        "lol" | "league" | "leagueoflegends" => Some("League of Legends"),
        "fn" | "fortnite" => Some("Fortnite"),
        "wz" | "warzone" | "cod" => Some("Warzone"),
        "pubg" => Some("PUBG"),
        "r6" | "siege" | "rainbowsix" => Some("Rainbow Six"),
        "mc" | "minecraft" => Some("Minecraft"),
        "gta" | "gtav" | "fivem" => Some("GTA V"),
        "rust" => Some("Rust"),
        "desktop" | "app" | "screen" => Some("Desktop"),
        _ => None,
    }
}

pub fn canonical_tag_from_token(token: &str) -> Option<&'static str> {
    let low = token.trim().to_lowercase();
    let tail = low.rsplit('.').next().unwrap_or(low.as_str());
    match tail {
        "ace" | "pentakill" | "penta" | "5k" | "rampage" => Some("ace"),
        "hattrick" | "hat_trick" => Some("hat_trick"),
        "clutch" | "round_multikill_win" | "teamwipe" | "team_wipe" | "squadwipe" | "squad_wipe" => {
            Some("clutch")
        }
        "multikill" | "multi" | "quadra" | "quadrakill" | "triple" | "triplekill" | "double"
        | "doublekill" | "2k" | "3k" | "4k" => Some("multikill"),
        "goal" | "goal_scored" | "aerial_goal" | "long_goal" | "overtime_goal" | "double_tap" => {
            Some("goal")
        }
        "save" | "epicsave" | "epic_save" | "savior" => Some("save"),
        "kill" | "first_blood" | "1stblood" => Some("kill"),
        "headshot" | "hs" | "knockdown" | "knock" | "secured" | "obj"
        | "planted" | "plant" | "defused" | "defuse" | "mvp" | "demolish" | "extermination" => {
            None
        }
        "direct" | "direct_clip" => Some("manual"),
        "discord" => Some("Discord"),
        "edited" | "edit" | "cut" | "spliced" => Some("Edited"),
        "replay" | "manual" | "hotkey" | "clip" => Some("manual"),
        _ => None,
    }
}

pub fn parse_legacy_filename_tokens(stem: &str, parent_folder: &str) -> (String, String) {
    let tokens: Vec<&str> = stem
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();

    let mut game: Option<&'static str> = canonical_game_from_token(parent_folder);
    if game.is_none() {
        for &tok in &tokens {
            if let Some(g) = canonical_game_from_token(tok) {
                game = Some(g);
                break;
            }
        }
    }

    let mut best_kind: Option<CanonicalHighlightKind> = None;
    let mut fallback_tag: Option<&'static str> = None;
    for &tok in &tokens {
        if let Some(t) = canonical_tag_from_token(tok) {
            let k = CanonicalHighlightKind::from_event_kind(t);
            if best_kind.map_or(true, |cur| k > cur) {
                best_kind = Some(k);
                fallback_tag = Some(t);
            }
        }
    }

    let resolved_tag = match best_kind {
        Some(k) if k.is_highlight() => k.as_str(),
        _ => fallback_tag.unwrap_or("manual"),
    };

    (
        game.unwrap_or("Desktop").to_string(),
        resolved_tag.to_string(),
    )
}

pub fn format_mm_ss(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{m}:{s:02}")
}

pub fn format_local_date_time(mtime_secs: u64) -> String {
    if mtime_secs == 0 {
        return chrono::Local::now().format("%b %d %H:%M").to_string();
    }
    use chrono::TimeZone;
    if let chrono::LocalResult::Single(dt) = chrono::Local.timestamp_opt(mtime_secs as i64, 0) {
        dt.format("%b %d %H:%M").to_string()
    } else {
        chrono::Local::now().format("%b %d %H:%M").to_string()
    }
}

pub fn format_relative_mtime(mtime_secs: u64) -> String {
    if mtime_secs == 0 {
        return "Today".to_string();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(mtime_secs);
    let diff = now.saturating_sub(mtime_secs);
    if diff < 86_400 {
        "Today".to_string()
    } else if diff < 172_800 {
        "Yesterday".to_string()
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

pub fn insert_or_replace_clip_item(clips: &mut Vec<ClipItem>, new_item: ClipItem) {
    clips.retain(|existing| {
        if existing.id == new_item.id || existing.file_path == new_item.file_path {
            return false;
        }
        if existing.is_pending
            && existing.game.eq_ignore_ascii_case(&new_item.game)
            && existing.mtime_secs.abs_diff(new_item.mtime_secs) <= 120
        {
            return false;
        }
        true
    });
    clips.push(new_item);
    clips.sort_by(|a, b| b.mtime_secs.cmp(&a.mtime_secs));
}

pub fn insert_pending_clip_item(
    clips: &mut Vec<ClipItem>,
    game: &str,
    event_kind: &str,
    at_ms: u64,
    post_roll_secs: u64,
) -> ClipItem {
    let mtime_secs = if at_ms > 0 {
        at_ms / 1000
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    };
    let clean_game = canonical_game_from_token(game).unwrap_or(if game.trim().is_empty() {
        "Desktop"
    } else {
        game.trim()
    });
    let canon_hl = CanonicalHighlightKind::from_event_kind(event_kind);
    let clean_tag = canon_hl.as_tag();
    let pending_path = PathBuf::from(format!("pending://{clean_game}_{event_kind}_{at_ms}"));
    let id = compute_stable_clip_id(&pending_path);
    let item = ClipItem {
        id,
        display_title: format!("Saving {clean_game} {}...", canon_hl.display_tag()),
        game: clean_game.to_string(),
        tag: clean_tag.to_string(),
        map: String::new(),
        mode: String::new(),
        weapon: String::new(),
        kills: None,
        date_label: "Saving now...".to_string(),
        duration_secs: post_roll_secs.max(1) as f64,
        duration_label: format!("+{post_roll_secs}s"),
        favorite: false,
        has_separate_stems: false,
        file_path: pending_path,
        thumb_path: PathBuf::new(),
        mtime_secs,
        is_pending: true,
        stem_names: Vec::new(),
        stem_sample_rates: Vec::new(),
        stems: Vec::new(),
        stem_fallback_reason: None,
        primary_highlight: canon_hl,
        tags: vec![clean_tag.to_string()],
        events: Vec::new(),
    };
    clips.retain(|c| c.id != item.id);
    clips.insert(0, item.clone());
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transactional_rename_move_delete_and_orphan_reconciliation() {
        let root = std::env::temp_dir().join("clotch_transactional_storage_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let _env_guard = crate::clips::metadata::CACHE_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::set_var("CLOTCH_CACHE_DIR", &root);

        let clips_dir = root.join("Clips").join("Valorant");
        std::fs::create_dir_all(&clips_dir).unwrap();
        let vid_path = clips_dir.join("Val_ace_1000.mp4");
        std::fs::write(&vid_path, b"fake_mp4_payload_bytes").unwrap();

        let mut meta = ClipSidecarMeta::default();
        meta.display_title = "Val Ace".to_string();
        meta.game = "Valorant".to_string();
        meta.tag = "ace".to_string();
        meta.primary_highlight = Some(CanonicalHighlightKind::Ace);
        meta.kills = Some(5);
        save_clip_sidecar(&vid_path, &meta).unwrap();

        let scanned = scan_clips_directory_worker(&root.join("Clips"));
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].primary_highlight, CanonicalHighlightKind::Ace);

        let renamed = rename_clip_transactional(&vid_path, "Val_Ace_Renamed").unwrap();
        assert!(!vid_path.exists());
        assert!(renamed.exists());
        let renamed_meta = migrate_or_read_clip_sidecar(&renamed).unwrap();
        assert_eq!(renamed_meta.display_title, "Val_Ace_Renamed");

        let moved_dir = root.join("Clips").join("Archive");
        let moved = move_clip_transactional(&renamed, &moved_dir).unwrap();
        assert!(!renamed.exists());
        assert!(moved.exists());
        assert!(resolve_clip_sidecar_path(&moved).exists());

        let orphan_meta = resolve_clip_meta_cache_dir().join("deadbeef00000001.json");
        std::fs::write(&orphan_meta, b"{}").unwrap();
        let orphan_tmp = resolve_tmp_dir().join("stale.tmp");
        std::fs::write(&orphan_tmp, b"temp").unwrap();

        let report = reconcile_orphan_cache_and_index(&root.join("Clips"));
        assert!(report.removed_meta_files >= 1);
        assert_eq!(report.removed_tmp_files, 1);

        let breakdown = compute_storage_breakdown(&root.join("Clips"));
        assert_eq!(breakdown.video_count, 1);
        assert!(breakdown.videos_bytes > 0);

        delete_clip_transactional(&moved).unwrap();
        assert!(!moved.exists());
        assert!(!resolve_clip_sidecar_path(&moved).exists());

        std::env::remove_var("CLOTCH_CACHE_DIR");
        let _ = std::fs::remove_dir_all(&root);
    }
}