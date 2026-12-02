#![allow(dead_code, unused_imports)]
pub use crate::recorder::engine::config::Container;

pub fn build_mkv_track_name_element(name: &str) -> Vec<u8> {
    let bytes = name.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len + 6);
    out.push(0x53);
    out.push(0x6E);
    if len < 0x7F {
        out.push(0x80 | (len as u8));
    } else if len < 0x3FFF {
        out.push(0x40 | (((len >> 8) as u8) & 0x3F));
        out.push((len & 0xFF) as u8);
    } else if len < 0x1F_FFFF {
        out.push(0x20 | (((len >> 16) as u8) & 0x1F));
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
    } else {
        let v = 0x1000_0000u32 | ((len as u32) & 0x0FFF_FFFF);
        out.extend_from_slice(&v.to_be_bytes());
    }
    out.extend_from_slice(bytes);
    out
}

fn encode_ebml_vint_len(len: usize, out: &mut Vec<u8>) {
    if len < 0x7F {
        out.push(0x80 | (len as u8));
    } else if len < 0x3FFF {
        out.push(0x40 | (((len >> 8) as u8) & 0x3F));
        out.push((len & 0xFF) as u8);
    } else if len < 0x1F_FFFF {
        out.push(0x20 | (((len >> 16) as u8) & 0x1F));
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
    } else {
        let v = 0x1000_0000u32 | ((len as u32) & 0x0FFF_FFFF);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

pub fn build_mkv_clotch_meta_tag_element(json_meta: &str) -> Vec<u8> {
    let tag_name = b"CLOTCH_META";
    let tag_val = json_meta.as_bytes();

    let mut simple_tag_body = Vec::with_capacity(tag_name.len() + tag_val.len() + 16);
    simple_tag_body.push(0x45);
    simple_tag_body.push(0xA3);
    encode_ebml_vint_len(tag_name.len(), &mut simple_tag_body);
    simple_tag_body.extend_from_slice(tag_name);

    simple_tag_body.push(0x44);
    simple_tag_body.push(0x87);
    encode_ebml_vint_len(tag_val.len(), &mut simple_tag_body);
    simple_tag_body.extend_from_slice(tag_val);

    let mut tag_body = Vec::with_capacity(simple_tag_body.len() + 16);
    tag_body.push(0x63);
    tag_body.push(0xC0);
    tag_body.push(0x80);
    tag_body.push(0x67);
    tag_body.push(0xC8);
    encode_ebml_vint_len(simple_tag_body.len(), &mut tag_body);
    tag_body.extend_from_slice(&simple_tag_body);

    let mut tags_body = Vec::with_capacity(tag_body.len() + 8);
    tags_body.push(0x73);
    tags_body.push(0x73);
    encode_ebml_vint_len(tag_body.len(), &mut tags_body);
    tags_body.extend_from_slice(&tag_body);

    let mut tags_elem = Vec::with_capacity(tags_body.len() + 10);
    tags_elem.extend_from_slice(&[0x12, 0x54, 0xC3, 0x67]);
    encode_ebml_vint_len(tags_body.len(), &mut tags_elem);
    tags_elem.extend_from_slice(&tags_body);
    tags_elem
}

fn strip_udta_atoms_from_trak_payload(trak_payload: &[u8]) -> Vec<u8> {
    let mut cleaned = Vec::with_capacity(trak_payload.len());
    let mut pos = 0usize;
    while pos + 8 <= trak_payload.len() {
        let sz = u32::from_be_bytes([
            trak_payload[pos],
            trak_payload[pos + 1],
            trak_payload[pos + 2],
            trak_payload[pos + 3],
        ]) as usize;
        if sz < 8 || pos + sz > trak_payload.len() {
            cleaned.extend_from_slice(&trak_payload[pos..]);
            break;
        }
        let kind = &trak_payload[pos + 4..pos + 8];
        if kind != b"udta" {
            cleaned.extend_from_slice(&trak_payload[pos..pos + sz]);
        }
        pos += sz;
    }
    cleaned
}

pub fn build_mp4_udta_name_atom(name: &str) -> Vec<u8> {
    let payload = name.as_bytes();
    let name_atom_len = (8 + payload.len()) as u32;
    let udta_atom_len = name_atom_len + 8;
    let mut out = Vec::with_capacity(udta_atom_len as usize);
    out.extend_from_slice(&udta_atom_len.to_be_bytes());
    out.extend_from_slice(b"udta");
    out.extend_from_slice(&name_atom_len.to_be_bytes());
    out.extend_from_slice(b"name");
    out.extend_from_slice(payload);
    out
}

pub fn build_mp4_clotch_meta_udta_atom(json_meta: &str) -> Vec<u8> {
    let payload = json_meta.as_bytes();
    let clot_atom_len = (8 + payload.len()) as u32;
    let udta_atom_len = clot_atom_len + 8;
    let mut out = Vec::with_capacity(udta_atom_len as usize);
    out.extend_from_slice(&udta_atom_len.to_be_bytes());
    out.extend_from_slice(b"udta");
    out.extend_from_slice(&clot_atom_len.to_be_bytes());
    out.extend_from_slice(b"clot");
    out.extend_from_slice(payload);
    out
}

static FILE_MUTATION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn safe_replace_file(
    tmp_path: &std::path::Path,
    target_path: &std::path::Path,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lpexistingfilename: *const u16,
                lpnewfilename: *const u16,
                dwflags: u32,
            ) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let src_w: Vec<u16> = tmp_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = target_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        for attempt in 0..4u32 {
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                return Ok(());
            }
            if attempt < 3 {
                std::thread::sleep(std::time::Duration::from_millis(25 * (attempt as u64 + 1)));
            }
        }
        let err = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(tmp_path);
        return Err(err);
    }
    #[cfg(not(windows))]
    {
        if let Err(e) = std::fs::rename(tmp_path, target_path) {
            let _ = std::fs::remove_file(tmp_path);
            return Err(e);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Mp4TopBox {
    offset: u64,
    size: u64,
    kind: [u8; 4],
}

fn scan_mp4_top_boxes(
    file: &mut std::fs::File,
    file_len: u64,
) -> std::io::Result<Vec<Mp4TopBox>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut boxes = Vec::new();
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut hdr[..8])?;
        let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let atom_len = if sz32 == 1 {
            if pos + 16 > file_len {
                break;
            }
            file.read_exact(&mut hdr[8..16])?;
            u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ])
        } else if sz32 == 0 {
            file_len.saturating_sub(pos)
        } else {
            sz32
        };
        if atom_len < 8 || pos.saturating_add(atom_len) > file_len {
            break;
        }
        boxes.push(Mp4TopBox {
            offset: pos,
            size: atom_len,
            kind,
        });
        pos = pos.saturating_add(atom_len);
    }
    Ok(boxes)
}

fn copy_range_streaming(
    src: &mut std::fs::File,
    dst: &mut std::fs::File,
    offset: u64,
    len: u64,
) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    if len == 0 {
        return Ok(());
    }
    src.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; (len.min(4 * 1024 * 1024)) as usize];
    let mut remaining = len;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = src.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF while streaming container data",
            ));
        }
        dst.write_all(&buf[..n])?;
        remaining = remaining.saturating_sub(n as u64);
    }
    Ok(())
}

