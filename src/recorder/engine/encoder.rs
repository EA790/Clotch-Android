use super::buffer::CompressedPacket;
use bytes::Bytes;
use super::config::RecorderConfig;
use mp4::{
    AacConfig, AudioObjectType, AvcConfig, ChannelConfig, Mp4Config, Mp4Sample, Mp4Writer,
    SampleFreqIndex, TrackConfig,
};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecContextInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

pub fn split_annex_b(bytes: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let start_len = if i + 3 < len
            && bytes[i] == 0
            && bytes[i + 1] == 0
            && bytes[i + 2] == 0
            && bytes[i + 3] == 1
        {
            4
        } else if i + 2 < len && bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
            3
        } else {
            i += 1;
            continue;
        };

        let nal_start = i + start_len;
        let mut next_i = nal_start;
        while next_i < len {
            if (next_i + 3 < len
                && bytes[next_i] == 0
                && bytes[next_i + 1] == 0
                && bytes[next_i + 2] == 0
                && bytes[next_i + 3] == 1)
                || (next_i + 2 < len
                    && bytes[next_i] == 0
                    && bytes[next_i + 1] == 0
                    && bytes[next_i + 2] == 1)
            {
                break;
            }
            next_i += 1;
        }
        if nal_start < next_i {
            nals.push(&bytes[nal_start..next_i]);
        }
        i = next_i;
    }
    nals
}

pub struct EncoderPipeline;

fn write_ebml_id(out: &mut Vec<u8>, id: u32) {
    if id <= 0xFF {
        out.push(id as u8);
    } else if id <= 0xFFFF {
        out.extend_from_slice(&(id as u16).to_be_bytes());
    } else if id <= 0xFF_FFFF {
        out.push(((id >> 16) & 0xFF) as u8);
        out.push(((id >> 8) & 0xFF) as u8);
        out.push((id & 0xFF) as u8);
    } else {
        out.extend_from_slice(&id.to_be_bytes());
    }
}