fn adjust_chunk_offsets_checked(buf: &mut [u8], delta: i64) -> std::io::Result<()> {
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let sz = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        if sz < 8 || pos + sz > buf.len() {
            break;
        }
        let kind = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
        if &kind == b"trak" || &kind == b"mdia" || &kind == b"minf" || &kind == b"stbl" {
            adjust_chunk_offsets_checked(&mut buf[pos + 8..pos + sz], delta)?;
        } else if &kind == b"stco" && sz >= 16 {
            let count = u32::from_be_bytes([
                buf[pos + 12],
                buf[pos + 13],
                buf[pos + 14],
                buf[pos + 15],
            ]) as usize;
            let mut entry_off = pos + 16;
            for _ in 0..count {
                if entry_off + 4 > pos + sz {
                    break;
                }
                let old_val = u32::from_be_bytes([
                    buf[entry_off],
                    buf[entry_off + 1],
                    buf[entry_off + 2],
                    buf[entry_off + 3],
                ]) as i64;
                let new_val = old_val.checked_add(delta).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "MP4 exceeds 4GB stco limit without co64",
                    )
                })?;
                if new_val < 0 || new_val > u32::MAX as i64 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "MP4 exceeds 4GB stco limit without co64",
                    ));
                }
                buf[entry_off..entry_off + 4].copy_from_slice(&(new_val as u32).to_be_bytes());
                entry_off += 4;
            }
        } else if &kind == b"co64" && sz >= 16 {
            let count = u32::from_be_bytes([
                buf[pos + 12],
                buf[pos + 13],
                buf[pos + 14],
                buf[pos + 15],
            ]) as usize;
            let mut entry_off = pos + 16;
            for _ in 0..count {
                if entry_off + 8 > pos + sz {
                    break;
                }
                let old_val = u64::from_be_bytes([
                    buf[entry_off],
                    buf[entry_off + 1],
                    buf[entry_off + 2],
                    buf[entry_off + 3],
                    buf[entry_off + 4],
                    buf[entry_off + 5],
                    buf[entry_off + 6],
                    buf[entry_off + 7],
                ]);
                let new_val = if delta >= 0 {
                    old_val.checked_add(delta as u64).ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "MP4 co64 chunk offset overflow",
                        )
                    })?
                } else {
                    old_val.saturating_sub(delta.unsigned_abs())
                };
                buf[entry_off..entry_off + 8].copy_from_slice(&new_val.to_be_bytes());
                entry_off += 8;
            }
        }
        pos += sz;
    }
    Ok(())
}

fn adjust_chunk_offsets_in_atom_children(buf: &mut [u8], delta: i64) {
    let _ = adjust_chunk_offsets_checked(buf, delta);
}