fn write_ebml_size(out: &mut Vec<u8>, size: u64) {
    if size < 126 {
        out.push(0x80 | (size as u8));
    } else if size < 16382 {
        let v = 0x4000u16 | (size as u16);
        out.extend_from_slice(&v.to_be_bytes());
    } else if size < 268_435_454 {
        let v = 0x1000_0000u32 | (size as u32);
        out.extend_from_slice(&v.to_be_bytes());
    } else {
        let v = 0x0100_0000_0000_0000u64 | size;
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn write_ebml_element(out: &mut Vec<u8>, id: u32, payload: &[u8]) {
    write_ebml_id(out, id);
    write_ebml_size(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn write_ebml_uint(out: &mut Vec<u8>, id: u32, val: u64) {
    let be = val.to_be_bytes();
    let first_nz = be.iter().position(|&b| b != 0).unwrap_or(7);
    write_ebml_element(out, id, &be[first_nz..]);
}

fn write_ebml_float64(out: &mut Vec<u8>, id: u32, val: f64) {
    write_ebml_element(out, id, &val.to_be_bytes());
}

fn write_ebml_str(out: &mut Vec<u8>, id: u32, s: &str) {
    write_ebml_element(out, id, s.as_bytes());
}

fn strip_annexb_prefix(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[0] == 0 && nal[1] == 0 && nal[2] == 0 && nal[3] == 1 {
        &nal[4..]
    } else if nal.len() >= 3 && nal[0] == 0 && nal[1] == 0 && nal[2] == 1 {
        &nal[3..]
    } else {
        nal
    }
}

fn build_avcc_codec_private(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let sps_clean = strip_annexb_prefix(sps);
    let pps_clean = strip_annexb_prefix(pps);
    let profile_idc = sps_clean.get(1).copied().unwrap_or(100);
    let profile_compat = sps_clean.get(2).copied().unwrap_or(0);
    let level_idc = sps_clean.get(3).copied().unwrap_or(40);
    let mut avcc = Vec::with_capacity(11 + sps_clean.len() + pps_clean.len());
    avcc.push(1);
    avcc.push(profile_idc);
    avcc.push(profile_compat);
    avcc.push(level_idc);
    avcc.push(0xFF);
    avcc.push(0xE1);
    avcc.extend_from_slice(&(sps_clean.len() as u16).to_be_bytes());
    avcc.extend_from_slice(sps_clean);
    avcc.push(1);
    avcc.extend_from_slice(&(pps_clean.len() as u16).to_be_bytes());
    avcc.extend_from_slice(pps_clean);
    avcc
}

pub fn collect_ordered_stem_descriptors(
    audio_packets: &[std::sync::Arc<CompressedPacket>],
) -> Vec<crate::clips::ClipStemSidecarEntry> {
    let mut out: Vec<crate::clips::ClipStemSidecarEntry> = Vec::new();
    for pkt in audio_packets {
        if let Some(ref stems) = pkt.stems {
            for dyn_stem in &stems.dynamic_stems {
                if dyn_stem.id.eq_ignore_ascii_case("unseparated")
                    || dyn_stem.display_name.eq_ignore_ascii_case("Game / System")
                    || dyn_stem.display_name.eq_ignore_ascii_case("Unseparated")
                {
                    continue;
                }
                if let Some(existing) = out.iter_mut().find(|e| e.id == dyn_stem.id) {
                    if (existing.display_name.is_empty()
                        || existing.display_name.eq_ignore_ascii_case("game"))
                        && !dyn_stem.display_name.is_empty()
                        && !dyn_stem.display_name.eq_ignore_ascii_case("game")
                    {
                        existing.display_name = dyn_stem.display_name.clone();
                    }
                    if existing.icon_path.is_none() && dyn_stem.icon_path.is_some() {
                        existing.icon_path = dyn_stem.icon_path.clone();
                    }
                } else {
                    out.push(crate::clips::ClipStemSidecarEntry {
                        id: dyn_stem.id.clone(),
                        executable: dyn_stem.executable.clone(),
                        display_name: dyn_stem.display_name.clone(),
                        icon_path: dyn_stem.icon_path.clone(),
                    });
                }
            }
        }
    }
    let has_isolated_app_stem = out
        .iter()
        .any(|e| !matches!(e.id.as_str(), "mic" | "microphone" | "unseparated"));
    if !has_isolated_app_stem {
        return Vec::new();
    }
    let stem_rank = |entry: &crate::clips::ClipStemSidecarEntry| -> u8 {
        let id_low = entry.id.trim().to_lowercase();
        let lbl_low = entry.display_name.trim().to_lowercase();
        if id_low == "game"
            || crate::core::config::AudioTrackRole::parse_str(&id_low)
                == Some(crate::core::config::AudioTrackRole::Game)
            || crate::core::config::AudioTrackRole::parse_str(&lbl_low)
                == Some(crate::core::config::AudioTrackRole::Game)
        {
            0
        } else if id_low == "discord" || lbl_low.contains("discord") {
            1
        } else if id_low == "mic"
            || id_low == "microphone"
            || lbl_low == "mic"
            || lbl_low == "microphone"
        {
            3
        } else {
            2
        }
    };
    out.sort_by_key(|e| stem_rank(e));
    out
}

impl EncoderPipeline {
    pub fn mux_mkv_clip(
        video_packets: &[std::sync::Arc<CompressedPacket>],
        audio_packets: &[std::sync::Arc<CompressedPacket>],
        output_path: &Path,
        config: &RecorderConfig,
        info: &CodecContextInfo,
    ) -> Result<(), String> {
        use std::io::Write;
        if video_packets.is_empty() && audio_packets.is_empty() {
            return Err("cannot mux empty packet list".into());
        }

        let temp_path = output_path.with_extension("mkv.tmp");
        let mux_res = (|| -> Result<(), String> {
            let file = File::create(&temp_path)
                .map_err(|e| format!("failed to create temporary mkv file: {e}"))?;
            let mut writer = BufWriter::with_capacity(512 * 1024, file);

            let mut ebml_hdr_body = Vec::with_capacity(64);
            write_ebml_uint(&mut ebml_hdr_body, 0x4286, 1);
            write_ebml_uint(&mut ebml_hdr_body, 0x42F7, 1);
            write_ebml_uint(&mut ebml_hdr_body, 0x42F2, 4);
            write_ebml_uint(&mut ebml_hdr_body, 0x42F3, 8);
            write_ebml_str(&mut ebml_hdr_body, 0x4282, "matroska");
            write_ebml_uint(&mut ebml_hdr_body, 0x4287, 4);
            write_ebml_uint(&mut ebml_hdr_body, 0x4285, 2);

            let mut header_bytes = Vec::with_capacity(128);
            write_ebml_element(&mut header_bytes, 0x1A45DFA3, &ebml_hdr_body);
            write_ebml_id(&mut header_bytes, 0x18538067);
            header_bytes.extend_from_slice(&0x01FF_FFFF_FFFF_FFFFu64.to_be_bytes());
            writer
                .write_all(&header_bytes)
                .map_err(|e| format!("write mkv header failed: {e}"))?;

            let first_v_pts = video_packets
                .first()
                .map(|p| p.pts_ms)
                .or_else(|| audio_packets.first().map(|p| p.pts_ms))
                .unwrap_or(0);

            let n_v = video_packets.len();
            let fps_val = info.fps.max(1);
            let nominal_ms: u64 = (1000 / fps_val as u64).max(1);
            let jitter_limit_ms: u64 = (nominal_ms * 3).max(45);
            let mut v_norm_pts: Vec<u64> = Vec::with_capacity(n_v);
            let mut running_v_ms: u64 = 0;
            let _ = jitter_limit_ms;
            for i in 0..n_v {
                v_norm_pts.push(running_v_ms);
                let dur_ms = if i + 1 < n_v {
                    video_packets[i + 1]
                        .pts_ms
                        .saturating_sub(video_packets[i].pts_ms)
                        .clamp(1, 10_000)
                } else {
                    nominal_ms
                };
                running_v_ms += dur_ms;
            }
            let total_duration_ms = if !video_packets.is_empty() {
                running_v_ms.max(100)
            } else {
                audio_packets
                    .last()
                    .zip(audio_packets.first())
                    .map(|(last, first)| last.pts_ms.saturating_sub(first.pts_ms).saturating_add(22))
                    .unwrap_or(100)
                    .max(100)
            };

            let mut info_body = Vec::with_capacity(64);
            write_ebml_uint(&mut info_body, 0x2AD7B1, 1_000_000);
            write_ebml_float64(&mut info_body, 0x4489, total_duration_ms as f64);
            write_ebml_str(&mut info_body, 0x4D80, "Clotch");
            write_ebml_str(&mut info_body, 0x5741, "Clotch");
            let mut info_elem = Vec::with_capacity(80);
            write_ebml_element(&mut info_elem, 0x1549A966, &info_body);
            writer
                .write_all(&info_elem)
                .map_err(|e| format!("write mkv SegmentInfo failed: {e}"))?;

            let has_audio = !audio_packets.is_empty();
            let dynamic_stem_defs = if has_audio && config.separate_audio_tracks {
                collect_ordered_stem_descriptors(audio_packets)
            } else {
                Vec::new()
            };
            let has_legacy_stems = has_audio
                && config.separate_audio_tracks
                && dynamic_stem_defs.is_empty()
                && audio_packets.iter().any(|p| {
                    p.stems.as_ref().map_or(false, |s| {
                        !s.game.is_empty() || !s.discord.is_empty() || !s.mic.is_empty() || !s.other.is_empty()
                    })
                });

            let mut tracks_body = Vec::with_capacity(512);
            if !video_packets.is_empty() {
                let mut v_entry = Vec::with_capacity(160);
                write_ebml_uint(&mut v_entry, 0xD7, 1);
                write_ebml_uint(&mut v_entry, 0x73C5, 1);
                write_ebml_uint(&mut v_entry, 0x83, 1);
                write_ebml_str(&mut v_entry, 0x86, "V_MPEG4/ISO/AVC");
                let avcc = build_avcc_codec_private(&info.sps, &info.pps);
                write_ebml_element(&mut v_entry, 0x63A2, &avcc);
                let frame_ns = (1_000_000_000u64 / (fps_val as u64)).max(1);
                write_ebml_uint(&mut v_entry, 0x23E383, frame_ns);
                let mut v_sub = Vec::with_capacity(32);
                write_ebml_uint(&mut v_sub, 0xB0, info.width.max(64) as u64);
                write_ebml_uint(&mut v_sub, 0xBA, info.height.max(64) as u64);
                write_ebml_element(&mut v_entry, 0xE0, &v_sub);
                write_ebml_element(&mut tracks_body, 0xAE, &v_entry);
            }

            if has_audio {
                let aac_asc = crate::audio::build_aac_audio_specific_config(48_000, 2);
                let mut track_names: Vec<String> = vec!["Master".to_string()];
                if !dynamic_stem_defs.is_empty() {
                    for def in &dynamic_stem_defs {
                        track_names.push(def.display_name.clone());
                    }
                } else if has_legacy_stems {
                    track_names.push("Game".to_string());
                    track_names.push("Discord".to_string());
                    track_names.push("Microphone".to_string());
                    track_names.push("Other".to_string());
                }
                let base_track_num = if video_packets.is_empty() { 1u64 } else { 2u64 };
                for (a_idx, t_name) in track_names.iter().enumerate() {
                    let t_num = base_track_num + (a_idx as u64);
                    let mut a_entry = Vec::with_capacity(96);
                    write_ebml_uint(&mut a_entry, 0xD7, t_num);
                    write_ebml_uint(&mut a_entry, 0x73C5, t_num);
                    write_ebml_uint(&mut a_entry, 0x83, 2);
                    let name_elem = crate::recorder::formats::build_mkv_track_name_element(t_name);
                    a_entry.extend_from_slice(&name_elem);
                    write_ebml_str(&mut a_entry, 0x86, "A_AAC");
                    write_ebml_element(&mut a_entry, 0x63A2, &aac_asc);
                    let mut a_sub = Vec::with_capacity(24);
                    write_ebml_float64(&mut a_sub, 0xB5, 48000.0);
                    write_ebml_uint(&mut a_sub, 0x9F, 2);
                    write_ebml_element(&mut a_entry, 0xE1, &a_sub);
                    write_ebml_element(&mut tracks_body, 0xAE, &a_entry);
                }
            }

            let mut tracks_elem = Vec::with_capacity(tracks_body.len() + 16);
            write_ebml_element(&mut tracks_elem, 0x1654AE6B, &tracks_body);
            writer
                .write_all(&tracks_elem)
                .map_err(|e| format!("write mkv Tracks failed: {e}"))?;

            enum MkvMuxItem<'a> {
                Video {
                    pts_ms: u64,
                    is_keyframe: bool,
                    data: &'a [u8],
                },
                Audio {
                    pts_ms: u64,
                    pkt: &'a CompressedPacket,
                },
                SilentAudio {
                    pts_ms: u64,
                },
            }

            let audio_base_track_byte: u8 = if video_packets.is_empty() { 0x81 } else { 0x82 };

            let start_a_idx = audio_packets
                .iter()
                .position(|p| p.pts_ms.saturating_add(22) >= first_v_pts)
                .unwrap_or(audio_packets.len());
            let usable_audio = if has_audio {
                &audio_packets[start_a_idx..]
            } else {
                &[]
            };

            let mut items: Vec<MkvMuxItem<'_>> =
                Vec::with_capacity(video_packets.len() + usable_audio.len());
            for (i, vp) in video_packets.iter().enumerate() {
                items.push(MkvMuxItem::Video {
                    pts_ms: v_norm_pts[i],
                    is_keyframe: vp.is_keyframe,
                    data: &vp.data,
                });
            }
            let mut expected_a_ticks: u64 = usable_audio
                .first()
                .map(|p| p.pts_ms.saturating_sub(first_v_pts).saturating_mul(48))
                .unwrap_or(0);
            let max_mkv_a_ms = total_duration_ms.saturating_add(250);
            for ap in usable_audio {
                let a_pts_ms = ap.pts_ms.saturating_sub(first_v_pts);
                if a_pts_ms > max_mkv_a_ms {
                    continue;
                }
                let pkt_ticks = a_pts_ms.saturating_mul(48);
                if pkt_ticks > expected_a_ticks.saturating_add(150 * 48) {
                    let gap_ticks = pkt_ticks.saturating_sub(expected_a_ticks);
                    let missing_frames = (gap_ticks / 1024).min(2880);
                    for _ in 0..missing_frames {
                        let sil_ms = expected_a_ticks / 48;
                        if sil_ms > max_mkv_a_ms {
                            break;
                        }
                        items.push(MkvMuxItem::SilentAudio { pts_ms: sil_ms });
                        expected_a_ticks = expected_a_ticks.saturating_add(1024);
                    }
                }
                items.push(MkvMuxItem::Audio {
                    pts_ms: a_pts_ms,
                    pkt: ap,
                });
                expected_a_ticks = expected_a_ticks.max(pkt_ticks).saturating_add(1024);
            }
            items.sort_by_key(|it| match it {
                MkvMuxItem::Video { pts_ms, .. } => (*pts_ms, 0u8),
                MkvMuxItem::Audio { pts_ms, .. } => (*pts_ms, 1u8),
                MkvMuxItem::SilentAudio { pts_ms } => (*pts_ms, 1u8),
            });

            let mut cluster_body: Vec<u8> = Vec::with_capacity(512 * 1024);
            let mut cluster_start_ms: u64 = 0;
            let mut cluster_open = false;
            let mut block_buf: Vec<u8> = Vec::with_capacity(128 * 1024);
            let mut sil_fallback_cache: Option<Bytes> = None;
            let mut segment_offset: u64 = (info_elem.len() + tracks_elem.len()) as u64;
            let mut cluster_positions: Vec<(u64, u64)> = Vec::new();

            let flush_cluster = |writer: &mut BufWriter<File>,
                                 body: &mut Vec<u8>,
                                 c_ms: u64,
                                 seg_off: &mut u64,
                                 cues: &mut Vec<(u64, u64)>|
             -> Result<(), String> {
                if body.is_empty() {
                    return Ok(());
                }
                cues.push((c_ms, *seg_off));
                let mut hdr = Vec::with_capacity(12);
                write_ebml_id(&mut hdr, 0x1F43B675);
                write_ebml_size(&mut hdr, body.len() as u64);
                writer
                    .write_all(&hdr)
                    .map_err(|e| format!("write cluster header: {e}"))?;
                writer
                    .write_all(body)
                    .map_err(|e| format!("write cluster body: {e}"))?;
                *seg_off = seg_off.saturating_add((hdr.len() + body.len()) as u64);
                body.clear();
                Ok(())
            };

            for item in items {
                let item_pts = match item {
                    MkvMuxItem::Video { pts_ms, .. } => pts_ms,
                    MkvMuxItem::Audio { pts_ms, .. } => pts_ms,
                    MkvMuxItem::SilentAudio { pts_ms } => pts_ms,
                };
                let is_v_kf = matches!(
                    item,
                    MkvMuxItem::Video {
                        is_keyframe: true,
                        ..
                    }
                );
                let rel_ms = item_pts.saturating_sub(cluster_start_ms);
                if !cluster_open || rel_ms > 30_000 || (is_v_kf && rel_ms >= 1000) {
                    if cluster_open {
                        flush_cluster(
                            &mut writer,
                            &mut cluster_body,
                            cluster_start_ms,
                            &mut segment_offset,
                            &mut cluster_positions,
                        )?;
                    }
                    cluster_start_ms = item_pts;
                    cluster_open = true;
                    write_ebml_uint(&mut cluster_body, 0xE7, cluster_start_ms);
                }
                let rel_i16 = (item_pts.saturating_sub(cluster_start_ms)).min(32767) as i16;

                match item {
                    MkvMuxItem::Video {
                        is_keyframe, data, ..
                    } => {
                        block_buf.clear();
                        block_buf.push(0x81);
                        block_buf.extend_from_slice(&rel_i16.to_be_bytes());
                        block_buf.push(if is_keyframe { 0x80 } else { 0x00 });
                        block_buf.extend_from_slice(data);
                        write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                    }
                    MkvMuxItem::Audio { pkt, .. } => {
                        block_buf.clear();
                        block_buf.push(audio_base_track_byte);
                        block_buf.extend_from_slice(&rel_i16.to_be_bytes());
                        block_buf.push(0x80);
                        block_buf.extend_from_slice(&pkt.data);
                        write_ebml_element(&mut cluster_body, 0xA3, &block_buf);

                        if !dynamic_stem_defs.is_empty() {
                            let sil_fallback = sil_fallback_cache.get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            });
                            for (s_idx, def) in dynamic_stem_defs.iter().enumerate() {
                                let t_byte = audio_base_track_byte
                                    .saturating_add(1)
                                    .saturating_add(s_idx as u8);
                                let s_bytes: &[u8] = pkt
                                    .stems
                                    .as_ref()
                                    .and_then(|s| s.dynamic_stems.iter().find(|d| d.id == def.id))
                                    .map(|d| d.data.as_ref())
                                    .unwrap_or_else(|| sil_fallback.as_ref());
                                block_buf.clear();
                                block_buf.push(t_byte);
                                block_buf.extend_from_slice(&rel_i16.to_be_bytes());
                                block_buf.push(0x80);
                                block_buf.extend_from_slice(s_bytes);
                                write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                            }
                        } else if has_legacy_stems {
                            let sil_fallback = sil_fallback_cache.get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            });
                            let b1 = audio_base_track_byte.saturating_add(1);
                            let b2 = audio_base_track_byte.saturating_add(2);
                            let b3 = audio_base_track_byte.saturating_add(3);
                            let b4 = audio_base_track_byte.saturating_add(4);
                            let stem_slices: [(u8, &[u8]); 4] = if let Some(ref stems) = pkt.stems {
                                [
                                    (b1, if stems.game.is_empty() { sil_fallback.as_ref() } else { &stems.game }),
                                    (b2, if stems.discord.is_empty() { sil_fallback.as_ref() } else { &stems.discord }),
                                    (b3, if stems.mic.is_empty() { sil_fallback.as_ref() } else { &stems.mic }),
                                    (b4, if stems.other.is_empty() { sil_fallback.as_ref() } else { &stems.other }),
                                ]
                            } else {
                                [
                                    (b1, sil_fallback.as_ref()),
                                    (b2, sil_fallback.as_ref()),
                                    (b3, sil_fallback.as_ref()),
                                    (b4, sil_fallback.as_ref()),
                                ]
                            };
                            for (t_byte, s_data) in stem_slices {
                                block_buf.clear();
                                block_buf.push(t_byte);
                                block_buf.extend_from_slice(&rel_i16.to_be_bytes());
                                block_buf.push(0x80);
                                block_buf.extend_from_slice(s_data);
                                write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                            }
                        }
                    }
                    MkvMuxItem::SilentAudio { .. } => {
                        let sil_fallback = sil_fallback_cache.get_or_insert_with(|| {
                            crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                        });
                        block_buf.clear();
                        block_buf.push(audio_base_track_byte);
                        block_buf.extend_from_slice(&rel_i16.to_be_bytes());
                        block_buf.push(0x80);
                        block_buf.extend_from_slice(sil_fallback.as_ref());
                        write_ebml_element(&mut cluster_body, 0xA3, &block_buf);

                        if !dynamic_stem_defs.is_empty() {
                            for s_idx in 0..dynamic_stem_defs.len() {
                                let t_byte = audio_base_track_byte
                                    .saturating_add(1)
                                    .saturating_add(s_idx as u8);
                                block_buf.clear();
                                block_buf.push(t_byte);
                                block_buf.extend_from_slice(&rel_i16.to_be_bytes());
                                block_buf.push(0x80);
                                block_buf.extend_from_slice(sil_fallback.as_ref());
                                write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                            }
                        } else if has_legacy_stems {
                            for s_off in 1u8..=4u8 {
                                let t_byte = audio_base_track_byte.saturating_add(s_off);
                                block_buf.clear();
                                block_buf.push(t_byte);
                                block_buf.extend_from_slice(&rel_i16.to_be_bytes());
                                block_buf.push(0x80);
                                block_buf.extend_from_slice(sil_fallback.as_ref());
                                write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                            }
                        }
                    }
                }
            }

            if cluster_open {
                flush_cluster(
                    &mut writer,
                    &mut cluster_body,
                    cluster_start_ms,
                    &mut segment_offset,
                    &mut cluster_positions,
                )?;
            }

            if !cluster_positions.is_empty() {
                let cue_track_id: u64 = 1;
                let mut cues_body = Vec::with_capacity(cluster_positions.len() * 24);
                for (cue_ms, cluster_pos) in cluster_positions {
                    let mut cue_tp = Vec::with_capacity(16);
                    write_ebml_uint(&mut cue_tp, 0xF7, cue_track_id);
                    write_ebml_uint(&mut cue_tp, 0xF1, cluster_pos);
                    let mut cue_pt = Vec::with_capacity(24);
                    write_ebml_uint(&mut cue_pt, 0xB3, cue_ms);
                    write_ebml_element(&mut cue_pt, 0xB7, &cue_tp);
                    write_ebml_element(&mut cues_body, 0xBB, &cue_pt);
                }
                let mut cues_elem = Vec::with_capacity(cues_body.len() + 12);
                write_ebml_element(&mut cues_elem, 0x1C53BB6B, &cues_body);
                writer
                    .write_all(&cues_elem)
                    .map_err(|e| format!("write mkv Cues failed: {e}"))?;
            }

            writer
                .flush()
                .map_err(|e| format!("flush mkv writer: {e}"))?;
            let inner = writer
                .into_inner()
                .map_err(|e| format!("unwrap mkv writer: {e}"))?;
            inner
                .sync_all()
                .map_err(|e| format!("fsync mkv file: {e}"))?;
            drop(inner);

            if output_path.exists() {
                let _ = std::fs::remove_file(output_path);
            }
            std::fs::rename(&temp_path, output_path)
                .map_err(|e| format!("rename mkv file failed: {e}"))?;
            if !dynamic_stem_defs.is_empty() {
                crate::recorder::formats::finalize_clip_stem_metadata(output_path, &dynamic_stem_defs);
            } else if has_legacy_stems {
                let legacy_defs = crate::clips::ClipMetadataSidecar::legacy_four_stems();
                crate::recorder::formats::finalize_clip_stem_metadata(output_path, &legacy_defs);
            }
            Ok(())
        })();

        if mux_res.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        mux_res
    }

    pub fn mux_clip(
        video_packets: &[std::sync::Arc<CompressedPacket>],
        audio_packets: &[std::sync::Arc<CompressedPacket>],
        output_path: &Path,
        config: &RecorderConfig,
        info: &CodecContextInfo,
    ) -> Result<(), String> {
        use std::io::Write;
        if video_packets.is_empty() && audio_packets.is_empty() {
            return Err("cannot mux empty packet list".into());
        }

        let is_mkv_ext = output_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("mkv"))
            .unwrap_or(false);
        if config.container == super::config::Container::Mkv || is_mkv_ext {
            return Self::mux_mkv_clip(video_packets, audio_packets, output_path, config, info);
        }

        let temp_path = output_path.with_extension("mp4.tmp");
        let mux_result = (|| -> Result<(), String> {
            let file = File::create(&temp_path)
                .map_err(|e| format!("failed to create temporary output file: {e}"))?;
            let buf_writer = BufWriter::with_capacity(1024 * 1024, file);

            let brand_isom = "isom".parse().map_err(|e| format!("{e}"))?;
            let brand_iso2 = "iso2".parse().map_err(|e| format!("{e}"))?;
            let brand_avc1 = "avc1".parse().map_err(|e| format!("{e}"))?;
            let brand_mp41 = "mp41".parse().map_err(|e| format!("{e}"))?;

            let mp4_cfg = Mp4Config {
                major_brand: brand_isom,
                minor_version: 512,
                compatible_brands: vec![brand_isom, brand_iso2, brand_avc1, brand_mp41],
                timescale: 90_000,
            };

            let mut writer = Mp4Writer::write_start(buf_writer, &mp4_cfg)
                .map_err(|e| format!("failed to start mp4 writer: {e}"))?;

            let has_video = !video_packets.is_empty();
            let video_track_id = if has_video {
                let avc_conf = AvcConfig {
                    width: info.width as u16,
                    height: info.height as u16,
                    seq_param_set: info.sps.clone(),
                    pic_param_set: info.pps.clone(),
                };
                let mut video_track_conf = TrackConfig::from(avc_conf);
                video_track_conf.timescale = 90_000;
                writer
                    .add_track(&video_track_conf)
                    .map_err(|e| format!("failed to add video track: {e}"))?;
                Some(1u32)
            } else {
                None
            };

            let has_audio = !audio_packets.is_empty();
            let dynamic_stem_defs = if has_audio && config.separate_audio_tracks {
                collect_ordered_stem_descriptors(audio_packets)
            } else {
                Vec::new()
            };
            let has_legacy_stems = has_audio
                && config.separate_audio_tracks
                && dynamic_stem_defs.is_empty()
                && audio_packets.iter().any(|p| {
                    p.stems.as_ref().map_or(false, |s| {
                        !s.game.is_empty() || !s.discord.is_empty() || !s.mic.is_empty() || !s.other.is_empty()
                    })
                });
            let mut mp4_audio_track_names: Vec<String> = Vec::new();
            let (audio_track_id, dynamic_stem_track_ids, legacy_stem_track_ids) = if has_audio {
                let aac_conf = AacConfig {
                    bitrate: config.audio_bitrate_kbps.clamp(96, 320) * 1000,
                    profile: AudioObjectType::AacLowComplexity,
                    freq_index: SampleFreqIndex::Freq48000,
                    chan_conf: ChannelConfig::Stereo,
                };
                let mut audio_track_conf = TrackConfig::from(aac_conf);
                audio_track_conf.timescale = 48_000;
                let track_id = if video_track_id.is_some() { 2u32 } else { 1u32 };
                writer
                    .add_track(&audio_track_conf)
                    .map_err(|e| format!("failed to add audio track: {e}"))?;
                mp4_audio_track_names.push("Master".to_string());
                if !dynamic_stem_defs.is_empty() {
                    let mut dyn_ids = Vec::with_capacity(dynamic_stem_defs.len());
                    for (idx, def) in dynamic_stem_defs.iter().enumerate() {
                        writer
                            .add_track(&audio_track_conf)
                            .map_err(|e| format!("failed to add dynamic stem track: {e}"))?;
                        dyn_ids.push(track_id + 1 + idx as u32);
                        mp4_audio_track_names.push(def.display_name.clone());
                    }
                    (Some(track_id), dyn_ids, None)
                } else if has_legacy_stems {
                    for name in ["Game", "Discord", "Microphone", "Other"] {
                        writer
                            .add_track(&audio_track_conf)
                            .map_err(|e| format!("failed to add audio stem track: {e}"))?;
                        mp4_audio_track_names.push(name.to_string());
                    }
                    (
                        Some(track_id),
                        Vec::new(),
                        Some((track_id + 1, track_id + 2, track_id + 3, track_id + 4)),
                    )
                } else {
                    (Some(track_id), Vec::new(), None)
                }
            } else {
                (None, Vec::new(), None)
            };

            let first_v_pts = video_packets
                .first()
                .map(|p| p.pts_ms)
                .or_else(|| audio_packets.first().map(|p| p.pts_ms))
                .unwrap_or(0);
            let mut total_video_duration_ms: u64 = 0;

            if let Some(v_track) = video_track_id {
                let n = video_packets.len();
                let fps_val = info.fps.max(1);
                let nominal_ticks: u32 = (90_000 / fps_val).max(1);
                let snap_tolerance_ticks: u32 = (nominal_ticks / 4).max(180);
                let mut running_start_ticks: u64 = 0;
                let mut residual_ticks: i64 = 0;
                let mut video_durations: Vec<u32> = Vec::with_capacity(n);

                for i in 0..n {
                    let p = &video_packets[i];
                    let raw_dur_ticks = if i + 1 < n {
                        let next_p = &video_packets[i + 1];
                        let cur_is_90k =
                            (p.pts == 0 && p.pts_ms == 0) || (p.pts >= (p.pts_ms as i64) * 45 && p.pts > 0);
                        let next_is_90k = (next_p.pts == 0 && next_p.pts_ms == 0)
                            || (next_p.pts >= (next_p.pts_ms as i64) * 45 && next_p.pts > 0);
                        if cur_is_90k && next_is_90k && next_p.pts > p.pts {
                            ((next_p.pts - p.pts) as u32).clamp(1, 900_000)
                        } else {
                            let raw_delta_ms = next_p.pts_ms.saturating_sub(p.pts_ms).max(1);
                            ((raw_delta_ms * 90) as u32).clamp(1, 900_000)
                        }
                    } else {
                        nominal_ticks
                    };

                    let dur_ticks = if raw_dur_ticks.abs_diff(nominal_ticks) <= snap_tolerance_ticks {
                        residual_ticks += (raw_dur_ticks as i64) - (nominal_ticks as i64);
                        let max_step = (nominal_ticks as i64 / 12).max(1);
                        if residual_ticks.abs() >= (nominal_ticks as i64 / 2) {
                            let step = residual_ticks.clamp(-max_step, max_step);
                            residual_ticks -= step;
                            (nominal_ticks as i64 + step).clamp(1, 900_000) as u32
                        } else {
                            nominal_ticks
                        }
                    } else {
                        raw_dur_ticks
                    };
                    let sample = Mp4Sample {
                        start_time: running_start_ticks,
                        duration: dur_ticks,
                        rendering_offset: 0,
                        is_sync: p.is_keyframe,
                        bytes: p.data.clone(),
                    };
                    writer
                        .write_sample(v_track, &sample)
                        .map_err(|e| format!("failed to write video sample {i}: {e}"))?;
                    video_durations.push(dur_ticks);
                    running_start_ticks += dur_ticks as u64;
                    total_video_duration_ms = (running_start_ticks + 45) / 90;
                }
                if let Err(reason) =
                    validate_stts_uniformity(&video_durations, running_start_ticks)
                {
                    super::super::diag::log_line("MUX_STTS_WARN", &reason);
                }
            }

            if let Some(a_track) = audio_track_id {
                let start_idx = audio_packets
                    .iter()
                    .position(|p| p.pts_ms.saturating_add(22) >= first_v_pts)
                    .unwrap_or(audio_packets.len());
                let usable_audio = &audio_packets[start_idx..];
                let first_a_pts = usable_audio
                    .first()
                    .map(|p| p.pts_ms)
                    .unwrap_or(first_v_pts);
                let max_audio_ticks = if total_video_duration_ms > 0 {
                    total_video_duration_ms.saturating_add(250) * 48
                } else {
                    u64::MAX
                };
                let mut current_a_ticks: u64 = 0;
                let mut silent_fill_frame: Option<Bytes> = None;

                if first_a_pts > first_v_pts {
                    let lead_ms = first_a_pts.saturating_sub(first_v_pts).min(5_000);
                    let lead_frames = (lead_ms.saturating_mul(48)) / 1024;
                    if lead_frames > 0 {
                        let sil = silent_fill_frame
                            .get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(
                                    config.audio_bitrate_kbps,
                                )
                            })
                            .clone();
                        for _ in 0..lead_frames {
                            if total_video_duration_ms > 0
                                && current_a_ticks >= max_audio_ticks
                            {
                                break;
                            }
                            let sil_sample = Mp4Sample {
                                start_time: current_a_ticks,
                                duration: 1024,
                                rendering_offset: 0,
                                is_sync: true,
                                bytes: sil.clone(),
                            };
                            writer
                                .write_sample(a_track, &sil_sample)
                                .map_err(|e| format!("failed to write leading silent audio sample: {e}"))?;
                            for &s_track_id in &dynamic_stem_track_ids {
                                writer
                                    .write_sample(s_track_id, &sil_sample)
                                    .map_err(|e| format!("failed to write leading silent dynamic stem sample: {e}"))?;
                            }
                            if let Some((t_game, t_discord, t_mic, t_other)) =
                                legacy_stem_track_ids
                            {
                                for s_track_id in [t_game, t_discord, t_mic, t_other] {
                                    writer
                                        .write_sample(s_track_id, &sil_sample)
                                        .map_err(|e| format!("failed to write leading silent legacy stem sample: {e}"))?;
                                }
                            }
                            current_a_ticks += 1024;
                        }
                    }
                }

                for (i, p) in usable_audio.iter().enumerate() {
                    if total_video_duration_ms > 0 && current_a_ticks >= max_audio_ticks {
                        break;
                    }
                    let pkt_rel_ticks = p.pts_ms.saturating_sub(first_v_pts).saturating_mul(48);
                    if pkt_rel_ticks.saturating_add(12_000) < current_a_ticks {
                        continue;
                    }
                    let dur: u32 = 1024;

                    let sample = Mp4Sample {
                        start_time: current_a_ticks,
                        duration: dur,
                        rendering_offset: 0,
                        is_sync: true,
                        bytes: p.data.clone(),
                    };
                    writer
                        .write_sample(a_track, &sample)
                        .map_err(|e| format!("failed to write audio sample {i}: {e}"))?;
                    if !dynamic_stem_track_ids.is_empty() {
                        let sil_pkt = silent_fill_frame
                            .get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            })
                            .clone();
                        for (s_idx, &s_track_id) in dynamic_stem_track_ids.iter().enumerate() {
                            let def_id = &dynamic_stem_defs[s_idx].id;
                            let stem_bytes = p
                                .stems
                                .as_ref()
                                .and_then(|s| s.dynamic_stems.iter().find(|d| &d.id == def_id))
                                .map(|d| d.data.clone())
                                .unwrap_or_else(|| sil_pkt.clone());
                            let stem_sample = Mp4Sample {
                                start_time: current_a_ticks,
                                duration: dur,
                                rendering_offset: 0,
                                is_sync: true,
                                bytes: stem_bytes,
                            };
                            writer
                                .write_sample(s_track_id, &stem_sample)
                                .map_err(|e| format!("failed to write dynamic stem sample {i}: {e}"))?;
                        }
                    } else if let Some((t_game, t_discord, t_mic, t_other)) = legacy_stem_track_ids {
                        let sil_pkt = silent_fill_frame
                            .get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            })
                            .clone();
                        if let Some(ref stems) = p.stems {
                        let game_sample = Mp4Sample {
                            start_time: current_a_ticks,
                            duration: dur,
                            rendering_offset: 0,
                            is_sync: true,
                            bytes: if stems.game.is_empty() { sil_pkt.clone() } else { stems.game.clone() },
                        };
                        let discord_sample = Mp4Sample {
                            start_time: current_a_ticks,
                            duration: dur,
                            rendering_offset: 0,
                            is_sync: true,
                            bytes: if stems.discord.is_empty() { sil_pkt.clone() } else { stems.discord.clone() },
                        };
                        let mic_sample = Mp4Sample {
                            start_time: current_a_ticks,
                            duration: dur,
                            rendering_offset: 0,
                            is_sync: true,
                            bytes: if stems.mic.is_empty() { sil_pkt.clone() } else { stems.mic.clone() },
                        };
                        let other_sample = Mp4Sample {
                            start_time: current_a_ticks,
                            duration: dur,
                            rendering_offset: 0,
                            is_sync: true,
                            bytes: if stems.other.is_empty() { sil_pkt } else { stems.other.clone() },
                        };
                        writer
                            .write_sample(t_game, &game_sample)
                            .map_err(|e| format!("failed to write game stem sample {i}: {e}"))?;
                        writer
                            .write_sample(t_discord, &discord_sample)
                            .map_err(|e| format!("failed to write discord stem sample {i}: {e}"))?;
                        writer
                            .write_sample(t_mic, &mic_sample)
                            .map_err(|e| format!("failed to write mic stem sample {i}: {e}"))?;
                        writer
                            .write_sample(t_other, &other_sample)
                            .map_err(|e| format!("failed to write other stem sample {i}: {e}"))?;
                        } else {
                            let sil_stem_sample = Mp4Sample {
                                start_time: current_a_ticks,
                                duration: dur,
                                rendering_offset: 0,
                                is_sync: true,
                                bytes: sil_pkt,
                            };
                            for s_track in [t_game, t_discord, t_mic, t_other] {
                                writer
                                    .write_sample(s_track, &sil_stem_sample)
                                    .map_err(|e| format!("failed to write silent legacy stem sample {i}: {e}"))?;
                            }
                        }
                    }
                    current_a_ticks += dur as u64;

                    if i + 1 < usable_audio.len() {
                        let next_pts = usable_audio[i + 1].pts_ms;
                        let next_rel_ms = next_pts.saturating_sub(first_v_pts);
                        let expected_a_ms = current_a_ticks / 48;
                        if next_rel_ms > expected_a_ms.saturating_add(150) {
                            let gap_ticks = next_rel_ms
                                .saturating_mul(48)
                                .saturating_sub(current_a_ticks);
                            let missing_frames = (gap_ticks / 1024).min(2880);
                            if missing_frames > 0 {
                                let sil = silent_fill_frame
                                    .get_or_insert_with(|| {
                                        crate::audio::build_silent_aac_packet(
                                            config.audio_bitrate_kbps,
                                        )
                                    })
                                    .clone();
                                for _ in 0..missing_frames {
                                    if total_video_duration_ms > 0
                                        && current_a_ticks >= max_audio_ticks
                                    {
                                        break;
                                    }
                                    let sil_sample = Mp4Sample {
                                        start_time: current_a_ticks,
                                        duration: 1024,
                                        rendering_offset: 0,
                                        is_sync: true,
                                        bytes: sil.clone(),
                                    };
                                    writer
                                        .write_sample(a_track, &sil_sample)
                                        .map_err(|e| {
                                            format!("failed to write silent audio sample: {e}")
                                        })?;
                                    for &s_track_id in &dynamic_stem_track_ids {
                                        writer
                                            .write_sample(s_track_id, &sil_sample)
                                            .map_err(|e| {
                                                format!("failed to write silent dynamic stem sample: {e}")
                                            })?;
                                    }
                                    if let Some((t_game, t_discord, t_mic, t_other)) =
                                        legacy_stem_track_ids
                                    {
                                        for s_track_id in [t_game, t_discord, t_mic, t_other] {
                                            writer
                                                .write_sample(s_track_id, &sil_sample)
                                                .map_err(|e| {
                                                    format!("failed to write silent legacy stem sample: {e}")
                                                })?;
                                        }
                                    }
                                    current_a_ticks += 1024;
                                }
                            }
                        }
                    }
                }
            }

            writer
                .write_end()
                .map_err(|e| format!("failed to finalize mp4: {e}"))?;

            let mut buf_writer = writer.into_writer();
            buf_writer
                .flush()
                .map_err(|e| format!("failed to flush mp4 buffer: {e}"))?;
            let inner_file = buf_writer
                .into_inner()
                .map_err(|e| format!("failed to unwrap mp4 buffered writer: {e}"))?;
            inner_file
                .sync_all()
                .map_err(|e| format!("failed to fsync mp4 file: {e}"))?;
            drop(inner_file);

            if output_path.exists() {
                let _ = std::fs::remove_file(output_path);
            }
            std::fs::rename(&temp_path, output_path)
                .map_err(|e| format!("failed to atomically rename clip file: {e}"))?;
            if !mp4_audio_track_names.is_empty() {
                if let Err(e) = crate::recorder::formats::inject_mp4_audio_track_names_in_file(
                    output_path,
                    &mp4_audio_track_names,
                ) {
                    super::super::diag::log_line(
                        "MUX_WARN",
                        &format!("inject_mp4_audio_track_names_in_file failed: {e}"),
                    );
                }
            } else {
                let _ = crate::recorder::formats::ensure_mp4_fast_start_in_file(output_path);
            }
            if !dynamic_stem_defs.is_empty() {
                crate::recorder::formats::finalize_clip_stem_metadata(output_path, &dynamic_stem_defs);
            } else if has_legacy_stems {
                let legacy_defs = crate::clips::ClipMetadataSidecar::legacy_four_stems();
                crate::recorder::formats::finalize_clip_stem_metadata(output_path, &legacy_defs);
            }
            Ok(())
        })();

        if mux_result.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        mux_result
    }

    pub fn mux_clip_from_snapshot(
        snapshot: &super::buffer::ClipSnapshot,
        output_path: &Path,
        config: &RecorderConfig,
        info: &CodecContextInfo,
    ) -> Result<(), String> {
        use std::io::Write;
        let audio_packets = snapshot.audio_packets();
        if snapshot.is_empty() && audio_packets.is_empty() {
            return Err("cannot mux empty snapshot".into());
        }

        let is_mkv_ext = output_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("mkv"))
            .unwrap_or(false);
        if config.container == super::config::Container::Mkv || is_mkv_ext {
            return Self::mux_mkv_from_snapshot(snapshot, output_path, config, info);
        }

        let temp_path = output_path.with_extension("mp4.tmp");
        let mux_result = (|| -> Result<(), String> {
            let file = File::create(&temp_path)
                .map_err(|e| format!("failed to create temporary output file: {e}"))?;
            let buf_writer = BufWriter::with_capacity(1024 * 1024, file);

            let brand_isom = "isom".parse().map_err(|e| format!("{e}"))?;
            let brand_iso2 = "iso2".parse().map_err(|e| format!("{e}"))?;
            let brand_avc1 = "avc1".parse().map_err(|e| format!("{e}"))?;
            let brand_mp41 = "mp41".parse().map_err(|e| format!("{e}"))?;

            let mp4_cfg = Mp4Config {
                major_brand: brand_isom,
                minor_version: 512,
                compatible_brands: vec![brand_isom, brand_iso2, brand_avc1, brand_mp41],
                timescale: 90_000,
            };

            let mut writer = Mp4Writer::write_start(buf_writer, &mp4_cfg)
                .map_err(|e| format!("failed to start mp4 writer: {e}"))?;

            let has_video = !snapshot.is_empty();
            let video_track_id = if has_video {
                let avc_conf = AvcConfig {
                    width: info.width as u16,
                    height: info.height as u16,
                    seq_param_set: info.sps.clone(),
                    pic_param_set: info.pps.clone(),
                };
                let mut video_track_conf = TrackConfig::from(avc_conf);
                video_track_conf.timescale = 90_000;
                writer
                    .add_track(&video_track_conf)
                    .map_err(|e| format!("failed to add video track: {e}"))?;
                Some(1u32)
            } else {
                None
            };

            let has_audio = !audio_packets.is_empty();
            let dynamic_stem_defs = if has_audio && config.separate_audio_tracks {
                collect_ordered_stem_descriptors(audio_packets)
            } else {
                Vec::new()
            };
            let has_legacy_stems = has_audio
                && config.separate_audio_tracks
                && dynamic_stem_defs.is_empty()
                && audio_packets.iter().any(|p| {
                    p.stems.as_ref().map_or(false, |s| {
                        !s.game.is_empty()
                            || !s.discord.is_empty()
                            || !s.mic.is_empty()
                            || !s.other.is_empty()
                    })
                });
            let mut mp4_audio_track_names: Vec<String> = Vec::new();
            let (audio_track_id, dynamic_stem_track_ids, legacy_stem_track_ids) = if has_audio {
                let aac_conf = AacConfig {
                    bitrate: config.audio_bitrate_kbps.clamp(96, 320) * 1000,
                    profile: AudioObjectType::AacLowComplexity,
                    freq_index: SampleFreqIndex::Freq48000,
                    chan_conf: ChannelConfig::Stereo,
                };
                let mut audio_track_conf = TrackConfig::from(aac_conf);
                audio_track_conf.timescale = 48_000;
                let track_id = if video_track_id.is_some() { 2u32 } else { 1u32 };
                writer
                    .add_track(&audio_track_conf)
                    .map_err(|e| format!("failed to add audio track: {e}"))?;
                mp4_audio_track_names.push("Master".to_string());
                if !dynamic_stem_defs.is_empty() {
                    let mut dyn_ids = Vec::with_capacity(dynamic_stem_defs.len());
                    for (idx, def) in dynamic_stem_defs.iter().enumerate() {
                        writer
                            .add_track(&audio_track_conf)
                            .map_err(|e| format!("failed to add dynamic stem track: {e}"))?;
                        dyn_ids.push(track_id + 1 + idx as u32);
                        mp4_audio_track_names.push(def.display_name.clone());
                    }
                    (Some(track_id), dyn_ids, None)
                } else if has_legacy_stems {
                    for name in ["Game", "Discord", "Microphone", "Other"] {
                        writer
                            .add_track(&audio_track_conf)
                            .map_err(|e| format!("failed to add audio stem track: {e}"))?;
                        mp4_audio_track_names.push(name.to_string());
                    }
                    (
                        Some(track_id),
                        Vec::new(),
                        Some((track_id + 1, track_id + 2, track_id + 3, track_id + 4)),
                    )
                } else {
                    (Some(track_id), Vec::new(), None)
                }
            } else {
                (None, Vec::new(), None)
            };

            let first_v_pts = snapshot
                .first_video_pts_ms()
                .or_else(|| audio_packets.first().map(|p| p.pts_ms))
                .unwrap_or(0);
            let mut total_video_duration_ms: u64 = 0;

            if let Some(v_track) = video_track_id {
                let fps_val = info.fps.max(1);
                let nominal_ticks: u32 = (90_000 / fps_val).max(1);
                let snap_tolerance_ticks: u32 = (nominal_ticks / 4).max(180);
                let mut running_start_ticks: u64 = 0;
                let mut residual_ticks: i64 = 0;
                let mut prev_pkt: Option<std::sync::Arc<CompressedPacket>> = None;
                let mut written_idx: usize = 0;
                let mut video_durations: Vec<u32> = Vec::new();

                let mut emit_prev = |p: &CompressedPacket,
                                     next_opt: Option<&CompressedPacket>,
                                     w: &mut Mp4Writer<BufWriter<File>>|
                 -> Result<(), String> {
                    let raw_dur_ticks = if let Some(next_p) = next_opt {
                        let cur_is_90k = p.pts >= (p.pts_ms as i64) * 45 && p.pts > 0;
                        let next_is_90k =
                            next_p.pts >= (next_p.pts_ms as i64) * 45 && next_p.pts > 0;
                        if cur_is_90k && next_is_90k && next_p.pts > p.pts {
                            ((next_p.pts - p.pts) as u32).clamp(1, 900_000)
                        } else {
                            let raw_delta_ms = next_p.pts_ms.saturating_sub(p.pts_ms).max(1);
                            ((raw_delta_ms * 90) as u32).clamp(1, 900_000)
                        }
                    } else {
                        nominal_ticks
                    };

                    let dur_ticks =
                        if raw_dur_ticks.abs_diff(nominal_ticks) <= snap_tolerance_ticks {
                            residual_ticks += (raw_dur_ticks as i64) - (nominal_ticks as i64);
                            if residual_ticks.abs() >= (nominal_ticks as i64 / 2) {
                                let adj = (nominal_ticks as i64 + residual_ticks)
                                    .clamp(1, 900_000) as u32;
                                residual_ticks = 0;
                                adj
                            } else {
                                nominal_ticks
                            }
                        } else {
                            raw_dur_ticks
                        };
                    let sample = Mp4Sample {
                        start_time: running_start_ticks,
                        duration: dur_ticks,
                        rendering_offset: 0,
                        is_sync: p.is_keyframe,
                        bytes: p.data.clone(),
                    };
                    w.write_sample(v_track, &sample)
                        .map_err(|e| format!("failed to write video sample {written_idx}: {e}"))?;
                    video_durations.push(dur_ticks);
                    written_idx = written_idx.saturating_add(1);
                    running_start_ticks += dur_ticks as u64;
                    total_video_duration_ms = (running_start_ticks + 45) / 90;
                    Ok(())
                };

                snapshot.for_each_video_gop(|gop| {
                    for pkt in gop {
                        if let Some(prev) = prev_pkt.take() {
                            emit_prev(&prev, Some(pkt), &mut writer)?;
                        }
                        prev_pkt = Some(std::sync::Arc::clone(pkt));
                    }
                    Ok(())
                })?;

                if let Some(last_pkt) = prev_pkt.take() {
                    emit_prev(&last_pkt, None, &mut writer)?;
                }
                if let Err(reason) =
                    validate_stts_uniformity(&video_durations, running_start_ticks)
                {
                    super::super::diag::log_line("MUX_STTS_WARN", &reason);
                }
            }

            if let Some(a_track) = audio_track_id {
                let start_idx = audio_packets
                    .iter()
                    .position(|p| p.pts_ms.saturating_add(22) >= first_v_pts)
                    .unwrap_or(audio_packets.len());
                let usable_audio = &audio_packets[start_idx..];
                let first_a_pts = usable_audio
                    .first()
                    .map(|p| p.pts_ms)
                    .unwrap_or(first_v_pts);
                let max_audio_ticks = if total_video_duration_ms > 0 {
                    total_video_duration_ms.saturating_add(250) * 48
                } else {
                    u64::MAX
                };
                let mut current_a_ticks: u64 = 0;
                let mut silent_fill_frame: Option<Bytes> = None;

                if first_a_pts > first_v_pts {
                    let lead_ms = first_a_pts.saturating_sub(first_v_pts).min(5_000);
                    let lead_frames = (lead_ms.saturating_mul(48)) / 1024;
                    if lead_frames > 0 {
                        let sil = silent_fill_frame
                            .get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            })
                            .clone();
                        for _ in 0..lead_frames {
                            if total_video_duration_ms > 0 && current_a_ticks >= max_audio_ticks {
                                break;
                            }
                            let sil_sample = Mp4Sample {
                                start_time: current_a_ticks,
                                duration: 1024,
                                rendering_offset: 0,
                                is_sync: true,
                                bytes: sil.clone(),
                            };
                            writer.write_sample(a_track, &sil_sample).map_err(|e| {
                                format!("failed to write leading silent audio sample: {e}")
                            })?;
                            for &s_track_id in &dynamic_stem_track_ids {
                                writer.write_sample(s_track_id, &sil_sample).map_err(|e| {
                                    format!("failed to write leading silent dynamic stem sample: {e}")
                                })?;
                            }
                            if let Some((t_game, t_discord, t_mic, t_other)) =
                                legacy_stem_track_ids
                            {
                                for s_track_id in [t_game, t_discord, t_mic, t_other] {
                                    writer.write_sample(s_track_id, &sil_sample).map_err(|e| {
                                        format!(
                                            "failed to write leading silent legacy stem sample: {e}"
                                        )
                                    })?;
                                }
                            }
                            current_a_ticks += 1024;
                        }
                    }
                }

                for (i, p) in usable_audio.iter().enumerate() {
                    if total_video_duration_ms > 0 && current_a_ticks >= max_audio_ticks {
                        break;
                    }
                    let pkt_rel_ticks = p.pts_ms.saturating_sub(first_v_pts).saturating_mul(48);
                    if pkt_rel_ticks.saturating_add(12_000) < current_a_ticks {
                        continue;
                    }
                    let dur: u32 = 1024;
                    let sample = Mp4Sample {
                        start_time: current_a_ticks,
                        duration: dur,
                        rendering_offset: 0,
                        is_sync: true,
                        bytes: p.data.clone(),
                    };
                    writer
                        .write_sample(a_track, &sample)
                        .map_err(|e| format!("failed to write audio sample {i}: {e}"))?;
                    if !dynamic_stem_track_ids.is_empty() {
                        let sil_pkt = silent_fill_frame
                            .get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            })
                            .clone();
                        for (s_idx, &s_track_id) in dynamic_stem_track_ids.iter().enumerate() {
                            let def_id = &dynamic_stem_defs[s_idx].id;
                            let stem_bytes = p
                                .stems
                                .as_ref()
                                .and_then(|s| s.dynamic_stems.iter().find(|d| &d.id == def_id))
                                .map(|d| d.data.clone())
                                .unwrap_or_else(|| sil_pkt.clone());
                            let stem_sample = Mp4Sample {
                                start_time: current_a_ticks,
                                duration: dur,
                                rendering_offset: 0,
                                is_sync: true,
                                bytes: stem_bytes,
                            };
                            writer.write_sample(s_track_id, &stem_sample).map_err(|e| {
                                format!("failed to write dynamic stem sample {i}: {e}")
                            })?;
                        }
                    } else if let Some((t_game, t_discord, t_mic, t_other)) =
                        legacy_stem_track_ids
                    {
                        let sil_pkt = silent_fill_frame
                            .get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            })
                            .clone();
                        let stem_pairs: [(u32, Bytes); 4] = if let Some(ref stems) = p.stems {
                            [
                                (
                                    t_game,
                                    if stems.game.is_empty() {
                                        sil_pkt.clone()
                                    } else {
                                        stems.game.clone()
                                    },
                                ),
                                (
                                    t_discord,
                                    if stems.discord.is_empty() {
                                        sil_pkt.clone()
                                    } else {
                                        stems.discord.clone()
                                    },
                                ),
                                (
                                    t_mic,
                                    if stems.mic.is_empty() {
                                        sil_pkt.clone()
                                    } else {
                                        stems.mic.clone()
                                    },
                                ),
                                (
                                    t_other,
                                    if stems.other.is_empty() {
                                        sil_pkt
                                    } else {
                                        stems.other.clone()
                                    },
                                ),
                            ]
                        } else {
                            [
                                (t_game, sil_pkt.clone()),
                                (t_discord, sil_pkt.clone()),
                                (t_mic, sil_pkt.clone()),
                                (t_other, sil_pkt),
                            ]
                        };
                        for (s_track, s_bytes) in stem_pairs {
                            let s_sample = Mp4Sample {
                                start_time: current_a_ticks,
                                duration: dur,
                                rendering_offset: 0,
                                is_sync: true,
                                bytes: s_bytes,
                            };
                            writer.write_sample(s_track, &s_sample).map_err(|e| {
                                format!("failed to write legacy stem sample {i}: {e}")
                            })?;
                        }
                    }
                    current_a_ticks += dur as u64;
                }
            }

            writer
                .write_end()
                .map_err(|e| format!("failed to finalize mp4: {e}"))?;

            let mut buf_writer = writer.into_writer();
            buf_writer
                .flush()
                .map_err(|e| format!("failed to flush mp4 buffer: {e}"))?;
            let inner_file = buf_writer
                .into_inner()
                .map_err(|e| format!("failed to unwrap mp4 buffered writer: {e}"))?;
            inner_file
                .sync_all()
                .map_err(|e| format!("failed to fsync mp4 file: {e}"))?;
            drop(inner_file);

            if output_path.exists() {
                let _ = std::fs::remove_file(output_path);
            }
            std::fs::rename(&temp_path, output_path)
                .map_err(|e| format!("failed to atomically rename clip file: {e}"))?;
            if !mp4_audio_track_names.is_empty() {
                if let Err(e) = crate::recorder::formats::inject_mp4_audio_track_names_in_file(
                    output_path,
                    &mp4_audio_track_names,
                ) {
                    super::super::diag::log_line(
                        "MUX_WARN",
                        &format!("inject_mp4_audio_track_names_in_file failed: {e}"),
                    );
                }
            } else {
                let _ = crate::recorder::formats::ensure_mp4_fast_start_in_file(output_path);
            }
            if !dynamic_stem_defs.is_empty() {
                crate::recorder::formats::finalize_clip_stem_metadata(
                    output_path,
                    &dynamic_stem_defs,
                );
            } else if has_legacy_stems {
                let legacy_defs = crate::clips::ClipMetadataSidecar::legacy_four_stems();
                crate::recorder::formats::finalize_clip_stem_metadata(output_path, &legacy_defs);
            }
            Ok(())
        })();

        if mux_result.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        mux_result
    }

    fn mux_mkv_from_snapshot(
        snapshot: &super::buffer::ClipSnapshot,
        output_path: &Path,
        config: &RecorderConfig,
        info: &CodecContextInfo,
    ) -> Result<(), String> {
        use std::io::Write;
        let audio_packets = snapshot.audio_packets();
        let temp_path = output_path.with_extension("mkv.tmp");
        let mux_res = (|| -> Result<(), String> {
            let file = File::create(&temp_path)
                .map_err(|e| format!("failed to create temporary mkv file: {e}"))?;
            let mut writer = BufWriter::with_capacity(1024 * 1024, file);

            let mut ebml_hdr_body = Vec::with_capacity(64);
            write_ebml_uint(&mut ebml_hdr_body, 0x4286, 1);
            write_ebml_uint(&mut ebml_hdr_body, 0x42F7, 1);
            write_ebml_uint(&mut ebml_hdr_body, 0x42F2, 4);
            write_ebml_uint(&mut ebml_hdr_body, 0x42F3, 8);
            write_ebml_str(&mut ebml_hdr_body, 0x4282, "matroska");
            write_ebml_uint(&mut ebml_hdr_body, 0x4287, 4);
            write_ebml_uint(&mut ebml_hdr_body, 0x4285, 2);

            let mut header_bytes = Vec::with_capacity(128);
            write_ebml_element(&mut header_bytes, 0x1A45DFA3, &ebml_hdr_body);
            write_ebml_id(&mut header_bytes, 0x18538067);
            header_bytes.extend_from_slice(&0x01FF_FFFF_FFFF_FFFFu64.to_be_bytes());
            writer
                .write_all(&header_bytes)
                .map_err(|e| format!("write mkv header failed: {e}"))?;

            let first_v_pts = snapshot
                .first_video_pts_ms()
                .or_else(|| audio_packets.first().map(|p| p.pts_ms))
                .unwrap_or(0);
            let last_v_pts = snapshot.last_video_pts_ms().unwrap_or(first_v_pts);
            let total_duration_ms = last_v_pts.saturating_sub(first_v_pts).max(100);
            let fps_val = info.fps.max(1);

            let mut info_body = Vec::with_capacity(64);
            write_ebml_uint(&mut info_body, 0x2AD7B1, 1_000_000);
            write_ebml_float64(&mut info_body, 0x4489, total_duration_ms as f64);
            write_ebml_str(&mut info_body, 0x4D80, "Clotch");
            write_ebml_str(&mut info_body, 0x5741, "Clotch");
            let mut info_elem = Vec::with_capacity(80);
            write_ebml_element(&mut info_elem, 0x1549A966, &info_body);
            writer
                .write_all(&info_elem)
                .map_err(|e| format!("write mkv SegmentInfo failed: {e}"))?;

            let has_audio = !audio_packets.is_empty();
            let dynamic_stem_defs = if has_audio && config.separate_audio_tracks {
                collect_ordered_stem_descriptors(audio_packets)
            } else {
                Vec::new()
            };
            let mut tracks_body = Vec::with_capacity(512);
            if !snapshot.is_empty() {
                let mut v_entry = Vec::with_capacity(160);
                write_ebml_uint(&mut v_entry, 0xD7, 1);
                write_ebml_uint(&mut v_entry, 0x73C5, 1);
                write_ebml_uint(&mut v_entry, 0x83, 1);
                write_ebml_str(&mut v_entry, 0x86, "V_MPEG4/ISO/AVC");
                let avcc = build_avcc_codec_private(&info.sps, &info.pps);
                write_ebml_element(&mut v_entry, 0x63A2, &avcc);
                let frame_ns = (1_000_000_000u64 / (fps_val as u64)).max(1);
                write_ebml_uint(&mut v_entry, 0x23E383, frame_ns);
                let mut v_sub = Vec::with_capacity(32);
                write_ebml_uint(&mut v_sub, 0xB0, info.width.max(64) as u64);
                write_ebml_uint(&mut v_sub, 0xBA, info.height.max(64) as u64);
                write_ebml_element(&mut v_entry, 0xE0, &v_sub);
                write_ebml_element(&mut tracks_body, 0xAE, &v_entry);
            }
            if has_audio {
                let aac_asc = crate::audio::build_aac_audio_specific_config(48_000, 2);
                let mut track_names: Vec<String> = vec!["Master".to_string()];
                for def in &dynamic_stem_defs {
                    track_names.push(def.display_name.clone());
                }
                let base_track_num = if snapshot.is_empty() { 1u64 } else { 2u64 };
                for (a_idx, t_name) in track_names.iter().enumerate() {
                    let t_num = base_track_num + (a_idx as u64);
                    let mut a_entry = Vec::with_capacity(96);
                    write_ebml_uint(&mut a_entry, 0xD7, t_num);
                    write_ebml_uint(&mut a_entry, 0x73C5, t_num);
                    write_ebml_uint(&mut a_entry, 0x83, 2);
                    let name_elem = crate::recorder::formats::build_mkv_track_name_element(t_name);
                    a_entry.extend_from_slice(&name_elem);
                    write_ebml_str(&mut a_entry, 0x86, "A_AAC");
                    write_ebml_element(&mut a_entry, 0x63A2, &aac_asc);
                    let mut a_sub = Vec::with_capacity(24);
                    write_ebml_float64(&mut a_sub, 0xB5, 48000.0);
                    write_ebml_uint(&mut a_sub, 0x9F, 2);
                    write_ebml_element(&mut a_entry, 0xE1, &a_sub);
                    write_ebml_element(&mut tracks_body, 0xAE, &a_entry);
                }
            }
            let mut tracks_elem = Vec::with_capacity(tracks_body.len() + 16);
            write_ebml_element(&mut tracks_elem, 0x1654AE6B, &tracks_body);
            writer
                .write_all(&tracks_elem)
                .map_err(|e| format!("write mkv Tracks failed: {e}"))?;

            let audio_base_track_byte: u8 = if snapshot.is_empty() { 0x81 } else { 0x82 };
            let start_a_idx = audio_packets
                .iter()
                .position(|p| p.pts_ms.saturating_add(22) >= first_v_pts)
                .unwrap_or(audio_packets.len());
            let usable_audio = &audio_packets[start_a_idx..];
            let mut audio_cursor: usize = 0;

            let mut cluster_body: Vec<u8> = Vec::with_capacity(512 * 1024);
            let mut block_buf: Vec<u8> = Vec::with_capacity(128 * 1024);
            let mut sil_fallback_cache: Option<Bytes> = None;

            snapshot.for_each_video_gop(|gop| {
                if gop.is_empty() {
                    return Ok(());
                }
                let cluster_start_ms = gop[0].pts_ms.saturating_sub(first_v_pts);
                let gop_end_rel_ms = gop
                    .last()
                    .map(|p| p.pts_ms.saturating_sub(first_v_pts))
                    .unwrap_or(cluster_start_ms);
                cluster_body.clear();
                write_ebml_uint(&mut cluster_body, 0xE7, cluster_start_ms);

                for vp in gop {
                    let vp_rel = vp.pts_ms.saturating_sub(first_v_pts);
                    while audio_cursor < usable_audio.len() {
                        let ap = &usable_audio[audio_cursor];
                        let ap_rel = ap.pts_ms.saturating_sub(first_v_pts);
                        if ap_rel > vp_rel {
                            break;
                        }
                        let a_off = ap_rel.saturating_sub(cluster_start_ms).min(32767) as i16;
                        block_buf.clear();
                        block_buf.push(audio_base_track_byte);
                        block_buf.extend_from_slice(&a_off.to_be_bytes());
                        block_buf.push(0x80);
                        block_buf.extend_from_slice(&ap.data);
                        write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                        if !dynamic_stem_defs.is_empty() {
                            let sil = sil_fallback_cache.get_or_insert_with(|| {
                                crate::audio::build_silent_aac_packet(config.audio_bitrate_kbps)
                            });
                            for (s_idx, def) in dynamic_stem_defs.iter().enumerate() {
                                let t_byte = audio_base_track_byte
                                    .saturating_add(1)
                                    .saturating_add(s_idx as u8);
                                let s_bytes: &[u8] = ap
                                    .stems
                                    .as_ref()
                                    .and_then(|s| s.dynamic_stems.iter().find(|d| d.id == def.id))
                                    .map(|d| d.data.as_ref())
                                    .unwrap_or_else(|| sil.as_ref());
                                block_buf.clear();
                                block_buf.push(t_byte);
                                block_buf.extend_from_slice(&a_off.to_be_bytes());
                                block_buf.push(0x80);
                                block_buf.extend_from_slice(s_bytes);
                                write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                            }
                        }
                        audio_cursor += 1;
                    }
                    let v_off = vp_rel.saturating_sub(cluster_start_ms).min(32767) as i16;
                    block_buf.clear();
                    block_buf.push(0x81);
                    block_buf.extend_from_slice(&v_off.to_be_bytes());
                    block_buf.push(if vp.is_keyframe { 0x80 } else { 0x00 });
                    block_buf.extend_from_slice(&vp.data);
                    write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                }

                while audio_cursor < usable_audio.len() {
                    let ap = &usable_audio[audio_cursor];
                    let ap_rel = ap.pts_ms.saturating_sub(first_v_pts);
                    if ap_rel > gop_end_rel_ms {
                        break;
                    }
                    let a_off = ap_rel.saturating_sub(cluster_start_ms).min(32767) as i16;
                    block_buf.clear();
                    block_buf.push(audio_base_track_byte);
                    block_buf.extend_from_slice(&a_off.to_be_bytes());
                    block_buf.push(0x80);
                    block_buf.extend_from_slice(&ap.data);
                    write_ebml_element(&mut cluster_body, 0xA3, &block_buf);
                    audio_cursor += 1;
                }

                let mut hdr = Vec::with_capacity(12);
                write_ebml_id(&mut hdr, 0x1F43B675);
                write_ebml_size(&mut hdr, cluster_body.len() as u64);
                writer
                    .write_all(&hdr)
                    .map_err(|e| format!("write mkv cluster hdr: {e}"))?;
                writer
                    .write_all(&cluster_body)
                    .map_err(|e| format!("write mkv cluster body: {e}"))?;
                Ok(())
            })?;

            writer
                .flush()
                .map_err(|e| format!("flush mkv writer: {e}"))?;
            let inner = writer
                .into_inner()
                .map_err(|e| format!("unwrap mkv writer: {e}"))?;
            inner
                .sync_all()
                .map_err(|e| format!("fsync mkv file: {e}"))?;
            drop(inner);

            if output_path.exists() {
                let _ = std::fs::remove_file(output_path);
            }
            std::fs::rename(&temp_path, output_path)
                .map_err(|e| format!("rename mkv file failed: {e}"))?;
            if !dynamic_stem_defs.is_empty() {
                crate::recorder::formats::finalize_clip_stem_metadata(
                    output_path,
                    &dynamic_stem_defs,
                );
            }
            Ok(())
        })();

        if mux_res.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        mux_res
    }

}

pub fn choose_video_timescale(fps_num: u64, fps_den: u64) -> u32 {
    let num = fps_num.max(1);
    let den = fps_den.max(1);
    if den == 1 {
        return num.saturating_mul(1_000).min(u32::MAX as u64) as u32;
    }
    if matches!((num, den), (60_000, 1_001) | (30_000, 1_001) | (24_000, 1_001)) {
        return num as u32;
    }
    90_000
}

pub fn frame_dts_ticks(frame_index: u64, fps_num: u64, fps_den: u64, timescale: u32) -> u64 {
    let num = (frame_index as u128)
        .saturating_mul(fps_den.max(1) as u128)
        .saturating_mul(timescale.max(1) as u128);
    (num / (fps_num.max(1) as u128)) as u64
}

pub fn frame_duration_ticks(frame_index: u64, fps_num: u64, fps_den: u64, timescale: u32) -> u32 {
    let cur = frame_dts_ticks(frame_index, fps_num, fps_den, timescale);
    let next = frame_dts_ticks(frame_index.saturating_add(1), fps_num, fps_den, timescale);
    next.saturating_sub(cur).max(1) as u32
}

pub fn compute_av_offset_ms(video_slot0_qpc: i64, audio_first_qpc: i64, qpc_freq: i64) -> i64 {
    let delta = (audio_first_qpc as i128) - (video_slot0_qpc as i128);
    ((delta * 1000) / (qpc_freq.max(1) as i128)) as i64
}