fn rewrite_mp4_moov_streaming<F>(
    path: &std::path::Path,
    tmp_ext: &str,
    transform_moov: F,
    force_fast_start: bool,
) -> std::io::Result<bool>
where
    F: FnOnce(&mut Vec<u8>) -> std::io::Result<bool>,
{
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut src = std::fs::File::open(path)?;
    let file_len = src.metadata()?.len();
    if file_len < 16 {
        return Ok(false);
    }
    let mut magic = [0u8; 4];
    src.read_exact(&mut magic)?;
    if &magic == b"\x1A\x45\xDF\xA3" {
        return Ok(false);
    }
    let boxes = scan_mp4_top_boxes(&mut src, file_len)?;
    let Some(moov_idx) = boxes.iter().position(|b| &b.kind == b"moov") else {
        return Ok(false);
    };
    let Some(first_mdat_idx) = boxes.iter().position(|b| &b.kind == b"mdat") else {
        return Ok(false);
    };
    let moov_box = boxes[moov_idx];
    let first_mdat_box = boxes[first_mdat_idx];
    let moov_was_before_mdat = moov_box.offset < first_mdat_box.offset;

    if moov_box.size > 128 * 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MP4 moov box exceeds safe memory ceiling",
        ));
    }

    let mut moov_bytes = vec![0u8; moov_box.size as usize];
    src.seek(SeekFrom::Start(moov_box.offset))?;
    src.read_exact(&mut moov_bytes)?;

    let moov_modified = transform_moov(&mut moov_bytes)?;
    let relocating = force_fast_start && !moov_was_before_mdat;
    if !moov_modified && !relocating {
        return Ok(false);
    }

    let new_moov_len = moov_bytes.len() as i64;
    let old_moov_len = moov_box.size as i64;
    let delta = if relocating {
        new_moov_len
    } else if moov_was_before_mdat {
        new_moov_len - old_moov_len
    } else {
        0
    };

    if delta != 0 {
        adjust_chunk_offsets_checked(&mut moov_bytes[8..], delta)?;
    }

    let tmp_path = path.with_extension(tmp_ext);
    let write_res: std::io::Result<()> = (|| {
        let mut dst = std::fs::File::create(&tmp_path)?;
        if relocating {
            for (i, b) in boxes.iter().enumerate() {
                if i == first_mdat_idx {
                    dst.write_all(&moov_bytes)?;
                }
                if i == moov_idx {
                    continue;
                }
                copy_range_streaming(&mut src, &mut dst, b.offset, b.size)?;
            }
        } else {
            for (i, b) in boxes.iter().enumerate() {
                if i == moov_idx {
                    dst.write_all(&moov_bytes)?;
                } else {
                    copy_range_streaming(&mut src, &mut dst, b.offset, b.size)?;
                }
            }
        }
        dst.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    drop(src);
    safe_replace_file(&tmp_path, path)?;
    Ok(true)
}

pub fn ensure_mp4_fast_start(mp4_bytes: &mut Vec<u8>) -> bool {
    if mp4_bytes.len() < 16 {
        return false;
    }
    let mut pos = 0usize;
    let mut moov_range: Option<(usize, usize)> = None;
    let mut mdat_pos: Option<usize> = None;

    while pos + 8 <= mp4_bytes.len() {
        let sz32 = u32::from_be_bytes([
            mp4_bytes[pos],
            mp4_bytes[pos + 1],
            mp4_bytes[pos + 2],
            mp4_bytes[pos + 3],
        ]) as usize;
        let kind = &mp4_bytes[pos + 4..pos + 8];
        let atom_len = if sz32 == 1 {
            if pos + 16 > mp4_bytes.len() {
                break;
            }
            u64::from_be_bytes([
                mp4_bytes[pos + 8],
                mp4_bytes[pos + 9],
                mp4_bytes[pos + 10],
                mp4_bytes[pos + 11],
                mp4_bytes[pos + 12],
                mp4_bytes[pos + 13],
                mp4_bytes[pos + 14],
                mp4_bytes[pos + 15],
            ]) as usize
        } else {
            sz32
        };
        if atom_len < 8 || pos + atom_len > mp4_bytes.len() {
            break;
        }
        if kind == b"mdat" && mdat_pos.is_none() {
            mdat_pos = Some(pos);
        } else if kind == b"moov" && sz32 >= 8 {
            moov_range = Some((pos, atom_len));
        }
        pos += atom_len;
    }

    let (Some((moov_off, moov_len)), Some(first_mdat)) = (moov_range, mdat_pos) else {
        return false;
    };
    if moov_off < first_mdat {
        return false;
    }

    let mut moov_atom = mp4_bytes[moov_off..moov_off + moov_len].to_vec();
    if adjust_chunk_offsets_checked(&mut moov_atom[8..], moov_len as i64).is_err() {
        return false;
    }

    let mut rebuilt = Vec::with_capacity(mp4_bytes.len());
    rebuilt.extend_from_slice(&mp4_bytes[..first_mdat]);
    rebuilt.extend_from_slice(&moov_atom);
    rebuilt.extend_from_slice(&mp4_bytes[first_mdat..moov_off]);
    rebuilt.extend_from_slice(&mp4_bytes[moov_off + moov_len..]);
    *mp4_bytes = rebuilt;
    true
}

pub fn ensure_mp4_fast_start_in_file(path: &std::path::Path) -> std::io::Result<bool> {
    let _guard = FILE_MUTATION_LOCK.lock();
    rewrite_mp4_moov_streaming(path, "mp4.faststart.tmp", |_| Ok(false), true)
}

fn is_audio_trak_payload(trak_payload: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + 8 <= trak_payload.len() {
        let sz = u32::from_be_bytes([
            trak_payload[pos],
            trak_payload[pos + 1],
            trak_payload[pos + 2],
            trak_payload[pos + 3],
        ]) as usize;
        if sz < 8 || pos + sz > trak_payload.len() {
            break;
        }
        let kind = &trak_payload[pos + 4..pos + 8];
        if kind == b"mdia" {
            let mdia_payload = &trak_payload[pos + 8..pos + sz];
            let mut mpos = 0usize;
            while mpos + 8 <= mdia_payload.len() {
                let msz = u32::from_be_bytes([
                    mdia_payload[mpos],
                    mdia_payload[mpos + 1],
                    mdia_payload[mpos + 2],
                    mdia_payload[mpos + 3],
                ]) as usize;
                if msz < 8 || mpos + msz > mdia_payload.len() {
                    break;
                }
                let mkind = &mdia_payload[mpos + 4..mpos + 8];
                if mkind == b"hdlr" && msz >= 20 {
                    let hdlr_type = &mdia_payload[mpos + 16..mpos + 20];
                    return hdlr_type == b"soun";
                }
                mpos += msz;
            }
        }
        pos += sz;
    }
    false
}

fn extract_udta_name_from_trak(trak_payload: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while pos + 8 <= trak_payload.len() {
        let sz = u32::from_be_bytes([
            trak_payload[pos],
            trak_payload[pos + 1],
            trak_payload[pos + 2],
            trak_payload[pos + 3],
        ]) as usize;
        if sz < 8 || pos + sz > trak_payload.len() {
            break;
        }
        let kind = &trak_payload[pos + 4..pos + 8];
        if kind == b"udta" {
            let udta_payload = &trak_payload[pos + 8..pos + sz];
            let mut upos = 0usize;
            while upos + 8 <= udta_payload.len() {
                let usz = u32::from_be_bytes([
                    udta_payload[upos],
                    udta_payload[upos + 1],
                    udta_payload[upos + 2],
                    udta_payload[upos + 3],
                ]) as usize;
                if usz < 8 || upos + usz > udta_payload.len() {
                    break;
                }
                let ukind = &udta_payload[upos + 4..upos + 8];
                if ukind == b"name" {
                    let s = String::from_utf8_lossy(&udta_payload[upos + 8..upos + usz])
                        .trim_matches('\0')
                        .trim()
                        .to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
                upos += usz;
            }
        }
        pos += sz;
    }
    None
}

pub fn inject_mp4_audio_track_names_in_file(
    path: &std::path::Path,
    audio_track_names: &[String],
) -> std::io::Result<()> {
    if audio_track_names.is_empty() {
        return Ok(());
    }
    let _guard = FILE_MUTATION_LOCK.lock();
    let _ = rewrite_mp4_moov_streaming(
        path,
        "mp4.hdlr.tmp",
        |moov_bytes| {
            let before_len = moov_bytes.len();
            inject_mp4_audio_track_names(moov_bytes, audio_track_names);
            if moov_bytes.len() >= 8 && &moov_bytes[4..8] == b"moov" {
                Ok(moov_bytes.len() != before_len || !audio_track_names.is_empty())
            } else {
                Ok(false)
            }
        },
        true,
    )?;
    Ok(())
}

pub fn inject_mp4_audio_track_names(mp4_bytes: &mut Vec<u8>, audio_track_names: &[String]) {
    if audio_track_names.is_empty() || mp4_bytes.len() < 16 {
        return;
    }
    let mut pos = 0usize;
    let mut moov_offset: Option<(usize, usize)> = None;
    let mut mdat_offset: Option<usize> = None;

    while pos + 8 <= mp4_bytes.len() {
        let sz32 = u32::from_be_bytes([
            mp4_bytes[pos],
            mp4_bytes[pos + 1],
            mp4_bytes[pos + 2],
            mp4_bytes[pos + 3],
        ]) as usize;
        let kind = &mp4_bytes[pos + 4..pos + 8];
        let atom_len = if sz32 == 1 {
            if pos + 16 > mp4_bytes.len() {
                break;
            }
            u64::from_be_bytes([
                mp4_bytes[pos + 8],
                mp4_bytes[pos + 9],
                mp4_bytes[pos + 10],
                mp4_bytes[pos + 11],
                mp4_bytes[pos + 12],
                mp4_bytes[pos + 13],
                mp4_bytes[pos + 14],
                mp4_bytes[pos + 15],
            ]) as usize
        } else {
            sz32
        };
        if atom_len < 8 || pos + atom_len > mp4_bytes.len() {
            break;
        }
        if kind == b"mdat" && mdat_offset.is_none() {
            mdat_offset = Some(pos);
        } else if kind == b"moov" && sz32 > 8 {
            moov_offset = Some((pos, atom_len));
        }
        pos += atom_len;
    }

    let Some((moov_pos, moov_len)) = moov_offset else {
        return;
    };

    let moov_payload = &mp4_bytes[moov_pos + 8..moov_pos + moov_len];
    let mut new_moov_payload = Vec::with_capacity(moov_payload.len() + audio_track_names.len() * 32);
    let mut cpos = 0usize;
    let mut audio_idx = 0usize;

    while cpos + 8 <= moov_payload.len() {
        let csz = u32::from_be_bytes([
            moov_payload[cpos],
            moov_payload[cpos + 1],
            moov_payload[cpos + 2],
            moov_payload[cpos + 3],
        ]) as usize;
        if csz < 8 || cpos + csz > moov_payload.len() {
            new_moov_payload.extend_from_slice(&moov_payload[cpos..]);
            break;
        }
        let ckind = &moov_payload[cpos + 4..cpos + 8];
        let trak_payload = &moov_payload[cpos + 8..cpos + csz];
        if ckind == b"trak" && is_audio_trak_payload(trak_payload) {
            if let Some(name) = audio_track_names.get(audio_idx) {
                let stripped_trak = strip_udta_atoms_from_trak_payload(trak_payload);
                let udta = build_mp4_udta_name_atom(name);
                let new_trak_sz = (8 + stripped_trak.len() + udta.len()) as u32;
                new_moov_payload.extend_from_slice(&new_trak_sz.to_be_bytes());
                new_moov_payload.extend_from_slice(b"trak");
                new_moov_payload.extend_from_slice(&stripped_trak);
                new_moov_payload.extend_from_slice(&udta);
            } else {
                new_moov_payload.extend_from_slice(&moov_payload[cpos..cpos + csz]);
            }
            audio_idx += 1;
        } else {
            new_moov_payload.extend_from_slice(&moov_payload[cpos..cpos + csz]);
        }
        cpos += csz;
    }

    let new_moov_total = 8 + new_moov_payload.len();
    if let Some(mdat_pos) = mdat_offset {
        if moov_pos < mdat_pos {
            let delta = (new_moov_total as i64) - (moov_len as i64);
            if delta != 0 {
                adjust_chunk_offsets_in_atom_children(&mut new_moov_payload, delta);
            }
        }
    }

    let tail = mp4_bytes[moov_pos + moov_len..].to_vec();
    mp4_bytes.truncate(moov_pos);
    mp4_bytes.extend_from_slice(&(new_moov_total as u32).to_be_bytes());
    mp4_bytes.extend_from_slice(b"moov");
    mp4_bytes.extend_from_slice(&new_moov_payload);
    mp4_bytes.extend_from_slice(&tail);
}

pub fn inject_mp4_clotch_metadata(mp4_bytes: &mut Vec<u8>, json_meta: &str) -> bool {
    if json_meta.is_empty() || mp4_bytes.len() < 16 {
        return false;
    }
    let mut pos = 0usize;
    let mut moov_offset: Option<(usize, usize)> = None;
    let mut mdat_offset: Option<usize> = None;

    while pos + 8 <= mp4_bytes.len() {
        let sz32 = u32::from_be_bytes([
            mp4_bytes[pos],
            mp4_bytes[pos + 1],
            mp4_bytes[pos + 2],
            mp4_bytes[pos + 3],
        ]) as usize;
        let kind = &mp4_bytes[pos + 4..pos + 8];
        let atom_len = if sz32 == 1 {
            if pos + 16 > mp4_bytes.len() {
                break;
            }
            u64::from_be_bytes([
                mp4_bytes[pos + 8],
                mp4_bytes[pos + 9],
                mp4_bytes[pos + 10],
                mp4_bytes[pos + 11],
                mp4_bytes[pos + 12],
                mp4_bytes[pos + 13],
                mp4_bytes[pos + 14],
                mp4_bytes[pos + 15],
            ]) as usize
        } else {
            sz32
        };
        if atom_len < 8 || pos + atom_len > mp4_bytes.len() {
            break;
        }
        if kind == b"mdat" && mdat_offset.is_none() {
            mdat_offset = Some(pos);
        } else if kind == b"moov" && sz32 >= 8 {
            moov_offset = Some((pos, atom_len));
        }
        pos += atom_len;
    }

    let Some((moov_pos, moov_len)) = moov_offset else {
        return false;
    };

    let moov_payload = &mp4_bytes[moov_pos + 8..moov_pos + moov_len];
    let mut new_moov_payload = Vec::with_capacity(moov_payload.len() + json_meta.len() + 32);
    let mut cpos = 0usize;
    while cpos + 8 <= moov_payload.len() {
        let csz = u32::from_be_bytes([
            moov_payload[cpos],
            moov_payload[cpos + 1],
            moov_payload[cpos + 2],
            moov_payload[cpos + 3],
        ]) as usize;
        if csz < 8 || cpos + csz > moov_payload.len() {
            new_moov_payload.extend_from_slice(&moov_payload[cpos..]);
            break;
        }
        let ckind = &moov_payload[cpos + 4..cpos + 8];
        if ckind != b"udta" {
            new_moov_payload.extend_from_slice(&moov_payload[cpos..cpos + csz]);
        }
        cpos += csz;
    }

    let udta_atom = build_mp4_clotch_meta_udta_atom(json_meta);
    new_moov_payload.extend_from_slice(&udta_atom);

    let new_moov_total = 8 + new_moov_payload.len();
    if let Some(mdat_pos) = mdat_offset {
        if moov_pos < mdat_pos {
            let delta = (new_moov_total as i64) - (moov_len as i64);
            if delta != 0 {
                adjust_chunk_offsets_in_atom_children(&mut new_moov_payload, delta);
            }
        }
    }

    let tail = mp4_bytes[moov_pos + moov_len..].to_vec();
    mp4_bytes.truncate(moov_pos);
    mp4_bytes.extend_from_slice(&(new_moov_total as u32).to_be_bytes());
    mp4_bytes.extend_from_slice(b"moov");
    mp4_bytes.extend_from_slice(&new_moov_payload);
    mp4_bytes.extend_from_slice(&tail);
    true
}

pub fn extract_mp4_clotch_metadata_from_bytes(mp4_bytes: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while pos + 8 <= mp4_bytes.len() {
        let sz32 = u32::from_be_bytes([
            mp4_bytes[pos],
            mp4_bytes[pos + 1],
            mp4_bytes[pos + 2],
            mp4_bytes[pos + 3],
        ]) as usize;
        let kind = &mp4_bytes[pos + 4..pos + 8];
        let atom_len = if sz32 == 1 {
            if pos + 16 > mp4_bytes.len() {
                break;
            }
            u64::from_be_bytes([
                mp4_bytes[pos + 8],
                mp4_bytes[pos + 9],
                mp4_bytes[pos + 10],
                mp4_bytes[pos + 11],
                mp4_bytes[pos + 12],
                mp4_bytes[pos + 13],
                mp4_bytes[pos + 14],
                mp4_bytes[pos + 15],
            ]) as usize
        } else {
            sz32
        };
        if atom_len < 8 || pos + atom_len > mp4_bytes.len() {
            break;
        }
        if kind == b"moov" && sz32 >= 8 {
            let moov_payload = &mp4_bytes[pos + 8..pos + atom_len];
            let mut cpos = 0usize;
            while cpos + 8 <= moov_payload.len() {
                let csz = u32::from_be_bytes([
                    moov_payload[cpos],
                    moov_payload[cpos + 1],
                    moov_payload[cpos + 2],
                    moov_payload[cpos + 3],
                ]) as usize;
                if csz < 8 || cpos + csz > moov_payload.len() {
                    break;
                }
                let ckind = &moov_payload[cpos + 4..cpos + 8];
                if ckind == b"udta" {
                    let udta_payload = &moov_payload[cpos + 8..cpos + csz];
                    let mut upos = 0usize;
                    while upos + 8 <= udta_payload.len() {
                        let usz = u32::from_be_bytes([
                            udta_payload[upos],
                            udta_payload[upos + 1],
                            udta_payload[upos + 2],
                            udta_payload[upos + 3],
                        ]) as usize;
                        if usz < 8 || upos + usz > udta_payload.len() {
                            break;
                        }
                        if &udta_payload[upos + 4..upos + 8] == b"clot" {
                            let s = String::from_utf8_lossy(&udta_payload[upos + 8..upos + usz])
                                .trim_matches('\0')
                                .trim()
                                .to_string();
                            if !s.is_empty() {
                                return Some(s);
                            }
                        }
                        upos += usz;
                    }
                }
                cpos += csz;
            }
        }
        pos += atom_len;
    }
    None
}

pub fn extract_mkv_clotch_metadata_from_bytes(mkv_bytes: &[u8]) -> Option<String> {
    let marker = b"CLOTCH_META";
    let pos = mkv_bytes
        .windows(marker.len())
        .position(|w| w == marker)?;
    let after = pos + marker.len();
    if after + 3 > mkv_bytes.len() {
        return None;
    }
    if mkv_bytes[after] != 0x44 || mkv_bytes[after + 1] != 0x87 {
        return None;
    }
    let b0 = mkv_bytes[after + 2];
    let (vint_len, data_len) = if (b0 & 0x80) != 0 {
        (1usize, (b0 & 0x7F) as usize)
    } else if (b0 & 0x40) != 0 && after + 4 <= mkv_bytes.len() {
        let len = (((b0 & 0x3F) as usize) << 8) | (mkv_bytes[after + 3] as usize);
        (2usize, len)
    } else if (b0 & 0x20) != 0 && after + 5 <= mkv_bytes.len() {
        let len = (((b0 & 0x1F) as usize) << 16)
            | ((mkv_bytes[after + 3] as usize) << 8)
            | (mkv_bytes[after + 4] as usize);
        (3usize, len)
    } else if (b0 & 0x10) != 0 && after + 6 <= mkv_bytes.len() {
        let len = (((b0 & 0x0F) as usize) << 24)
            | ((mkv_bytes[after + 3] as usize) << 16)
            | ((mkv_bytes[after + 4] as usize) << 8)
            | (mkv_bytes[after + 5] as usize);
        (4usize, len)
    } else {
        return None;
    };
    let start = after + 2 + vint_len;
    if start + data_len > mkv_bytes.len() {
        return None;
    }
    let s = String::from_utf8_lossy(&mkv_bytes[start..start + data_len])
        .trim()
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn embed_clip_container_metadata(
    path: &std::path::Path,
    meta: &crate::clips::metadata::ClipSidecarMeta,
) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    if !path.exists() {
        return Ok(());
    }
    let Ok(json_str) = serde_json::to_string(meta) else {
        return Ok(());
    };
    let _guard = FILE_MUTATION_LOCK.lock();
    let (file_len, is_mkv) = {
        let mut f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        if len < 16 {
            return Ok(());
        }
        let mut magic = [0u8; 4];
        f.read_exact(&mut magic)?;
        (len, &magic == b"\x1A\x45\xDF\xA3")
    };
    if is_mkv {
        let mut src = std::fs::File::open(path)?;
        let tail_len = file_len.min(256 * 1024);
        let tail_start = file_len.saturating_sub(tail_len);
        let mut tail_buf = vec![0u8; tail_len as usize];
        src.seek(SeekFrom::Start(tail_start))?;
        src.read_exact(&mut tail_buf)?;
        let mut cut_offset = file_len;
        if let Some(rel_pos) = tail_buf.windows(11).rposition(|w| w == b"CLOTCH_META") {
            let search_start = rel_pos.saturating_sub(64);
            if let Some(tag_rel) = tail_buf[search_start..rel_pos]
                .windows(4)
                .rposition(|w| w == [0x12, 0x54, 0xC3, 0x67])
            {
                let abs_cut = tail_start.saturating_add((search_start + tag_rel) as u64);
                if abs_cut >= 16 {
                    cut_offset = abs_cut;
                }
            }
        }
        let tag_elem = build_mkv_clotch_meta_tag_element(&json_str);
        let tmp_path = path.with_extension("meta.tmp");
        let write_res: std::io::Result<()> = (|| {
            let mut dst = std::fs::File::create(&tmp_path)?;
            copy_range_streaming(&mut src, &mut dst, 0, cut_offset)?;
            dst.write_all(&tag_elem)?;
            dst.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        drop(src);
        safe_replace_file(&tmp_path, path)?;
        Ok(())
    } else {
        let _ = rewrite_mp4_moov_streaming(
            path,
            "meta.tmp",
            |moov_bytes| {
                if !inject_mp4_clotch_metadata(moov_bytes, &json_str) {
                    return Ok(false);
                }
                Ok(moov_bytes.len() >= 8 && &moov_bytes[4..8] == b"moov")
            },
            true,
        )?;
        Ok(())
    }
}

pub fn read_mp4_moov_atom_only(path: &std::path::Path) -> Option<(Vec<u8>, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 16 {
        return None;
    }
    let mut pos = 0u64;
    let mut bytes_read = 0u64;
    let mut hdr = [0u8; 16];
    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        f.read_exact(&mut hdr[..8]).ok()?;
        bytes_read = bytes_read.saturating_add(8);
        let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let atom_len = if sz32 == 1 {
            if pos + 16 > file_len {
                break;
            }
            f.read_exact(&mut hdr[8..16]).ok()?;
            bytes_read = bytes_read.saturating_add(8);
            u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ])
        } else if sz32 == 0 {
            file_len.saturating_sub(pos)
        } else {
            sz32
        };
        if atom_len < 8 || pos.saturating_add(atom_len) > file_len {
            break;
        }
        if &kind == b"moov" {
            if atom_len > 32 * 1024 * 1024 {
                return None;
            }
            let mut moov_buf = vec![0u8; atom_len as usize];
            f.seek(SeekFrom::Start(pos)).ok()?;
            f.read_exact(&mut moov_buf).ok()?;
            bytes_read = bytes_read.saturating_add(atom_len);
            return Some((moov_buf, bytes_read));
        }
        pos = pos.saturating_add(atom_len);
    }
    None
}

pub fn extract_clip_container_metadata(
    path: &std::path::Path,
) -> Option<crate::clips::metadata::ClipSidecarMeta> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 16 {
        return None;
    }
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).ok()?;
    let raw_json = if &magic == b"\x1A\x45\xDF\xA3" {
        let head_len = file_len.min(128 * 1024) as usize;
        let mut head_buf = vec![0u8; head_len];
        f.seek(SeekFrom::Start(0)).ok()?;
        let n = f.read(&mut head_buf).ok()?;
        head_buf.truncate(n);
        if let Some(s) = extract_mkv_clotch_metadata_from_bytes(&head_buf) {
            s
        } else if file_len > 128 * 1024 {
            let tail_len = file_len.min(256 * 1024) as usize;
            let mut tail_buf = vec![0u8; tail_len];
            f.seek(SeekFrom::Start(file_len - (tail_len as u64))).ok()?;
            let tn = f.read(&mut tail_buf).ok()?;
            tail_buf.truncate(tn);
            extract_mkv_clotch_metadata_from_bytes(&tail_buf)?
        } else {
            return None;
        }
    } else {
        let (moov_buf, _) = read_mp4_moov_atom_only(path)?;
        extract_mp4_clotch_metadata_from_bytes(&moov_buf)?
    };
    serde_json::from_str::<crate::clips::metadata::ClipSidecarMeta>(&raw_json).ok()
}