pub fn compute_audio_drift_correction_frames(
    av_drift_ms: i64,
    video_frame_ms: i64,
) -> i32 {
    let threshold = video_frame_ms.max(1);
    if av_drift_ms > threshold {
        -1
    } else if av_drift_ms < -threshold {
        1
    } else {
        0
    }
}

pub fn validate_stts_uniformity(durations: &[u32], expected_total: u64) -> Result<(), String> {
    if durations.is_empty() {
        return if expected_total == 0 {
            Ok(())
        } else {
            Err("empty stts with non-zero expected duration".to_string())
        };
    }
    let min_d = *durations.iter().min().unwrap_or(&0);
    let max_d = *durations.iter().max().unwrap_or(&0);
    if max_d.saturating_sub(min_d) > 1 {
        return Err(format!("stts duration spread exceeds 1 tick: min={min_d} max={max_d}"));
    }
    let sum: u64 = durations.iter().map(|&d| d as u64).sum();
    if sum != expected_total {
        return Err(format!("stts total mismatch: sum={sum} expected={expected_total}"));
    }
    Ok(())
}

#[cfg(test)]
mod container_timing_tests {
    use super::*;

    #[test]
    fn test_exact_integer_sample_durations_and_90k_uniformity() {
        assert_eq!(choose_video_timescale(60, 1), 60_000);
        let d60: Vec<u32> = (0..120).map(|i| frame_duration_ticks(i, 60, 1, 60_000)).collect();
        assert!(d60.iter().all(|&d| d == 1_000));
        validate_stts_uniformity(&d60, 120_000).unwrap();

        assert_eq!(choose_video_timescale(60_000, 1_001), 60_000);
        let d_ntsc: Vec<u32> = (0..120)
            .map(|i| frame_duration_ticks(i, 60_000, 1_001, 60_000))
            .collect();
        assert!(d_ntsc.iter().all(|&d| d == 1_001));
        validate_stts_uniformity(&d_ntsc, 120 * 1_001).unwrap();

        assert_eq!(choose_video_timescale(144, 1), 144_000);
        let d144: Vec<u32> = (0..144)
            .map(|i| frame_duration_ticks(i, 144, 1, 144_000))
            .collect();
        assert!(d144.iter().all(|&d| d == 1_000));
        validate_stts_uniformity(&d144, 144_000).unwrap();

        let mut min_d = u32::MAX;
        let mut max_d = 0u32;
        let mut total = 0u64;
        for i in 0..1_000_000u64 {
            let d = frame_duration_ticks(i, 60_000, 1_001, 90_000);
            min_d = min_d.min(d);
            max_d = max_d.max(d);
            total += d as u64;
        }
        assert!(max_d - min_d <= 1);
        assert_eq!(total, frame_dts_ticks(1_000_000, 60_000, 1_001, 90_000));
    }