pub fn extract_mp4_audio_track_names_from_bytes(mp4_bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= mp4_bytes.len() {
        let sz32 = u32::from_be_bytes([
            mp4_bytes[pos],
            mp4_bytes[pos + 1],
            mp4_bytes[pos + 2],
            mp4_bytes[pos + 3],
        ]) as usize;
        let kind = &mp4_bytes[pos + 4..pos + 8];
        let atom_len = if sz32 == 1 {
            if pos + 16 > mp4_bytes.len() {
                break;
            }
            u64::from_be_bytes([
                mp4_bytes[pos + 8],
                mp4_bytes[pos + 9],
                mp4_bytes[pos + 10],
                mp4_bytes[pos + 11],
                mp4_bytes[pos + 12],
                mp4_bytes[pos + 13],
                mp4_bytes[pos + 14],
                mp4_bytes[pos + 15],
            ]) as usize
        } else {
            sz32
        };
        if atom_len < 8 || pos + atom_len > mp4_bytes.len() {
            break;
        }
        if kind == b"moov" && atom_len >= 8 {
            let hdr_skip = if sz32 == 1 { 16 } else { 8 };
            let moov_payload = &mp4_bytes[pos + hdr_skip..pos + atom_len];
            let mut cpos = 0usize;
            while cpos + 8 <= moov_payload.len() {
                let csz = u32::from_be_bytes([
                    moov_payload[cpos],
                    moov_payload[cpos + 1],
                    moov_payload[cpos + 2],
                    moov_payload[cpos + 3],
                ]) as usize;
                if csz < 8 || cpos + csz > moov_payload.len() {
                    break;
                }
                let ckind = &moov_payload[cpos + 4..cpos + 8];
                if ckind == b"trak" {
                    let trak_payload = &moov_payload[cpos + 8..cpos + csz];
                    if is_audio_trak_payload(trak_payload) {
                        out.push(extract_udta_name_from_trak(trak_payload).unwrap_or_default());
                    }
                }
                cpos += csz;
            }
            break;
        }
        pos += atom_len;
    }
    out
}

pub fn extract_mp4_audio_track_names(path: &std::path::Path) -> Vec<String> {
    if let Some((moov_buf, _)) = read_mp4_moov_atom_only(path) {
        return extract_mp4_audio_track_names_from_bytes(&moov_buf);
    }
    Vec::new()
}

pub fn finalize_clip_stem_metadata(
    output_path: &std::path::Path,
    stems: &[crate::clips::metadata::ClipStemSidecarEntry],
) {
    let mut meta = crate::clips::metadata::load_clip_sidecar(output_path).unwrap_or_default();
    let clean_stems: Vec<crate::clips::metadata::ClipStemSidecarEntry> = stems
        .iter()
        .filter(|s| {
            !s.id.eq_ignore_ascii_case("unseparated")
                && !s.display_name.eq_ignore_ascii_case("Game / System")
                && !s.display_name.eq_ignore_ascii_case("Unseparated")
        })
        .cloned()
        .collect();
    let has_non_mic_app_stem = clean_stems
        .iter()
        .any(|s| !matches!(s.id.as_str(), "mic" | "microphone" | "unseparated"));
    if clean_stems.is_empty() || !has_non_mic_app_stem {
        meta.has_separated_stems = Some(false);
        meta.stems.clear();
        meta.stem_names = vec!["Master".to_string()];
        meta.stem_sample_rates = vec![48_000];
        meta.stem_fallback_reason = crate::audio::last_stem_failure_reason()
            .or_else(|| meta.stem_fallback_reason.clone())
            .or_else(|| Some("unseparated: isolated application stems were not available".to_string()));
    } else {
        meta.has_separated_stems = Some(true);
        meta.stems = clean_stems.clone();
        let mut names = vec!["Master".to_string()];
        for s in &clean_stems {
            names.push(s.display_name.clone());
        }
        meta.stem_names = names;
        meta.stem_sample_rates = vec![48_000; clean_stems.len() + 1];
        meta.stem_fallback_reason = None;
    }

    if meta.primary_highlight.is_none() {
        let inferred = meta.highest_highlight_kind();
        if inferred != crate::clips::metadata::CanonicalHighlightKind::Manual
            || !meta.event_kind.trim().is_empty()
            || !meta.tag.trim().is_empty()
        {
            meta.primary_highlight = Some(inferred);
        } else if let Some(stem_str) = output_path.file_stem().and_then(|s| s.to_str()) {
            let parts: Vec<&str> = stem_str.split('_').collect();
            if parts.len() >= 2 {
                let candidate =
                    crate::clips::metadata::CanonicalHighlightKind::from_event_kind(parts[1]);
                meta.primary_highlight = Some(candidate);
            }
        }
    }

    if let Some(primary) = meta.primary_highlight {
        if meta.tag.trim().is_empty() {
            meta.tag = primary.as_tag().to_string();
        }
        if meta.event_kind.trim().is_empty() {
            meta.event_kind = primary.as_event_kind().to_string();
        }
        let primary_tag = primary.as_tag().to_string();
        if !meta.tags.iter().any(|t| t.eq_ignore_ascii_case(&primary_tag)) {
            meta.tags.insert(0, primary_tag);
        }
        if primary.is_highlight() && !meta.tags.iter().any(|t| t.eq_ignore_ascii_case("highlight"))
        {
            meta.tags.push("highlight".to_string());
        }
    }

    let _ = crate::clips::metadata::save_clip_sidecar(output_path, &meta);
}