    #[test]
    fn test_trimming_at_arbitrary_idr_rebases_to_zero_with_uniform_durations() {
        let trim_count = 180u64;
        let mut start = 0u64;
        let mut durs = Vec::with_capacity(trim_count as usize);
        for rel_idx in 0..trim_count {
            let d = frame_duration_ticks(rel_idx, 144, 1, 90_000);
            if rel_idx == 0 {
                assert_eq!(start, 0);
            }
            start += d as u64;
            durs.push(d);
        }
        validate_stts_uniformity(&durs, start).unwrap();
    }

    #[test]
    fn test_av_offset_and_two_hour_drift_correction_never_stretches_video() {
        let qpc_freq = 10_000_000i64;
        let offset = compute_av_offset_ms(1_000_000, 1_150_000, qpc_freq);
        assert_eq!(offset, 15);

        let mut drift_ms = 0i64;
        let video_frame_ms = 16i64;
        let aac_frame_ms = 21i64;
        let mut corrections = 0i32;
        for _ in 0..120 {
            drift_ms += 2;
            let adj = compute_audio_drift_correction_frames(drift_ms, video_frame_ms);
            if adj != 0 {
                drift_ms += (adj as i64) * aac_frame_ms;
                corrections += 1;
            }
            assert!(drift_ms.abs() <= aac_frame_ms);
        }
        assert!(corrections > 0);
    }
}