pub fn format_clip_filename(game: &str, event_kind: &str, timestamp_ms: u64) -> String {
    format_clip_filename_with_container(game, event_kind, timestamp_ms, Container::Mp4)
}

pub fn format_clip_filename_from_events(
    game: &str,
    events: &[crate::clips::metadata::ClipEventMarker],
    fallback_kind: &str,
    timestamp_ms: u64,
    container: Container,
) -> String {
    let highest = events
        .iter()
        .map(|ev| ev.canonical_kind())
        .max()
        .unwrap_or_else(|| {
            crate::clips::metadata::CanonicalHighlightKind::from_event_kind(fallback_kind)
        });
    format_clip_filename_with_container(game, highest.as_tag(), timestamp_ms, container)
}

pub fn ensure_unique_clip_path(
    dir: &std::path::Path,
    base_filename: &str,
) -> std::path::PathBuf {
    let candidate = dir.join(base_filename);
    if !candidate.exists() {
        return candidate;
    }
    let p = std::path::Path::new(base_filename);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    for idx in 1..=9999u32 {
        let next_name = if ext.is_empty() {
            format!("{stem}_{idx}")
        } else {
            format!("{stem}_{idx}.{ext}")
        };
        let next_path = dir.join(next_name);
        if !next_path.exists() {
            return next_path;
        }
    }
    candidate
}

pub fn format_clip_filename_with_container(
    game: &str,
    event_kind: &str,
    timestamp_ms: u64,
    container: Container,
) -> String {
    let forbidden = [
        '<', '>', ':', '"', '/', '\\', '|', '?', '*', ',', ';', '=', '[',
        ']', '@', '#', '!', '$', '%', '^', '&', '(', ')', '+', '~', '`',
    ];
    let sanitize_short = |raw: &str, max_chars: usize, fallback: &str| -> String {
        let mut out = String::with_capacity(max_chars);
        let mut prev_underscore = false;
        for c in raw.chars() {
            if forbidden.contains(&c) || c.is_control() {
                continue;
            }
            if c.is_whitespace() || c == '-' || c == '.' || c == '_' {
                if !out.is_empty() && !prev_underscore {
                    out.push('_');
                    prev_underscore = true;
                }
            } else if c.is_alphanumeric() {
                out.push(c);
                prev_underscore = false;
            }
            if out.chars().count() >= max_chars {
                break;
            }
        }
        let trimmed = out.trim_matches(|c: char| c == '_' || c == '.' || c.is_whitespace());
        if trimmed.is_empty() {
            fallback.to_string()
        } else {
            trimmed.to_string()
        }
    };

    let g_low = game.trim().to_lowercase();
    let game_part = if g_low == "valorant" {
        "Val".to_string()
    } else if g_low == "cs2"
        || g_low.contains("counter-strike")
        || g_low.contains("counter_strike")
    {
        "CS2".to_string()
    } else if g_low == "dota2" || g_low.contains("dota") {
        "Dota".to_string()
    } else if g_low == "lol" || g_low.contains("league") {
        "LoL".to_string()
    } else if g_low == "rocket_league" || g_low.contains("rocket") {
        "RL".to_string()
    } else if g_low == "overwatch2" || g_low.contains("overwatch") {
        "OW2".to_string()
    } else if g_low == "warzone"
        || g_low == "cod"
        || g_low.contains("call_of_duty")
        || g_low.contains("call of duty")
    {
        "COD".to_string()
    } else if g_low.contains("battlefield") {
        "BF".to_string()
    } else if g_low == "apex_legends" || g_low == "apex" || g_low.contains("apex") {
        "Apex".to_string()
    } else if g_low.contains("fortnite") {
        "FN".to_string()
    } else if g_low == "rainbow_six_siege" || g_low == "r6" || g_low.contains("rainbow") {
        "R6".to_string()
    } else if g_low == "the_finals" || g_low.contains("finals") {
        "Finals".to_string()
    } else if g_low == "arc_raiders" || g_low.contains("arc") {
        "ARC".to_string()
    } else if g_low == "marvel_rivals" || g_low.contains("marvel") {
        "Rivals".to_string()
    } else if g_low == "fc26" || g_low.contains("fc 26") || g_low.contains("easportsfc26") {
        "FC26".to_string()
    } else if g_low == "fc27" || g_low.contains("fc 27") || g_low.contains("easportsfc27") {
        "FC27".to_string()
    } else if g_low == "efootball" || g_low.contains("efootball") {
        "eFootball".to_string()
    } else if g_low.contains("minecraft") {
        "MC".to_string()
    } else if g_low.contains("discord") {
        "Discord".to_string()
    } else if g_low.starts_with("desktop") {
        "Desktop".to_string()
    } else {
        sanitize_short(game, 10, "Game")
    };

    let e_low = event_kind.trim().to_lowercase();
    let event_part = match e_low.as_str() {
        "manual.clip" | "clip" => "Clip".to_string(),
        "manual" | "replay.hotkey" | "direct.clip" | "manual.direct_clip" => "manual".to_string(),
        "player.ace" | "ace" | "pentakill" | "rampage" | "team_kill" => "ace".to_string(),
        "squad_wipe" | "player.squad_wipe" => "squad_wipe".to_string(),
        "player.round_multikill_win" | "round_multikill_win" | "multikill_win" => {
            "multikill_win".to_string()
        }
        "player.clutch" | "clutch" => "clutch".to_string(),
        "player.multikill"
        | "multikill"
        | "multi"
        | "double_kill"
        | "triple_kill"
        | "quadra_kill"
        | "ultra_kill" => "multikill".to_string(),
        "sport.goal"
        | "goal"
        | "goal_scored"
        | "statfeed.goal"
        | "statfeed.aerial_goal"
        | "statfeed.long_goal"
        | "statfeed.overtime_goal"
        | "statfeed.double_tap"
        | "statfeed.hat_trick"
        | "sport.hat_trick"
        | "hattrick"
        | "sport.epic_save"
        | "statfeed.epic_save"
        | "statfeed.save"
        | "statfeed.savior" => "goal".to_string(),
        "player.kill"
        | "kill"
        | "workshop.kill"
        | "champion_kill"
        | "first_blood" => "kill".to_string(),
        "bomb.planted" | "bomb.defused" | "player.mvp" | "match.mvp" | "statfeed.mvp"
        | "player.headshot" | "headshot" | "player.assist" | "assist" | "player.knockdown"
        | "objective.secured" | "objective.first_blood" | "statfeed.demolish" => {
            "clip".to_string()
        }
        _ => {
            let canonical = crate::clips::metadata::CanonicalHighlightKind::from_event_kind(&e_low);
            if canonical != crate::clips::metadata::CanonicalHighlightKind::Manual {
                canonical.as_tag().to_string()
            } else {
                let tail = event_kind.rsplit('.').next().unwrap_or(event_kind);
                sanitize_short(tail, 8, "Clip")
            }
        }
    };

    let ts_tag = if timestamp_ms >= 1_000_000 {
        format!("{:06}", (timestamp_ms / 100) % 1_000_000)
    } else {
        format!("{timestamp_ms}")
    };

    let ext = container.extension();
    format!("{game_part}_{event_part}_{ts_tag}.{ext}")
}

pub mod discord_compress;

pub use discord_compress::{
    choose_discord_audio_kbps, choose_target_profile_bpp, compute_discord_bitrate_budget,
    default_discord_output_path, make_it_for_discord, DiscordCompressOptions,
    DiscordCompressResult, DiscordOverflowMode, DEFAULT_DISCORD_TARGET_MB,
    DISCORD_OVERHEAD_MARGIN, MIN_DISCORD_BPP,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_mp4_with_trailing_moov(chunk_offset: u32) -> Vec<u8> {
        let mut ftyp = Vec::new();
        ftyp.extend_from_slice(&16u32.to_be_bytes());
        ftyp.extend_from_slice(b"ftyp");
        ftyp.extend_from_slice(b"isom\x00\x00\x02\x00");

        let mut mdat = Vec::new();
        mdat.extend_from_slice(&24u32.to_be_bytes());
        mdat.extend_from_slice(b"mdat");
        mdat.extend_from_slice(&[0xAA; 16]);

        let mut stco = Vec::new();
        stco.extend_from_slice(&20u32.to_be_bytes());
        stco.extend_from_slice(b"stco");
        stco.extend_from_slice(&0u32.to_be_bytes());
        stco.extend_from_slice(&1u32.to_be_bytes());
        stco.extend_from_slice(&chunk_offset.to_be_bytes());

        let mut hdlr = Vec::new();
        hdlr.extend_from_slice(&24u32.to_be_bytes());
        hdlr.extend_from_slice(b"hdlr");
        hdlr.extend_from_slice(&[0u8; 8]);
        hdlr.extend_from_slice(b"soun");
        hdlr.extend_from_slice(&[0u8; 4]);

        let mut stbl = Vec::new();
        stbl.extend_from_slice(&((8 + stco.len()) as u32).to_be_bytes());
        stbl.extend_from_slice(b"stbl");
        stbl.extend_from_slice(&stco);

        let mut minf = Vec::new();
        minf.extend_from_slice(&((8 + stbl.len()) as u32).to_be_bytes());
        minf.extend_from_slice(b"minf");
        minf.extend_from_slice(&stbl);

        let mut mdia = Vec::new();
        mdia.extend_from_slice(&((8 + hdlr.len() + minf.len()) as u32).to_be_bytes());
        mdia.extend_from_slice(b"mdia");
        mdia.extend_from_slice(&hdlr);
        mdia.extend_from_slice(&minf);

        let mut trak = Vec::new();
        trak.extend_from_slice(&((8 + mdia.len()) as u32).to_be_bytes());
        trak.extend_from_slice(b"trak");
        trak.extend_from_slice(&mdia);

        let mut moov = Vec::new();
        moov.extend_from_slice(&((8 + trak.len()) as u32).to_be_bytes());
        moov.extend_from_slice(b"moov");
        moov.extend_from_slice(&trak);

        let mut full = Vec::new();
        full.extend_from_slice(&ftyp);
        full.extend_from_slice(&mdat);
        full.extend_from_slice(&moov);
        full
    }

    #[test]
    fn test_mp4_fast_start_relocates_moov_before_mdat_and_updates_stco() {
        let mut mp4 = build_synthetic_mp4_with_trailing_moov(24);
        assert!(ensure_mp4_fast_start(&mut mp4));

        let moov_pos = mp4.windows(4).position(|w| w == b"moov").unwrap();
        let mdat_pos = mp4.windows(4).position(|w| w == b"mdat").unwrap();
        assert!(moov_pos < mdat_pos);

        let stco_pos = mp4.windows(4).position(|w| w == b"stco").unwrap();
        let new_offset = u32::from_be_bytes([
            mp4[stco_pos + 12],
            mp4[stco_pos + 13],
            mp4[stco_pos + 14],
            mp4[stco_pos + 15],
        ]);
        assert!(new_offset > 24);
    }

    #[test]
    fn test_container_metadata_roundtrip_mp4_and_mkv() {
        let mut mp4 = build_synthetic_mp4_with_trailing_moov(24);
        let mut meta = crate::clips::metadata::ClipSidecarMeta::default();
        meta.game = "Valorant".to_string();
        meta.tag = "ace".to_string();
        meta.primary_highlight = Some(crate::clips::metadata::CanonicalHighlightKind::Ace);
        meta.events = vec![crate::clips::metadata::ClipEventMarker::new("player.ace", 15_000, 5_000)];
        meta.keyframe_timestamps_ms = vec![0, 2000, 4000];

        let json_str = serde_json::to_string(&meta).unwrap();
        assert!(inject_mp4_clotch_metadata(&mut mp4, &json_str));
        let extracted_mp4 = extract_mp4_clotch_metadata_from_bytes(&mp4).unwrap();
        let parsed_mp4: crate::clips::metadata::ClipSidecarMeta =
            serde_json::from_str(&extracted_mp4).unwrap();
        assert_eq!(parsed_mp4.game, "Valorant");
        assert_eq!(parsed_mp4.events.len(), 1);
        assert_eq!(parsed_mp4.keyframe_timestamps_ms, vec![0, 2000, 4000]);

        let mut mkv = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80, 0x00, 0x00, 0x00];
        mkv.extend_from_slice(&build_mkv_clotch_meta_tag_element(&json_str));
        let extracted_mkv = extract_mkv_clotch_metadata_from_bytes(&mkv).unwrap();
        let parsed_mkv: crate::clips::metadata::ClipSidecarMeta =
            serde_json::from_str(&extracted_mkv).unwrap();
        assert_eq!(parsed_mkv.game, "Valorant");
        assert_eq!(
            parsed_mkv.primary_highlight,
            Some(crate::clips::metadata::CanonicalHighlightKind::Ace)
        );
    }

    #[test]
    fn test_discord_bitrate_budget_and_bpp_resolution_picker() {
        assert_eq!(DEFAULT_DISCORD_TARGET_MB, 10.0);
        let target_bytes = (DEFAULT_DISCORD_TARGET_MB * 1024.0 * 1024.0) as u64;
        let audio_kbps = choose_discord_audio_kbps(30.0);
        assert!((48..=64).contains(&audio_kbps));

        let v_bps = compute_discord_bitrate_budget(
            target_bytes,
            30.0,
            DISCORD_OVERHEAD_MARGIN,
            audio_kbps,
        );
        let safety = DISCORD_OVERHEAD_MARGIN.clamp(0.06, 0.10);
        let expected_total = ((target_bytes as f64) * (1.0 - safety) * 8.0) / 30.0;
        let expected_v = ((expected_total * 0.98) - (audio_kbps as f64 * 1000.0))
            .max(100_000.0)
            .round() as u32;
        assert_eq!(v_bps, expected_v);

        let (w, h, fps, bpp, below) = choose_target_profile_bpp(1920, 1080, 60, v_bps);
        assert!(fps == 60 || fps == 30);
        assert!(!below);
        assert!(bpp >= MIN_DISCORD_BPP);
        assert!(w <= 1920 && h <= 1080);

        let (_lw, lh, lfps, _lbpp, low_below) = choose_target_profile_bpp(1920, 1080, 60, 150_000);
        assert!(lfps == 30 || lfps == 60);
        assert!(lh <= 480);
        assert!(low_below);
    }

    #[test]
    fn test_mkv_metadata_double_embed_large_json() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("clotch_mkv_meta_test_{}.mkv", std::process::id()));
        let mut raw = vec![0x1Au8, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81, 0x01];
        raw.extend_from_slice(&[0u8; 64]);
        std::fs::write(&path, &raw).unwrap();

        let mut meta1 = crate::clips::metadata::ClipSidecarMeta::default();
        meta1.game = "VALORANT".to_string();
        meta1.map = "A".repeat(600);
        super::embed_clip_container_metadata(&path, &meta1).unwrap();

        let mut meta2 = crate::clips::metadata::ClipSidecarMeta::default();
        meta2.game = "CS2".to_string();
        meta2.map = "B".repeat(650);
        super::embed_clip_container_metadata(&path, &meta2).unwrap();

        let final_bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&final_bytes);
        assert!(text.contains("CS2"));
        assert!(!text.contains("VALORANT"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_fast_start_already_fast_start_returns_false() {
        let mut mp4 = build_synthetic_mp4_with_trailing_moov(24);
        assert!(ensure_mp4_fast_start(&mut mp4));
        assert!(!ensure_mp4_fast_start(&mut mp4));
    }

    #[test]
    fn test_stco_overflow_rejected_instead_of_truncated() {
        let mut stco = Vec::new();
        stco.extend_from_slice(&20u32.to_be_bytes());
        stco.extend_from_slice(b"stco");
        stco.extend_from_slice(&0u32.to_be_bytes());
        stco.extend_from_slice(&1u32.to_be_bytes());
        stco.extend_from_slice(&(u32::MAX - 10).to_be_bytes());
        let res = super::adjust_chunk_offsets_checked(&mut stco, 100);
        assert!(res.is_err());
    }

    #[test]
    fn test_ensure_unique_clip_path_avoids_overwrite() {
        let dir = std::env::temp_dir().join(format!("clotch_uniq_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p0 = dir.join("CS2_kill_123456.mp4");
        let p1 = dir.join("CS2_kill_123456_1.mp4");
        std::fs::write(&p0, b"a").unwrap();
        let next1 = super::ensure_unique_clip_path(&dir, "CS2_kill_123456.mp4");
        assert_eq!(next1, p1);
        std::fs::write(&p1, b"b").unwrap();
        let next2 = super::ensure_unique_clip_path(&dir, "CS2_kill_123456.mp4");
        assert_eq!(next2, dir.join("CS2_kill_123456_2.mp4"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_mp4_streaming_inject_does_not_double_shift_stco() {
        let dir = std::env::temp_dir().join(format!(
            "clotch_mp4_no_double_shift_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mp4_path = dir.join("clip.mp4");

        let mut ftyp = Vec::new();
        ftyp.extend_from_slice(&20u32.to_be_bytes());
        ftyp.extend_from_slice(b"ftyp");
        ftyp.extend_from_slice(b"isom");
        ftyp.extend_from_slice(&0u32.to_be_bytes());
        ftyp.extend_from_slice(b"isom");

        let mdat_payload = vec![0xABu8; 32];
        let mut mdat = Vec::new();
        mdat.extend_from_slice(&((8 + mdat_payload.len()) as u32).to_be_bytes());
        mdat.extend_from_slice(b"mdat");
        mdat.extend_from_slice(&mdat_payload);

        let initial_mdat_data_offset = (ftyp.len() + 8) as u32;

        let mut hdlr = Vec::new();
        let hdlr_name = b"SoundHandler\0";
        let hdlr_sz = 32 + hdlr_name.len();
        hdlr.extend_from_slice(&(hdlr_sz as u32).to_be_bytes());
        hdlr.extend_from_slice(b"hdlr");
        hdlr.extend_from_slice(&0u32.to_be_bytes());
        hdlr.extend_from_slice(&0u32.to_be_bytes());
        hdlr.extend_from_slice(b"soun");
        hdlr.extend_from_slice(&[0u8; 12]);
        hdlr.extend_from_slice(hdlr_name);

        let mut stco = Vec::new();
        stco.extend_from_slice(&20u32.to_be_bytes());
        stco.extend_from_slice(b"stco");
        stco.extend_from_slice(&0u32.to_be_bytes());
        stco.extend_from_slice(&1u32.to_be_bytes());
        stco.extend_from_slice(&initial_mdat_data_offset.to_be_bytes());

        let mut stbl = Vec::new();
        stbl.extend_from_slice(&((8 + stco.len()) as u32).to_be_bytes());
        stbl.extend_from_slice(b"stbl");
        stbl.extend_from_slice(&stco);

        let mut minf = Vec::new();
        minf.extend_from_slice(&((8 + stbl.len()) as u32).to_be_bytes());
        minf.extend_from_slice(b"minf");
        minf.extend_from_slice(&stbl);

        let mut mdia = Vec::new();
        mdia.extend_from_slice(&((8 + hdlr.len() + minf.len()) as u32).to_be_bytes());
        mdia.extend_from_slice(b"mdia");
        mdia.extend_from_slice(&hdlr);
        mdia.extend_from_slice(&minf);

        let mut trak = Vec::new();
        trak.extend_from_slice(&((8 + mdia.len()) as u32).to_be_bytes());
        trak.extend_from_slice(b"trak");
        trak.extend_from_slice(&mdia);

        let mut moov = Vec::new();
        moov.extend_from_slice(&((8 + trak.len()) as u32).to_be_bytes());
        moov.extend_from_slice(b"moov");
        moov.extend_from_slice(&trak);

        let mut raw = Vec::new();
        raw.extend_from_slice(&ftyp);
        raw.extend_from_slice(&mdat);
        raw.extend_from_slice(&moov);
        std::fs::write(&mp4_path, &raw).unwrap();

        super::inject_mp4_audio_track_names_in_file(&mp4_path, &["Master Mix".to_string()])
            .unwrap();
        let meta = crate::clips::ClipMetadataSidecar::default();
        super::embed_clip_container_metadata(&mp4_path, &meta).unwrap();

        let final_bytes = std::fs::read(&mp4_path).unwrap();
        let mut pos = 0usize;
        let mut actual_mdat_payload_off: Option<u32> = None;
        while pos + 8 <= final_bytes.len() {
            let sz = u32::from_be_bytes([
                final_bytes[pos],
                final_bytes[pos + 1],
                final_bytes[pos + 2],
                final_bytes[pos + 3],
            ]) as usize;
            let kind = &final_bytes[pos + 4..pos + 8];
            if kind == b"mdat" {
                actual_mdat_payload_off = Some((pos + 8) as u32);
                break;
            }
            assert!(sz >= 8);
            pos += sz;
        }
        let expected_off = actual_mdat_payload_off.expect("mdat atom must exist");
        let stco_pos = final_bytes
            .windows(4)
            .position(|w| w == b"stco")
            .expect("stco atom must exist");
        let recorded_off = u32::from_be_bytes([
            final_bytes[stco_pos + 12],
            final_bytes[stco_pos + 13],
            final_bytes[stco_pos + 14],
            final_bytes[stco_pos + 15],
        ]);
        assert_eq!(recorded_off, expected_off);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
#[cfg(test)]
mod format_classification_tests {
    use super::*;

    #[test]
    fn test_round_multikill_win_and_squad_wipe_filenames() {
        let rmw = format_clip_filename("cs2", "player.round_multikill_win", 12345);
        assert!(rmw.contains("multikill_win"), "got {rmw}");
        assert!(!rmw.contains("clutch"), "got {rmw}");

        let sw = format_clip_filename("apex_legends", "squad_wipe", 12345);
        assert!(sw.contains("squad_wipe"), "got {sw}");
        assert!(!sw.contains("_ace_"), "got {sw}");
    }
}
