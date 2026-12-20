//! Fast search acceleration:
//! 1. Binary sidecar cache (`*.bin`) for `Vec<IndexEntry>` (30-50x faster than JSON parse).
//! 2. SIMD `memchr::memmem` phrase prefilter (`PhrasePrefilter`) to reject >99% of non-matching
//!    files before invoking multiline regex or XML parsing.
//! 3. Zero-false-negative per-file Bloom filter archive (`*-bloom.bin`) memory-mapped via
//!    `memmap2` to prune corpus scans from thousands of files down to a handful in <1ms.

use crate::text_utils::{
    cjk_canonical_char, cjk_variant_group_str, is_query_punct_char, is_subsequence,
    looks_like_user_regex, normalized, normalized_pair, normalized_sanskrit,
    normalized_with_spaces, score_precomputed_slices, score_sanskrit_precomputed_slices,
    PrecomputedQuery, PrecomputedSanskritQuery, XML_PHRASE_GAP,
};
use crate::{IndexEntry, ShinzenWorkCatalog, ShinzenWorkEntry, ShinzenWorkRange};
use memchr::memmem;
use memmap2::Mmap;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;
use unicode_normalization::UnicodeNormalization;

// ============================================================================
// 1. Zero-Copy Pre-Normalized Binary Index Cache (`*-index.bin`, BUDIDX02)
// ============================================================================

const IDX_MAGIC: &[u8; 8] = b"BUDIDX02";

const FLAG_IS_TOC: u8 = 1 << 0;
const FLAG_HAS_META: u8 = 1 << 1;
const FLAG_HAS_HEADS_PREVIEW: u8 = 1 << 2;
const FLAG_TIPITAKA_V2: u8 = 1 << 3;
const FLAG_SHINZEN_V1: u8 = 1 << 4;
const FLAG_SHOKU_V1: u8 = 1 << 5;
const FLAG_RESEARCH_V1: u8 = 1 << 6;
const FLAG_LACKS_COMPOSITE_ALIAS: u8 = 1 << 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexValidator {
    Basic,
    Tipitaka,
    Shinzen,
    ShokuShinzen,
    Research,
}

fn file_mtime_size(path: &Path) -> Option<(u64, u32, u64)> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((mtime.as_secs(), mtime.subsec_nanos(), md.len()))
}

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn put_str(buf: &mut Vec<u8>, s: &str) {
    put_u32(buf, s.len() as u32);
    buf.extend_from_slice(s.as_bytes());
}

fn get_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    if *pos + 4 > data.len() {
        return None;
    }
    let v = u32::from_le_bytes(data[*pos..*pos + 4].try_into().ok()?);
    *pos += 4;
    Some(v)
}

fn get_u64(data: &[u8], pos: &mut usize) -> Option<u64> {
    if *pos + 8 > data.len() {
        return None;
    }
    let v = u64::from_le_bytes(data[*pos..*pos + 8].try_into().ok()?);
    *pos += 8;
    Some(v)
}

fn get_str_slice<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let len = get_u32(data, pos)? as usize;
    if *pos + len > data.len() {
        return None;
    }
    let s = std::str::from_utf8(&data[*pos..*pos + len]).ok()?;
    *pos += len;
    Some(s)
}

fn get_str(data: &[u8], pos: &mut usize) -> Option<String> {
    get_str_slice(data, pos).map(str::to_owned)
}

fn entry_flags(e: &IndexEntry) -> u8 {
    let mut f = 0u8;
    if e.path.ends_with(".toc.xml") {
        f |= FLAG_IS_TOC;
    }
    if let Some(m) = &e.meta {
        f |= FLAG_HAS_META;
        if m.contains_key("headsPreview") {
            f |= FLAG_HAS_HEADS_PREVIEW;
        }
        if let Some(v) = m.get("indexVersion").map(|s| s.as_str()) {
            match v {
                "tipitaka_index_v2" => f |= FLAG_TIPITAKA_V2,
                "shinzen_index_v1" => f |= FLAG_SHINZEN_V1,
                "shoku_shinzen_index_v1" => f |= FLAG_SHOKU_V1,
                "research_index_v1" => f |= FLAG_RESEARCH_V1,
                _ => {}
            }
        }
        if let Some(p) = m.get("alias_prefix").map(|s| s.as_str()) {
            if (p == "SN" || p == "AN") && !m.get("alias").map(|a| a.contains('.')).unwrap_or(false)
            {
                f |= FLAG_LACKS_COMPOSITE_ALIAS;
            }
        }
    }
    f
}

struct PreparedSearchRec {
    flags: u8,
    title_norm: String,
    hay_norm: String,
    hay_ws: String,
    hay_fold_diff: String, // empty when identical to hay_norm
    alias_norm: String,
    alias_fold_diff: String, // empty when identical to alias_norm or alias empty
    author_norms: Vec<String>,
}

fn prepare_search_rec(e: &IndexEntry) -> PreparedSearchRec {
    let flags = entry_flags(e);
    let mut hay_all = String::with_capacity(e.title.len() + e.id.len() + 64);
    hay_all.push_str(&e.title);
    hay_all.push(' ');
    hay_all.push_str(&e.id);
    if let Some(m) = &e.meta {
        for v in m.values() {
            hay_all.push(' ');
            hay_all.push_str(v);
        }
    }
    let title_norm = normalized(&e.title);
    let (hay_norm, hay_ws) = normalized_pair(&hay_all);
    let hay_fold = normalized_sanskrit(&hay_all);
    let hay_fold_diff = if hay_fold == hay_norm {
        String::new()
    } else {
        hay_fold
    };
    let alias = e
        .meta
        .as_ref()
        .and_then(|m| m.get("alias").map(|s| s.as_str()))
        .unwrap_or("");
    let (alias_norm, alias_fold_diff) = if alias.is_empty() {
        (String::new(), String::new())
    } else {
        let an = normalized_with_spaces(alias).replace(' ', "");
        let af = normalized_sanskrit(alias);
        let diff = if af == an { String::new() } else { af };
        (an, diff)
    };
    let mut author_norms = Vec::new();
    if let Some(m) = &e.meta {
        for k in ["author", "editor", "translator", "publisher"] {
            if let Some(v) = m.get(k) {
                let nv = normalized(v);
                if !nv.is_empty() {
                    author_norms.push(nv);
                }
            }
        }
    }
    PreparedSearchRec {
        flags,
        title_norm,
        hay_norm,
        hay_ws,
        hay_fold_diff,
        alias_norm,
        alias_fold_diff,
        author_norms,
    }
}

fn encode_index_bin(
    entries: &[IndexEntry],
    mtime_secs: u64,
    mtime_nanos: u32,
    json_len: u64,
) -> Vec<u8> {
    let recs: Vec<PreparedSearchRec> = if entries.len() >= 256 {
        entries.par_iter().map(prepare_search_rec).collect()
    } else {
        entries.iter().map(prepare_search_rec).collect()
    };

    let count = entries.len();
    let header_len = 8 + 8 + 4 + 8 + 4 + count * 8; // magic + mtime + len + count + 2 offset tables
    let mut search_sec = Vec::with_capacity(count * 128);
    let mut search_rel_offs = Vec::with_capacity(count);
    for (e, r) in entries.iter().zip(recs.iter()) {
        search_rel_offs.push(search_sec.len() as u32);
        search_sec.push(r.flags);
        put_str(&mut search_sec, &e.id);
        put_str(&mut search_sec, &e.path);
        put_str(&mut search_sec, &r.title_norm);
        put_str(&mut search_sec, &r.hay_norm);
        put_str(&mut search_sec, &r.hay_ws);
        put_str(&mut search_sec, &r.hay_fold_diff);
        put_str(&mut search_sec, &r.alias_norm);
        put_str(&mut search_sec, &r.alias_fold_diff);
        search_sec.push(r.author_norms.len().min(255) as u8);
        for an in r.author_norms.iter().take(255) {
            put_str(&mut search_sec, an);
        }
    }

    let mut entry_sec = Vec::with_capacity(count * 96);
    let mut entry_rel_offs = Vec::with_capacity(count);
    for e in entries {
        entry_rel_offs.push(entry_sec.len() as u32);
        put_str(&mut entry_sec, &e.id);
        put_str(&mut entry_sec, &e.title);
        put_str(&mut entry_sec, &e.path);
        match &e.meta {
            None => entry_sec.push(0),
            Some(m) => {
                entry_sec.push(1);
                put_u32(&mut entry_sec, m.len() as u32);
                for (k, v) in m {
                    put_str(&mut entry_sec, k);
                    put_str(&mut entry_sec, v);
                }
            }
        }
    }

    let search_base = header_len as u32;
    let entry_base = (header_len + search_sec.len()) as u32;
    let mut buf = Vec::with_capacity(header_len + search_sec.len() + entry_sec.len());
    buf.extend_from_slice(IDX_MAGIC);
    put_u64(&mut buf, mtime_secs);
    put_u32(&mut buf, mtime_nanos);
    put_u64(&mut buf, json_len);
    put_u32(&mut buf, count as u32);
    for off in search_rel_offs {
        put_u32(&mut buf, search_base + off);
    }
    for off in entry_rel_offs {
        put_u32(&mut buf, entry_base + off);
    }
    buf.extend_from_slice(&search_sec);
    buf.extend_from_slice(&entry_sec);
    buf
}

fn decode_single_entry(data: &[u8], mut pos: usize) -> Option<IndexEntry> {
    let id = get_str(data, &mut pos)?;
    let title = get_str(data, &mut pos)?;
    let path = get_str(data, &mut pos)?;
    if pos >= data.len() {
        return None;
    }
    let has_meta = data[pos];
    pos += 1;
    let meta = if has_meta == 1 {
        let n = get_u32(data, &mut pos)? as usize;
        let mut m = BTreeMap::new();
        for _ in 0..n {
            let k = get_str(data, &mut pos)?;
            let v = get_str(data, &mut pos)?;
            m.insert(k, v);
        }
        Some(m)
    } else {
        None
    };
    Some(IndexEntry {
        id,
        title,
        path,
        meta,
    })
}

fn parse_idx_header(
    data: &[u8],
    expect_secs: u64,
    expect_nanos: u32,
    expect_len: u64,
) -> Option<(usize, usize, usize)> {
    if data.len() < 32 || &data[0..8] != IDX_MAGIC {
        return None;
    }
    let mut pos = 8;
    let secs = get_u64(data, &mut pos)?;
    let nanos = get_u32(data, &mut pos)?;
    let jlen = get_u64(data, &mut pos)?;
    if secs != expect_secs || nanos != expect_nanos || jlen != expect_len {
        return None;
    }
    let count = get_u32(data, &mut pos)? as usize;
    let search_table_off = pos;
    let entry_table_off = search_table_off.checked_add(count.checked_mul(4)?)?;
    let body_off = entry_table_off.checked_add(count.checked_mul(4)?)?;
    if body_off > data.len() {
        return None;
    }
    Some((count, search_table_off, entry_table_off))
}

#[inline]
fn table_offset(data: &[u8], table_off: usize, idx: usize) -> Option<usize> {
    let p = table_off + idx * 4;
    if p + 4 > data.len() {
        return None;
    }
    Some(u32::from_le_bytes(data[p..p + 4].try_into().ok()?) as usize)
}

fn decode_index_bin(
    data: &[u8],
    expect_secs: u64,
    expect_nanos: u32,
    expect_len: u64,
) -> Option<Vec<IndexEntry>> {
    let (count, _, entry_table_off) =
        parse_idx_header(data, expect_secs, expect_nanos, expect_len)?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = table_offset(data, entry_table_off, i)?;
        out.push(decode_single_entry(data, off)?);
    }
    Some(out)
}

struct SearchSliceRec<'a> {
    flags: u8,
    id: &'a str,
    path: &'a str,
    title_norm: &'a str,
    hay_norm: &'a str,
    hay_ws: &'a str,
    hay_fold: &'a str,
    alias_norm: &'a str,
    alias_fold: &'a str,
    author_pos: usize,
    author_count: usize,
}

#[inline]
fn decode_search_slice<'a>(data: &'a [u8], mut pos: usize) -> Option<SearchSliceRec<'a>> {
    if pos >= data.len() {
        return None;
    }
    let flags = data[pos];
    pos += 1;
    let id = get_str_slice(data, &mut pos)?;
    let path = get_str_slice(data, &mut pos)?;
    let title_norm = get_str_slice(data, &mut pos)?;
    let hay_norm = get_str_slice(data, &mut pos)?;
    let hay_ws = get_str_slice(data, &mut pos)?;
    let hay_fold_diff = get_str_slice(data, &mut pos)?;
    let alias_norm = get_str_slice(data, &mut pos)?;
    let alias_fold_diff = get_str_slice(data, &mut pos)?;
    if pos >= data.len() {
        return None;
    }
    let author_count = data[pos] as usize;
    pos += 1;
    let hay_fold = if hay_fold_diff.is_empty() {
        hay_norm
    } else {
        hay_fold_diff
    };
    let alias_fold = if alias_norm.is_empty() {
        ""
    } else if alias_fold_diff.is_empty() {
        alias_norm
    } else {
        alias_fold_diff
    };
    Some(SearchSliceRec {
        flags,
        id,
        path,
        title_norm,
        hay_norm,
        hay_ws,
        hay_fold,
        alias_norm,
        alias_fold,
        author_pos: pos,
        author_count,
    })
}

fn validate_mmap_index(
    data: &[u8],
    count: usize,
    search_table_off: usize,
    validator: IndexValidator,
) -> bool {
    if count == 0 {
        return false;
    }
    let skip_toc = validator == IndexValidator::Tipitaka;
    let mut checked = 0usize;
    let mut checked_heads = 0usize;
    let mut checked_comp = 0usize;
    for i in 0..count {
        let Some(off) = table_offset(data, search_table_off, i) else {
            return false;
        };
        let Some(rec) = decode_search_slice(data, off) else {
            return false;
        };
        if skip_toc && (rec.flags & FLAG_IS_TOC) != 0 {
            continue;
        }
        if checked < 10 {
            if !Path::new(rec.path).exists() {
                return false;
            }
            match validator {
                IndexValidator::Basic => {}
                IndexValidator::Tipitaka => {
                    if (rec.flags & FLAG_HAS_META) == 0 || (rec.flags & FLAG_TIPITAKA_V2) == 0 {
                        return false;
                    }
                }
                IndexValidator::Shinzen => {
                    if (rec.flags & FLAG_SHINZEN_V1) == 0 {
                        return false;
                    }
                }
                IndexValidator::ShokuShinzen => {
                    if (rec.flags & FLAG_SHOKU_V1) == 0 {
                        return false;
                    }
                }
                IndexValidator::Research => {
                    if (rec.flags & FLAG_RESEARCH_V1) == 0 {
                        return false;
                    }
                }
            }
            checked += 1;
        }
        if validator == IndexValidator::Tipitaka {
            if checked_heads < 20 {
                if (rec.flags & FLAG_HAS_HEADS_PREVIEW) == 0 {
                    return false;
                }
                checked_heads += 1;
            }
            if checked_comp < 50 {
                if (rec.flags & FLAG_LACKS_COMPOSITE_ALIAS) != 0 {
                    return false;
                }
                checked_comp += 1;
            }
            if checked >= 10 && checked_heads >= 20 && checked_comp >= 50 {
                break;
            }
        } else if checked >= 10 {
            break;
        }
    }
    checked > 0
}

/// Zero-copy parallel title/metadata search directly over a memory-mapped `BUDIDX02` `*-index.bin`.
/// Materializes full `IndexEntry` structs only for the final `limit` winners.
/// Returns `None` if `.bin` is missing, stale, or fails validation (caller falls back to JSON rebuild).
pub fn search_index_bin_best_match(
    json_path: &Path,
    q: &str,
    limit: usize,
    sanskrit: bool,
    validator: IndexValidator,
) -> Option<Vec<(f32, IndexEntry)>> {
    let (expect_secs, expect_nanos, expect_len) = file_mtime_size(json_path)?;
    let bin_path = json_path.with_extension("bin");
    let file = File::open(&bin_path).ok()?;
    let mmap = unsafe { Mmap::map(&file).ok()? };
    let data: &[u8] = &mmap;
    let (count, search_table_off, entry_table_off) =
        parse_idx_header(data, expect_secs, expect_nanos, expect_len)?;
    if !validate_mmap_index(data, count, search_table_off, validator) {
        return None;
    }
    if limit == 0 {
        return Some(Vec::new());
    }
    let skip_toc = validator == IndexValidator::Tipitaka;

    if sanskrit {
        let sq = PrecomputedSanskritQuery::new(q);
        let nq = sq.normalized();
        let score_idx = |i: usize| -> Option<(f32, &str, usize)> {
            let off = table_offset(data, search_table_off, i)?;
            let rec = decode_search_slice(data, off)?;
            if skip_toc && (rec.flags & FLAG_IS_TOC) != 0 {
                return None;
            }
            let mut s = score_sanskrit_precomputed_slices(
                rec.hay_norm,
                rec.hay_ws,
                rec.hay_fold,
                rec.alias_norm,
                rec.alias_fold,
                &sq,
            );
            let mut apos = rec.author_pos;
            for _ in 0..rec.author_count {
                if let Some(nv) = get_str_slice(data, &mut apos) {
                    if !nv.is_empty() && (nv.contains(nq) || nq.contains(nv)) {
                        s = s.max(0.93);
                    }
                }
            }
            Some((s, rec.id, i))
        };
        let mut scored: Vec<(f32, &str, usize)> = if count >= 512 {
            (0..count).into_par_iter().filter_map(score_idx).collect()
        } else {
            (0..count).filter_map(score_idx).collect()
        };
        let cmp = |a: &(f32, &str, usize), b: &(f32, &str, usize)| match b
            .0
            .partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
        {
            std::cmp::Ordering::Equal => a.1.cmp(b.1),
            other => other,
        };
        if limit < scored.len() {
            scored.select_nth_unstable_by(limit, cmp);
            scored.truncate(limit);
        }
        scored.sort_by(cmp);
        let mut out = Vec::with_capacity(scored.len());
        for (s, _, i) in scored {
            let eoff = table_offset(data, entry_table_off, i)?;
            out.push((s, decode_single_entry(data, eoff)?));
        }
        return Some(out);
    }

    let pq = PrecomputedQuery::new(q, false);
    let nq = pq.normalized();
    let score_idx = |i: usize| -> Option<(f32, &str, &str, usize)> {
        let off = table_offset(data, search_table_off, i)?;
        let rec = decode_search_slice(data, off)?;
        if skip_toc && (rec.flags & FLAG_IS_TOC) != 0 {
            return None;
        }
        let mut s = score_precomputed_slices(rec.hay_norm, rec.hay_ws, rec.alias_norm, &pq);
        let mut apos = rec.author_pos;
        for _ in 0..rec.author_count {
            if let Some(nv) = get_str_slice(data, &mut apos) {
                if !nv.is_empty() && (nv.contains(nq) || nq.contains(nv)) {
                    s = s.max(0.93);
                }
            }
        }
        (s > 0.0).then_some((s, rec.title_norm, rec.id, i))
    };
    let mut top: Vec<(f32, &str, &str, usize)> = if count >= 512 {
        (0..count).into_par_iter().filter_map(score_idx).collect()
    } else {
        (0..count).filter_map(score_idx).collect()
    };
    if top.is_empty() {
        return Some(Vec::new());
    }
    if top.len() > limit {
        let (_, nth, _) = top.select_nth_unstable_by(limit - 1, |a, b| b.0.total_cmp(&a.0));
        let cutoff = nth.0;
        top.retain(|x| x.0 >= cutoff);
    }
    let mut keyed: Vec<(f32, std::cmp::Reverse<u8>, bool, &str, usize)> = top
        .into_iter()
        .map(|(s, nt, id, i)| {
            let rank: u8 = if nq.is_empty() {
                0
            } else if nt == nq {
                4
            } else if nt.starts_with(nq) {
                3
            } else if nt.contains(nq) {
                2
            } else if is_subsequence(nt, nq) {
                1
            } else {
                0
            };
            let taisho = id.starts_with('T') && id[1..].starts_with(|c: char| c.is_ascii_digit());
            (s, std::cmp::Reverse(rank), !taisho, id, i)
        })
        .collect();
    keyed.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
            .then_with(|| a.3.cmp(b.3))
    });
    keyed.truncate(limit);
    let mut out = Vec::with_capacity(keyed.len());
    for (s, _, _, _, i) in keyed {
        let eoff = table_offset(data, entry_table_off, i)?;
        out.push((s, decode_single_entry(data, eoff)?));
    }
    Some(out)
}

/// Zero-copy lookup of specific entry IDs from a valid `BUDIDX02` `*-index.bin`.
pub fn find_index_bin_entries_by_ids(json_path: &Path, ids: &[&str]) -> Option<Vec<IndexEntry>> {
    if ids.is_empty() {
        return Some(Vec::new());
    }
    let (expect_secs, expect_nanos, expect_len) = file_mtime_size(json_path)?;
    let bin_path = json_path.with_extension("bin");
    let file = File::open(&bin_path).ok()?;
    let mmap = unsafe { Mmap::map(&file).ok()? };
    let data: &[u8] = &mmap;
    let (count, search_table_off, entry_table_off) =
        parse_idx_header(data, expect_secs, expect_nanos, expect_len)?;
    let mut found: Vec<Option<IndexEntry>> = vec![None; ids.len()];
    let mut remaining = ids.len();
    for i in 0..count {
        let off = table_offset(data, search_table_off, i)?;
        let mut pos = off + 1; // skip flags
        let id = get_str_slice(data, &mut pos)?;
        for (slot, wanted) in ids.iter().enumerate() {
            if found[slot].is_none() && id == *wanted {
                let eoff = table_offset(data, entry_table_off, i)?;
                found[slot] = Some(decode_single_entry(data, eoff)?);
                remaining -= 1;
            }
        }
        if remaining == 0 {
            break;
        }
    }
    Some(found.into_iter().flatten().collect())
}

/// Read-only helper for diagnostics (`buddha doctor`): reads only the first `limit` paths
/// from an existing valid `*-index.bin` sidecar without writing any files or decoding the full index.
pub fn load_index_sample_paths_readonly(json_path: &Path, limit: usize) -> Option<Vec<String>> {
    let (expect_secs, expect_nanos, expect_len) = file_mtime_size(json_path)?;
    let bin_path = json_path.with_extension("bin");
    let file = File::open(&bin_path).ok()?;
    let mmap = unsafe { Mmap::map(&file).ok()? };
    let data: &[u8] = &mmap;
    let (count, search_table_off, _) =
        parse_idx_header(data, expect_secs, expect_nanos, expect_len)?;
    let take_n = count.min(limit);
    let mut paths = Vec::with_capacity(take_n);
    for i in 0..take_n {
        let off = table_offset(data, search_table_off, i)?;
        let rec = decode_search_slice(data, off)?;
        paths.push(rec.path.to_owned());
    }
    Some(paths)
}

/// Fast loader for `*-index.json` backed by an auto-maintained `*-index.bin` sidecar.
/// Validates JSON mtime + length so edits or rebuilds to the JSON transparently refresh `.bin`.
pub fn load_index_entries_fast(json_path: &Path) -> Option<Vec<IndexEntry>> {
    let (secs, nanos, jlen) = file_mtime_size(json_path)?;
    let bin_path = json_path.with_extension("bin");
    if let Ok(file) = File::open(&bin_path) {
        if let Ok(mmap) = unsafe { Mmap::map(&file) } {
            if let Some(entries) = decode_index_bin(&mmap, secs, nanos, jlen) {
                return Some(entries);
            }
        }
    }
    let json_bytes = std::fs::read(json_path).ok()?;
    let entries: Vec<IndexEntry> = serde_json::from_slice(&json_bytes).ok()?;
    write_bin_atomic(&bin_path, &encode_index_bin(&entries, secs, nanos, jlen));
    Some(entries)
}

const WCT_MAGIC: &[u8; 8] = b"BUDWCT01";

fn put_opt_str(buf: &mut Vec<u8>, s: &Option<String>) {
    match s {
        None => buf.push(0),
        Some(v) => {
            buf.push(1);
            put_str(buf, v);
        }
    }
}

fn get_opt_str(data: &[u8], pos: &mut usize) -> Option<Option<String>> {
    if *pos >= data.len() {
        return None;
    }
    let tag = data[*pos];
    *pos += 1;
    if tag == 0 {
        Some(None)
    } else if tag == 1 {
        Some(Some(get_str(data, pos)?))
    } else {
        None
    }
}

fn put_str_vec(buf: &mut Vec<u8>, items: &[String]) {
    put_u32(buf, items.len() as u32);
    for s in items {
        put_str(buf, s);
    }
}

fn get_str_vec(data: &[u8], pos: &mut usize) -> Option<Vec<String>> {
    let n = get_u32(data, pos)? as usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(get_str(data, pos)?);
    }
    Some(out)
}

fn encode_work_catalog_bin(
    cat: &ShinzenWorkCatalog,
    mtime_secs: u64,
    mtime_nanos: u32,
    json_len: u64,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(cat.entries.len() * 256 + 64);
    buf.extend_from_slice(WCT_MAGIC);
    put_u64(&mut buf, mtime_secs);
    put_u32(&mut buf, mtime_nanos);
    put_u64(&mut buf, json_len);
    put_str(&mut buf, &cat.index_version);
    put_str(&mut buf, &cat.source);
    put_str_vec(&mut buf, &cat.warnings);
    put_u32(&mut buf, cat.entries.len() as u32);
    for e in &cat.entries {
        put_str(&mut buf, &e.id);
        put_str(&mut buf, &e.title);
        put_str_vec(&mut buf, &e.aliases);
        put_opt_str(&mut buf, &e.author);
        put_str(&mut buf, &e.summary);
        put_str(&mut buf, &e.range.start_volume);
        put_str(&mut buf, &e.range.start_page);
        put_str(&mut buf, &e.range.start_id);
        put_opt_str(&mut buf, &e.range.end_volume);
        put_opt_str(&mut buf, &e.range.end_page);
        put_opt_str(&mut buf, &e.range.end_id);
        put_str(&mut buf, &e.range.citation);
        put_str(&mut buf, &e.confidence);
        put_str(&mut buf, &e.source);
        put_str_vec(&mut buf, &e.evidence);
        put_str_vec(&mut buf, &e.warnings);
    }
    buf
}

fn decode_work_catalog_bin(
    data: &[u8],
    expect_secs: u64,
    expect_nanos: u32,
    expect_len: u64,
) -> Option<ShinzenWorkCatalog> {
    if data.len() < 28 || &data[0..8] != WCT_MAGIC {
        return None;
    }
    let mut pos = 8;
    let secs = get_u64(data, &mut pos)?;
    let nanos = get_u32(data, &mut pos)?;
    let jlen = get_u64(data, &mut pos)?;
    if secs != expect_secs || nanos != expect_nanos || jlen != expect_len {
        return None;
    }
    let index_version = get_str(data, &mut pos)?;
    let source = get_str(data, &mut pos)?;
    let warnings = get_str_vec(data, &mut pos)?;
    let count = get_u32(data, &mut pos)? as usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let id = get_str(data, &mut pos)?;
        let title = get_str(data, &mut pos)?;
        let aliases = get_str_vec(data, &mut pos)?;
        let author = get_opt_str(data, &mut pos)?;
        let summary = get_str(data, &mut pos)?;
        let range = ShinzenWorkRange {
            start_volume: get_str(data, &mut pos)?,
            start_page: get_str(data, &mut pos)?,
            start_id: get_str(data, &mut pos)?,
            end_volume: get_opt_str(data, &mut pos)?,
            end_page: get_opt_str(data, &mut pos)?,
            end_id: get_opt_str(data, &mut pos)?,
            citation: get_str(data, &mut pos)?,
        };
        let confidence = get_str(data, &mut pos)?;
        let source = get_str(data, &mut pos)?;
        let evidence = get_str_vec(data, &mut pos)?;
        let warnings = get_str_vec(data, &mut pos)?;
        entries.push(ShinzenWorkEntry {
            id,
            title,
            aliases,
            author,
            summary,
            range,
            confidence,
            source,
            evidence,
            warnings,
        });
    }
    Some(ShinzenWorkCatalog {
        index_version,
        source,
        entries,
        warnings,
    })
}

/// Fast loader for `*-work-catalog.json` backed by an auto-maintained `*-work-catalog.bin` sidecar.
pub fn load_work_catalog_fast(
    json_path: &Path,
    expected_version: &str,
) -> Option<ShinzenWorkCatalog> {
    let (secs, nanos, jlen) = file_mtime_size(json_path)?;
    let bin_path = json_path.with_extension("bin");
    if let Ok(file) = File::open(&bin_path) {
        if let Ok(mmap) = unsafe { Mmap::map(&file) } {
            if let Some(cat) = decode_work_catalog_bin(&mmap, secs, nanos, jlen) {
                if cat.index_version == expected_version {
                    return Some(cat);
                }
            }
        }
    }
    let json_bytes = std::fs::read(json_path).ok()?;
    let cat: ShinzenWorkCatalog = serde_json::from_slice(&json_bytes).ok()?;
    if cat.index_version != expected_version {
        return None;
    }
    write_bin_atomic(&bin_path, &encode_work_catalog_bin(&cat, secs, nanos, jlen));
    Some(cat)
}

/// Write `*-work-catalog.json` and update its `*-work-catalog.bin` sidecar atomically.
pub fn write_work_catalog_with_bin(json_path: &Path, cat: &ShinzenWorkCatalog) {
    if let Some(parent) = json_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json_str) = serde_json::to_string_pretty(cat) {
        let _ = std::fs::write(json_path, json_str);
        if let Some((secs, nanos, jlen)) = file_mtime_size(json_path) {
            let bin_path = json_path.with_extension("bin");
            write_bin_atomic(&bin_path, &encode_work_catalog_bin(cat, secs, nanos, jlen));
        }
    }
}

/// Write `*-index.json` and update its `*-index.bin` sidecar atomically.
pub fn write_index_entries_with_bin(json_path: &Path, entries: &[IndexEntry]) {
    if let Some(parent) = json_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json_bytes) = serde_json::to_vec(entries) {
        let _ = std::fs::write(json_path, &json_bytes);
        if let Some((secs, nanos, jlen)) = file_mtime_size(json_path) {
            let bin_path = json_path.with_extension("bin");
            write_bin_atomic(&bin_path, &encode_index_bin(entries, secs, nanos, jlen));
        }
    }
}

fn write_bin_atomic(path: &Path, data: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    if std::fs::write(&tmp, data).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ============================================================================
// 2. SIMD PhrasePrefilter (`memchr::memmem`)
// ============================================================================

/// Precompiled SIMD required-character prefilter for CJK phrase queries.
/// Each branch corresponds to one `|`-separated alternative; a file may match
/// only if at least one branch has every required character group present in the bytes.
#[derive(Clone, Debug)]
pub struct PhrasePrefilter {
    /// branches -> groups (ordered rarest-first) -> variant UTF-8 byte sequences
    branches: Vec<Vec<Vec<Vec<u8>>>>,
}

impl PhrasePrefilter {
    /// Build from a raw literal query (like `応無所住而生其心` or `foo|bar`).
    pub fn from_raw_literal(input: &str) -> Option<Self> {
        if looks_like_user_regex(input) {
            return None;
        }
        let mut branches = Vec::new();
        for alt in input.split('|') {
            let chars: Vec<char> = alt
                .chars()
                .filter(|c| !c.is_whitespace() && !is_query_punct_char(*c))
                .collect();
            if chars.is_empty() {
                continue;
            }
            let mut groups: Vec<Vec<Vec<u8>>> = Vec::new();
            let mut seen_canon = Vec::new();
            for ch in chars {
                let canon = cjk_canonical_char(ch);
                if seen_canon.contains(&canon) {
                    continue;
                }
                seen_canon.push(canon);
                if let Some(vs) = cjk_variant_group_str(ch) {
                    let mut v = Vec::new();
                    for vc in vs.chars() {
                        let mut b = [0u8; 4];
                        v.push(vc.encode_utf8(&mut b).as_bytes().to_vec());
                    }
                    groups.push(v);
                } else if ch.is_ascii_alphabetic() {
                    let lo = ch.to_ascii_lowercase() as u8;
                    let hi = ch.to_ascii_uppercase() as u8;
                    groups.push(vec![vec![lo], vec![hi]]);
                } else {
                    let mut b = [0u8; 4];
                    groups.push(vec![ch.encode_utf8(&mut b).as_bytes().to_vec()]);
                }
            }
            // Prefer single-variant groups and later characters first (faster rejection).
            groups.reverse();
            groups.sort_by_key(|g| g.len());
            if !groups.is_empty() {
                branches.push(groups);
            }
        }
        (!branches.is_empty()).then_some(Self { branches })
    }

    /// Build from a `phrase_regex_literal(raw, XML_PHRASE_GAP)` pattern.
    pub fn from_xml_phrase_pattern(pattern: &str) -> Option<Self> {
        if !pattern.contains(XML_PHRASE_GAP) {
            return None;
        }
        let inner = if pattern.starts_with("(?:") && pattern.ends_with(')') {
            &pattern[3..pattern.len() - 1]
        } else {
            pattern
        };
        // Split top-level alternatives only outside XML_PHRASE_GAP by temporarily replacing the gap.
        const SENTINEL: &str = "\u{E000}";
        let replaced = inner.replace(XML_PHRASE_GAP, SENTINEL);
        let mut branches = Vec::new();
        for alt in replaced.split('|') {
            let mut groups: Vec<Vec<Vec<u8>>> = Vec::new();
            for token in alt.split(SENTINEL) {
                if token.is_empty() {
                    continue;
                }
                let variants = parse_char_class_token(token)?;
                if !variants.is_empty() {
                    groups.push(variants);
                }
            }
            if groups.is_empty() {
                return None;
            }
            groups.reverse();
            groups.sort_by_key(|g| g.len());
            branches.push(groups);
        }
        (!branches.is_empty()).then_some(Self { branches })
    }

    #[inline]
    pub fn may_match(&self, haystack: &[u8]) -> bool {
        self.branches.iter().any(|groups| {
            groups.iter().all(|variants| {
                variants
                    .iter()
                    .any(|needle| memmem::find(haystack, needle).is_some())
            })
        })
    }
}

pub(crate) fn parse_char_class_token(tok: &str) -> Option<Vec<Vec<u8>>> {
    let push_char = |out: &mut Vec<Vec<u8>>, ch: char| {
        if ch.is_ascii_alphabetic() {
            let lo = vec![ch.to_ascii_lowercase() as u8];
            let hi = vec![ch.to_ascii_uppercase() as u8];
            if !out.contains(&lo) {
                out.push(lo);
            }
            if !out.contains(&hi) {
                out.push(hi);
            }
        } else {
            let mut b = [0u8; 4];
            let v = ch.encode_utf8(&mut b).as_bytes().to_vec();
            if !out.contains(&v) {
                out.push(v);
            }
        }
    };
    if tok.starts_with('[') && tok.ends_with(']') && tok.len() >= 3 {
        let mut out = Vec::new();
        let mut chars = tok[1..tok.len() - 1].chars();
        while let Some(c) = chars.next() {
            let actual = if c == '\\' { chars.next()? } else { c };
            push_char(&mut out, actual);
        }
        Some(out)
    } else {
        // Single escaped or literal char
        let mut chars = tok.chars();
        let first = chars.next()?;
        let actual = if first == '\\' {
            let next = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            next
        } else {
            if chars.next().is_some() {
                return None;
            }
            first
        };
        let mut out = Vec::new();
        push_char(&mut out, actual);
        Some(out)
    }
}

// ============================================================================
// 3. Zero-False-Negative Corpus Bloom Filter (`*-bloom.bin`)
// ============================================================================

const BLOOM_MAGIC: &[u8; 8] = b"BUDBLM02";
pub const BLOOM_KIND_CJK: u8 = 1;
pub const BLOOM_KIND_INDIC: u8 = 2;

#[inline]
fn bloom_hashes(key: u64, bit_mask: usize) -> (usize, usize) {
    // SplitMix64 finalizer -> two independent bit positions
    let mut x = key.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let h1 = (x as usize) & bit_mask;
    let h2 = ((x >> 32) as usize) & bit_mask;
    (h1, h2)
}

#[inline]
fn set_bit(filter: &mut [u8], key: u64) {
    let bit_mask = (filter.len() * 8) - 1;
    let (b1, b2) = bloom_hashes(key, bit_mask);
    filter[b1 >> 3] |= 1u8 << (b1 & 7);
    filter[b2 >> 3] |= 1u8 << (b2 & 7);
}

#[inline]
fn test_bits(filter: &[u8], keys: &[u64]) -> bool {
    let bit_mask = (filter.len() * 8) - 1;
    for &key in keys {
        let (b1, b2) = bloom_hashes(key, bit_mask);
        if (filter[b1 >> 3] & (1u8 << (b1 & 7))) == 0 || (filter[b2 >> 3] & (1u8 << (b2 & 7))) == 0
        {
            return false;
        }
    }
    true
}

#[inline]
pub(crate) fn key_unigram(c: char) -> u64 {
    0x1000_0000_0000_0000u64 | (c as u32 as u64)
}

#[inline]
pub(crate) fn key_bigram(a: char, b: char) -> u64 {
    0x2000_0000_0000_0000u64 | ((a as u32 as u64) << 24) | (b as u32 as u64)
}

#[inline]
pub(crate) fn key_ascii_4gram(a: u8, b: u8, c: u8, d: u8) -> u64 {
    0x5000_0000_0000_0000u64
        | ((a as u64) << 24)
        | ((b as u64) << 16)
        | ((c as u64) << 8)
        | (d as u64)
}

#[inline]
pub(crate) fn key_ascii_trigram(a: u8, b: u8, c: u8) -> u64 {
    0x3000_0000_0000_0000u64 | ((a as u64) << 16) | ((b as u64) << 8) | (c as u64)
}

#[inline]
pub(crate) fn key_ascii_bigram(a: u8, b: u8) -> u64 {
    0x4000_0000_0000_0000u64 | ((a as u64) << 8) | (b as u64)
}

pub(crate) fn is_xml_lem_skip_tag(tag_name: &str) -> bool {
    matches!(tag_name, "note" | "rdg" | "sic" | "add" | "metamark")
}

pub(crate) fn is_xml_sic_skip_tag(tag_name: &str) -> bool {
    matches!(tag_name, "note" | "lem" | "corr" | "add" | "metamark")
}

/// Populate a split CJK bloom filter from raw TEI XML bytes:
/// - First half (`filter[..half]`): unigrams ONLY (never saturates even on 10MB+ CBETA files,
///   since a volume has at most ~5,000 distinct kanji).
/// - Second half (`filter[half..]`): bigrams across three parallel streams:
///   (A) all text outside `<...>` tags (including `<note>`, `<sic>`, `<back>` apparatus),
///   (B) main/corrected stream skipping `<note>`, `<rdg>`, `<sic>`, `<add>`, `<metamark>`,
///   (C) sic/variant stream skipping `<note>`, `<lem>`, `<corr>`, `<add>`, `<metamark>`.
fn populate_cjk_bloom(text: &str, filter: &mut [u8]) {
    let half = filter.len() / 2;
    let (uni_flt, bi_flt) = filter.split_at_mut(half);
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut prev_all: Option<char> = None;
    let mut prev_lem: Option<char> = None;
    let mut prev_sic: Option<char> = None;
    let mut lem_skip_depth: u32 = 0;
    let mut sic_skip_depth: u32 = 0;

    while i < len {
        if bytes[i] == b'<' {
            let start = i + 1;
            let end = match memchr::memchr(b'>', &bytes[start..]) {
                Some(off) => start + off,
                None => break,
            };
            let tag = &bytes[start..end];
            if !tag.is_empty() {
                let closing = tag[0] == b'/';
                let self_closing = !closing && tag[tag.len() - 1] == b'/';
                if !self_closing {
                    let name_start = if closing { 1 } else { 0 };
                    let mut name_end = name_start;
                    while name_end < tag.len()
                        && !tag[name_end].is_ascii_whitespace()
                        && tag[name_end] != b'/'
                    {
                        name_end += 1;
                    }
                    if let Ok(tname) = std::str::from_utf8(&tag[name_start..name_end]) {
                        let local = tname.rsplit(':').next().unwrap_or(tname);
                        if is_xml_lem_skip_tag(local) {
                            if closing {
                                lem_skip_depth = lem_skip_depth.saturating_sub(1);
                            } else {
                                lem_skip_depth += 1;
                            }
                        }
                        if is_xml_sic_skip_tag(local) {
                            if closing {
                                sic_skip_depth = sic_skip_depth.saturating_sub(1);
                            } else {
                                sic_skip_depth += 1;
                            }
                        }
                    }
                }
            }
            i = end + 1;
            continue;
        }
        // Scan text chunk until next '<'
        let next_lt = memchr::memchr(b'<', &bytes[i..])
            .map(|o| i + o)
            .unwrap_or(len);
        if let Ok(chunk) = std::str::from_utf8(&bytes[i..next_lt]) {
            for ch in chunk.chars() {
                if ch.is_whitespace() || is_query_punct_char(ch) {
                    continue;
                }
                let canon = if ch.is_ascii_alphabetic() {
                    ch.to_ascii_lowercase()
                } else {
                    cjk_canonical_char(ch)
                };
                set_bit(uni_flt, key_unigram(canon));
                if let Some(p) = prev_all {
                    set_bit(bi_flt, key_bigram(p, canon));
                }
                prev_all = Some(canon);

                if lem_skip_depth == 0 {
                    if let Some(p) = prev_lem {
                        set_bit(bi_flt, key_bigram(p, canon));
                    }
                    prev_lem = Some(canon);
                }
                if sic_skip_depth == 0 {
                    if let Some(p) = prev_sic {
                        set_bit(bi_flt, key_bigram(p, canon));
                    }
                    prev_sic = Some(canon);
                }
            }
        }
        i = next_lt;
    }
}

/// Fold a Latin/Indic character to its ASCII lowercase base letter (with z->s).
/// Note: G/J are NOT collapsed into `n` here so that multi-base classes like `[g...n...]`
/// in `--loose` queries are handled conservatively by splitting the n-gram run.
#[inline]
pub(crate) fn fold_latin_base(ch: char) -> Option<u8> {
    if ch.is_ascii_alphabetic() {
        let b = ch.to_ascii_lowercase() as u8;
        return Some(if b == b'z' { b's' } else { b });
    }
    if (ch as u32) <= 0x1eff {
        let mut base: Option<u8> = None;
        for c in ch.to_string().nfd() {
            if unicode_normalization::char::is_combining_mark(c) {
                continue;
            }
            for lc in c.to_lowercase() {
                if base.is_none() && lc.is_ascii_alphabetic() {
                    base = Some(lc as u8);
                } else {
                    return None;
                }
            }
        }
        return base.map(|b| if b == b'z' { b's' } else { b });
    }
    None
}

#[inline]
pub(crate) fn is_latin_or_ccc_combining(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0xfe20..=0xfe2f
    ) || unicode_normalization::char::is_combining_mark(ch)
}

/// Populate a split Indic/Research bloom filter (`filter[..half]` = 2/3-grams + non-ASCII,
/// `filter[half..]` = 4-grams ONLY so multi-megabyte Sanskrit/Pali files never saturate).
/// Does not strip XML tags so raw-line ripgrep over XML attributes/tags never false-negatives.
fn populate_indic_bloom(text: &str, filter: &mut [u8]) {
    let half = filter.len() / 2;
    let (small_flt, quad_flt) = filter.split_at_mut(half);
    let mut a0: Option<u8> = None;
    let mut a1: Option<u8> = None;
    let mut a2: Option<u8> = None;
    let mut prev_non_ascii: Option<char> = None;

    for ch in text.chars() {
        if let Some(b) = fold_latin_base(ch) {
            if let Some(p2) = a2 {
                set_bit(small_flt, key_ascii_bigram(p2, b));
                if let Some(p1) = a1 {
                    set_bit(small_flt, key_ascii_trigram(p1, p2, b));
                    if let Some(p0) = a0 {
                        set_bit(quad_flt, key_ascii_4gram(p0, p1, p2, b));
                    }
                }
            }
            a0 = a1;
            a1 = a2;
            a2 = Some(b);
            prev_non_ascii = None;
        } else if is_latin_or_ccc_combining(ch) {
            // Combining marks on a Latin letter do not break the Latin letter run
            continue;
        } else if ch.is_ascii() {
            if !ch.is_ascii_alphanumeric() {
                a0 = None;
                a1 = None;
                a2 = None;
            }
            prev_non_ascii = None;
        } else {
            // Devanagari / CJK / Tibetan / etc.
            a0 = None;
            a1 = None;
            a2 = None;
            if !ch.is_whitespace() && !is_query_punct_char(ch) {
                let canon = cjk_canonical_char(ch);
                set_bit(small_flt, key_unigram(canon));
                if let Some(p) = prev_non_ascii {
                    set_bit(small_flt, key_bigram(p, canon));
                }
                prev_non_ascii = Some(canon);
            }
        }
    }
}

/// Build and save a bloom filter archive for a corpus.
pub fn build_corpus_bloom(
    name: &str,
    root: &Path,
    paths: &[PathBuf],
    kind: u8,
    filter_bytes: usize,
    decode_utf16: bool,
) -> Option<PathBuf> {
    if paths.is_empty() || !filter_bytes.is_power_of_two() {
        return None;
    }
    let cache = crate::path_resolver::cache_dir();
    let _ = std::fs::create_dir_all(&cache);
    let out_path = cache.join(format!("{name}-bloom.bin"));
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_str = root_canon.to_string_lossy().to_string();

    let filters: Vec<(String, Vec<u8>)> = paths
        .par_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string();
            let mut flt = vec![0u8; filter_bytes];
            if let Ok(bytes) = std::fs::read(p) {
                let content = if decode_utf16 && bytes.starts_with(&[0xFF, 0xFE]) {
                    encoding_rs::UTF_16LE.decode(&bytes).0.into_owned()
                } else if decode_utf16 && bytes.starts_with(&[0xFE, 0xFF]) {
                    encoding_rs::UTF_16BE.decode(&bytes).0.into_owned()
                } else {
                    String::from_utf8_lossy(&bytes).into_owned()
                };
                if kind == BLOOM_KIND_CJK {
                    populate_cjk_bloom(&content, &mut flt);
                } else {
                    populate_indic_bloom(&content, &mut flt);
                }
            }
            (rel, flt)
        })
        .collect();

    let total_paths_bytes: usize = filters.iter().map(|(r, _)| 4 + r.len()).sum();
    let mut buf = Vec::with_capacity(
        8 + 1 + 4 + 4 + root_str.len() + 4 + total_paths_bytes + filters.len() * filter_bytes,
    );
    buf.extend_from_slice(BLOOM_MAGIC);
    buf.push(kind);
    put_u32(&mut buf, filter_bytes as u32);
    put_str(&mut buf, &root_str);
    put_u32(&mut buf, filters.len() as u32);
    for (rel, _) in &filters {
        put_str(&mut buf, rel);
    }
    for (_, flt) in &filters {
        buf.extend_from_slice(flt);
    }
    write_bin_atomic(&out_path, &buf);
    // Invalidate in-memory mmap cache for this corpus name
    if let Some(m) = BLOOM_MMAP_CACHE.get() {
        m.lock().unwrap().remove(name);
    }
    Some(out_path)
}

pub struct LoadedBloom {
    mmap: Mmap,
    kind: u8,
    filter_bytes: usize,
    root_canon: String,
    rel_paths: Vec<String>,
    filters_offset: usize,
}

static BLOOM_MMAP_CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<LoadedBloom>>>>> =
    OnceLock::new();

fn load_corpus_bloom(name: &str, root: &Path) -> Option<Arc<LoadedBloom>> {
    let root_canon = std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .to_string();

    let cache = BLOOM_MMAP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(entry) = cache.lock().unwrap().get(name).cloned() {
        return entry.filter(|b| b.root_canon == root_canon);
    }

    let path = crate::path_resolver::cache_dir().join(format!("{name}-bloom.bin"));
    let loaded = (|| -> Option<Arc<LoadedBloom>> {
        let file = File::open(&path).ok()?;
        let mmap = unsafe { Mmap::map(&file).ok()? };
        let data: &[u8] = &mmap;
        if data.len() < 21 || &data[0..8] != BLOOM_MAGIC {
            return None;
        }
        let kind = data[8];
        let mut pos = 9;
        let filter_bytes = get_u32(data, &mut pos)? as usize;
        if filter_bytes == 0 || !filter_bytes.is_power_of_two() {
            return None;
        }
        let stored_root = get_str(data, &mut pos)?;
        let count = get_u32(data, &mut pos)? as usize;
        let mut rel_paths = Vec::with_capacity(count);
        for _ in 0..count {
            rel_paths.push(get_str(data, &mut pos)?);
        }
        let filters_offset = pos;
        if filters_offset + count.checked_mul(filter_bytes)? > data.len() {
            return None;
        }
        Some(Arc::new(LoadedBloom {
            mmap,
            kind,
            filter_bytes,
            root_canon: stored_root,
            rel_paths,
            filters_offset,
        }))
    })();

    cache
        .lock()
        .unwrap()
        .insert(name.to_string(), loaded.clone());
    loaded.filter(|b| b.root_canon == root_canon)
}

/// Extract split bloom query keys `(unigram_keys, bigram_keys)` for a CJK query.
pub(crate) fn cjk_query_bloom_keys(query: &str) -> Option<Vec<(Vec<u64>, Vec<u64>)>> {
    let mut branches: Vec<(Vec<u64>, Vec<u64>)> = Vec::new();
    if query.contains(XML_PHRASE_GAP) {
        let inner = if query.starts_with("(?:") && query.ends_with(')') {
            &query[3..query.len() - 1]
        } else {
            query
        };
        const SENTINEL: &str = "\u{E000}";
        let replaced = inner.replace(XML_PHRASE_GAP, SENTINEL);
        for alt in replaced.split('|') {
            let mut chars = Vec::new();
            for tok in alt.split(SENTINEL) {
                if tok.is_empty() {
                    continue;
                }
                let variants = parse_char_class_token(tok)?;
                let first_str = std::str::from_utf8(variants.first()?).ok()?;
                let ch = first_str.chars().next()?;
                chars.push(if ch.is_ascii_alphabetic() {
                    ch.to_ascii_lowercase()
                } else {
                    cjk_canonical_char(ch)
                });
            }
            if chars.is_empty() || chars.iter().any(|c| c.is_ascii()) {
                return None;
            }
            let uni: Vec<u64> = chars.iter().map(|&c| key_unigram(c)).collect();
            let bi: Vec<u64> = chars.windows(2).map(|w| key_bigram(w[0], w[1])).collect();
            branches.push((uni, bi));
        }
    } else {
        if looks_like_user_regex(query) {
            return None;
        }
        for alt in query.split('|') {
            let chars: Vec<char> = alt
                .chars()
                .filter(|c| !c.is_whitespace() && !is_query_punct_char(*c))
                .map(|c| {
                    if c.is_ascii_alphabetic() {
                        c.to_ascii_lowercase()
                    } else {
                        cjk_canonical_char(c)
                    }
                })
                .collect();
            if chars.is_empty() {
                continue;
            }
            if chars.iter().any(|c| c.is_ascii()) {
                return None;
            }
            let uni: Vec<u64> = chars.iter().map(|&c| key_unigram(c)).collect();
            let bi: Vec<u64> = chars.windows(2).map(|w| key_bigram(w[0], w[1])).collect();
            branches.push((uni, bi));
        }
    }
    (!branches.is_empty()).then_some(branches)
}

/// Extract split bloom query keys `(small_keys, quad_keys)` for an Indic / Research query.
pub(crate) fn indic_query_bloom_keys(query: &str) -> Option<(Vec<u64>, Vec<u64>)> {
    if query.is_empty() {
        return None;
    }
    // Recover literal base characters when query was built by `indic_query_pattern`.
    let raw_for_keys: String;
    let src = if let Some(rest) = query.strip_prefix("(?i)") {
        // Parse `[...]\p{M}*`, `(?:...|...)`, `\s*`, or literal chars produced by indic_query_pattern
        if let Some(recovered) = recover_indic_pattern_chars(rest) {
            raw_for_keys = recovered;
            raw_for_keys.as_str()
        } else {
            return None;
        }
    } else if looks_like_user_regex(query) || query.contains('|') {
        return None;
    } else {
        query
    };

    let mut small_keys = Vec::new();
    let mut quad_keys = Vec::new();
    let mut ascii_run: Vec<u8> = Vec::new();
    let mut non_ascii_run: Vec<char> = Vec::new();

    let flush_runs = |ascii_run: &mut Vec<u8>,
                      non_ascii_run: &mut Vec<char>,
                      small_keys: &mut Vec<u64>,
                      quad_keys: &mut Vec<u64>| {
        if ascii_run.len() >= 4 {
            for w in ascii_run.windows(4) {
                quad_keys.push(key_ascii_4gram(w[0], w[1], w[2], w[3]));
            }
        } else if ascii_run.len() == 3 {
            small_keys.push(key_ascii_trigram(ascii_run[0], ascii_run[1], ascii_run[2]));
        } else if ascii_run.len() == 2 {
            small_keys.push(key_ascii_bigram(ascii_run[0], ascii_run[1]));
        }
        ascii_run.clear();

        for &c in non_ascii_run.iter() {
            small_keys.push(key_unigram(c));
        }
        for w in non_ascii_run.windows(2) {
            small_keys.push(key_bigram(w[0], w[1]));
        }
        non_ascii_run.clear();
    };

    for ch in src.chars() {
        if let Some(b) = fold_latin_base(ch) {
            if !non_ascii_run.is_empty() {
                flush_runs(
                    &mut ascii_run,
                    &mut non_ascii_run,
                    &mut small_keys,
                    &mut quad_keys,
                );
            }
            ascii_run.push(b);
        } else if is_latin_or_ccc_combining(ch) {
            continue;
        } else if ch.is_ascii() {
            flush_runs(
                &mut ascii_run,
                &mut non_ascii_run,
                &mut small_keys,
                &mut quad_keys,
            );
        } else if !ch.is_whitespace() && !is_query_punct_char(ch) {
            if !ascii_run.is_empty() {
                flush_runs(
                    &mut ascii_run,
                    &mut non_ascii_run,
                    &mut small_keys,
                    &mut quad_keys,
                );
            }
            non_ascii_run.push(cjk_canonical_char(ch));
        } else {
            flush_runs(
                &mut ascii_run,
                &mut non_ascii_run,
                &mut small_keys,
                &mut quad_keys,
            );
        }
    }
    flush_runs(
        &mut ascii_run,
        &mut non_ascii_run,
        &mut small_keys,
        &mut quad_keys,
    );
    (!small_keys.is_empty() || !quad_keys.is_empty()).then_some((small_keys, quad_keys))
}

pub(crate) fn recover_indic_pattern_chars(pat: &str) -> Option<String> {
    let mut out = String::new();
    let bytes = pat.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if pat[i..].starts_with("\\s*") {
            out.push(' ');
            i += 3;
        } else if pat[i..].starts_with("\\p{M}*") {
            // If \p{M}* follows a non-ASCII char (e.g. Devanagari loose query),
            // break the non-ASCII run so we check unigrams only (zero false negatives across Mc matras).
            if out.chars().next_back().is_some_and(|c| !c.is_ascii()) {
                out.push(' ');
            }
            i += 6;
        } else if bytes[i] == b'[' {
            let end = memchr::memchr(b']', &bytes[i + 1..])? + i + 1;
            let inside = &pat[i + 1..end];
            // Check whether every character in the class folds to the same Latin base letter.
            // If it spans multiple bases (e.g. HK G/J matching both g/j and n), emit a space
            // so we never require an n-gram crossing an ambiguous letter (zero false negatives).
            let mut common_base: Option<Option<u8>> = None;
            let mut single_char: Option<char> = None;
            let mut chars = inside.chars();
            while let Some(c) = chars.next() {
                let actual = if c == '\\' { chars.next()? } else { c };
                if single_char.is_none() {
                    single_char = Some(actual);
                }
                let fb = fold_latin_base(actual);
                match common_base {
                    None => common_base = Some(fb),
                    Some(prev) if prev != fb => {
                        common_base = Some(None);
                        break;
                    }
                    _ => {}
                }
            }
            match common_base {
                Some(Some(b)) => out.push(b as char),
                _ => {
                    if let Some(c) = single_char {
                        if !c.is_ascii()
                            && inside
                                .chars()
                                .all(|x| cjk_canonical_char(x) == cjk_canonical_char(c))
                        {
                            out.push(c);
                        } else {
                            out.push(' ');
                        }
                    } else {
                        out.push(' ');
                    }
                }
            }
            i = end + 1;
        } else if pat[i..].starts_with("(?:") {
            let end = memchr::memchr(b')', &bytes[i + 3..])? + i + 3;
            let inside = &pat[i + 3..end];
            // Only recover strict NFC/NFD single-character equivalence groups produced by
            // `indic_query_pattern` (where every alternative folds to the same single base char).
            // Any user regex like `(?i)(?:dharma|karma)` returns None to safely bypass bloom.
            let mut common_base: Option<u8> = None;
            let mut common_non_ascii: Option<char> = None;
            for alt in inside.split('|') {
                let mut base_count = 0usize;
                let mut alt_base: Option<u8> = None;
                let mut alt_non_ascii: Option<char> = None;
                let mut chars = alt.chars();
                while let Some(c) = chars.next() {
                    let actual = if c == '\\' { chars.next()? } else { c };
                    if is_latin_or_ccc_combining(actual) {
                        continue;
                    }
                    base_count += 1;
                    if base_count > 1 {
                        return None;
                    }
                    if let Some(b) = fold_latin_base(actual) {
                        alt_base = Some(b);
                    } else if !actual.is_ascii() {
                        alt_non_ascii = Some(cjk_canonical_char(actual));
                    } else {
                        return None;
                    }
                }
                if base_count != 1 {
                    return None;
                }
                if let Some(b) = alt_base {
                    if let Some(prev) = common_base {
                        if prev != b {
                            return None;
                        }
                    } else if common_non_ascii.is_some() {
                        return None;
                    } else {
                        common_base = Some(b);
                    }
                } else if let Some(na) = alt_non_ascii {
                    if let Some(prev) = common_non_ascii {
                        if prev != na {
                            return None;
                        }
                    } else if common_base.is_some() {
                        return None;
                    } else {
                        common_non_ascii = Some(na);
                    }
                }
            }
            if let Some(b) = common_base {
                out.push(b as char);
            } else if let Some(na) = common_non_ascii {
                out.push(na);
            } else {
                return None;
            }
            i = end + 1;
        } else if bytes[i] == b'\\' {
            let rest = &pat[i + 1..];
            let ch = rest.chars().next()?;
            out.push(ch);
            i += 1 + ch.len_utf8();
        } else {
            let ch = pat[i..].chars().next()?;
            if ".+*?(){}^$|".contains(ch) {
                return None;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Some(out)
}

/// Filter candidate file paths using the memory-mapped corpus bloom filter if available.
/// Returns `Some(candidate_paths)` when the bloom filter is present, valid for `root`,
/// and applicable to `query`; returns `None` to fall back to scanning all paths.
pub fn filter_paths_with_bloom(
    corpus_name: &str,
    root: &Path,
    query: &str,
) -> Option<Vec<PathBuf>> {
    if std::env::var_os("BUDDHA_DISABLE_BLOOM").is_some() {
        return None;
    }
    let bloom = load_corpus_bloom(corpus_name, root)?;
    let data = &bloom.mmap[bloom.filters_offset..];
    let fb = bloom.filter_bytes;

    match bloom.kind {
        BLOOM_KIND_CJK => {
            let branches = cjk_query_bloom_keys(query)?;
            let half = fb / 2;
            let mut out = Vec::new();
            for (idx, rel) in bloom.rel_paths.iter().enumerate() {
                let flt = &data[idx * fb..(idx + 1) * fb];
                let (uni_flt, bi_flt) = flt.split_at(half);
                if branches
                    .iter()
                    .any(|(uni, bi)| test_bits(uni_flt, uni) && test_bits(bi_flt, bi))
                {
                    out.push(root.join(rel));
                }
            }
            Some(out)
        }
        BLOOM_KIND_INDIC => {
            let (small_keys, quad_keys) = indic_query_bloom_keys(query)?;
            let half = fb / 2;
            let mut out = Vec::new();
            for (idx, rel) in bloom.rel_paths.iter().enumerate() {
                let flt = &data[idx * fb..(idx + 1) * fb];
                let (small_flt, quad_flt) = flt.split_at(half);
                if test_bits(quad_flt, &quad_keys) && test_bits(small_flt, &small_keys) {
                    out.push(root.join(rel));
                }
            }
            Some(out)
        }
        _ => None,
    }
}

// ============================================================================
// 4. Zero-Regex SIMD XML Phrase Matcher (`XmlPhraseEngine`)
// ============================================================================

/// A match found by [`XmlPhraseEngine`] inside raw XML bytes.
#[derive(Debug, Clone)]
pub struct XmlPhraseHit {
    pub line_number: usize,
    pub line_content: String,
    pub rel_start: usize,
    pub rel_end: usize,
}

struct XmlPhraseBranch {
    /// Ordered sequence of character-variant byte sequences for the phrase.
    groups: Vec<Vec<Vec<u8>>>,
    /// Precompiled SIMD `memmem` finders for `groups[0]`.
    first_finders: Vec<memmem::Finder<'static>>,
}

/// Zero-regex SIMD phrase matcher implementing exact `XML_PHRASE_GAP` semantics.
/// Avoids compiling giant multiline `grep_regex` automata (~19ms -> ~0.005ms) and scans
/// raw UTF-8 XML bytes via `memchr::memmem`, early-stopping after `max_matches_per_file`.
pub struct XmlPhraseEngine {
    branches: Vec<XmlPhraseBranch>,
}

#[inline]
pub(crate) fn is_unicode_punct_gap(ch: char) -> bool {
    if ch.is_ascii_punctuation() {
        return true;
    }
    let cp = ch as u32;
    matches!(
        cp,
        0x00A1
            | 0x00A7
            | 0x00AB
            | 0x00B6..=0x00B7
            | 0x00BB
            | 0x00BF
            | 0x2010..=0x2027
            | 0x2030..=0x205E
            | 0x3001..=0x3003
            | 0x3008..=0x3011
            | 0x3014..=0x301F
            | 0x3030
            | 0x303D
            | 0x30A0
            | 0x30FB
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE52
            | 0xFE54..=0xFE61
            | 0xFE63
            | 0xFE68
            | 0xFE6A..=0xFE6B
            | 0xFF01..=0xFF03
            | 0xFF05..=0xFF0A
            | 0xFF0C..=0xFF0F
            | 0xFF1A..=0xFF1B
            | 0xFF1F..=0xFF20
            | 0xFF3B..=0xFF3D
            | 0xFF3F
            | 0xFF5B
            | 0xFF5D
            | 0xFF5F..=0xFF65
    )
}

#[inline]
fn match_group_at(bytes: &[u8], pos: usize, variants: &[Vec<u8>]) -> Option<usize> {
    let rest = &bytes[pos..];
    for v in variants {
        if rest.starts_with(v) {
            return Some(pos + v.len());
        }
    }
    None
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// If `bytes[pos..]` starts with `<(note|rdg|sic|add|metamark)\b[^>]*>[^<]*</\1>`,
/// returns `Some((after_open_gt, after_close_gt))`.
#[inline]
pub(crate) fn try_skip_gap_element(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    let gt = pos + 1 + memchr::memchr(b'>', &bytes[pos + 1..])?;
    let tag_slice = &bytes[pos + 1..gt];
    let tag_name: &[u8] = if tag_slice.len() >= 4 && tag_slice[..4].eq_ignore_ascii_case(b"note") {
        b"note"
    } else if tag_slice.len() >= 3 && tag_slice[..3].eq_ignore_ascii_case(b"rdg") {
        b"rdg"
    } else if tag_slice.len() >= 3 && tag_slice[..3].eq_ignore_ascii_case(b"sic") {
        b"sic"
    } else if tag_slice.len() >= 3 && tag_slice[..3].eq_ignore_ascii_case(b"add") {
        b"add"
    } else if tag_slice.len() >= 8 && tag_slice[..8].eq_ignore_ascii_case(b"metamark") {
        b"metamark"
    } else {
        return None;
    };
    // Enforce `\b` word boundary after tag name
    if tag_slice.len() > tag_name.len() && is_word_byte(tag_slice[tag_name.len()]) {
        return None;
    }
    // Check `[^<]*</tag_name>`
    let after_open = gt + 1;
    let next_lt = after_open + memchr::memchr(b'<', &bytes[after_open..])?;
    let close_start = next_lt + 1;
    let close_end = close_start + 1 + tag_name.len();
    if close_end < bytes.len()
        && bytes[close_start] == b'/'
        && bytes[close_start + 1..close_end].eq_ignore_ascii_case(tag_name)
        && bytes[close_end] == b'>'
    {
        Some((after_open, close_end + 1))
    } else {
        None
    }
}

fn match_xml_phrase_tail(
    bytes: &[u8],
    mut pos: usize,
    rest: &[Vec<Vec<u8>>],
    failed: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    if rest.is_empty() {
        return Some(pos);
    }
    let rem_len = rest.len();
    let start_pos = pos;
    if failed.contains(&(start_pos, rem_len)) {
        return None;
    }
    let next_variants = &rest[0];
    while pos < bytes.len() {
        if let Some(after_ch) = match_group_at(bytes, pos, next_variants) {
            if let Some(end) = match_xml_phrase_tail(bytes, after_ch, &rest[1..], failed) {
                return Some(end);
            }
            failed.push((start_pos, rem_len));
            return None;
        }
        let b = bytes[pos];
        if b == b'<' {
            if let Some((after_open, after_close)) = try_skip_gap_element(bytes, pos) {
                let inner = &bytes[after_open..after_close];
                let can_enter = next_variants
                    .iter()
                    .any(|v| memmem::find(inner, v).is_some());
                if !can_enter {
                    // No candidate char inside `<note>...</note>`: simply advance iteratively (zero recursion!).
                    pos = after_close;
                    continue;
                }
                // Greedy first: skip entire `<note>...</note>` (matches XML_PHRASE_GAP priority)
                if let Some(end) = match_xml_phrase_tail(bytes, after_close, rest, failed) {
                    return Some(end);
                }
                // Backtrack into `<note>` with memoization (O(N) worst-case, no exponential blowup)
                if let Some(end) = match_xml_phrase_tail(bytes, after_open, rest, failed) {
                    return Some(end);
                }
                failed.push((start_pos, rem_len));
                return None;
            }
            // Any other `<[^>]*>` tag
            let gt = pos + 1 + memchr::memchr(b'>', &bytes[pos + 1..])?;
            pos = gt + 1;
            continue;
        }
        if b < 0x80 {
            if b.is_ascii_whitespace() || b.is_ascii_punctuation() {
                pos += 1;
                continue;
            }
            failed.push((start_pos, rem_len));
            return None;
        }
        // Decode one UTF-8 character
        let tail_str = match std::str::from_utf8(&bytes[pos..bytes.len().min(pos + 4)]) {
            Ok(s) => s,
            Err(e) => {
                let valid = e.valid_up_to();
                if valid == 0 {
                    failed.push((start_pos, rem_len));
                    return None;
                }
                unsafe { std::str::from_utf8_unchecked(&bytes[pos..pos + valid]) }
            }
        };
        let Some(ch) = tail_str.chars().next() else {
            failed.push((start_pos, rem_len));
            return None;
        };
        if ch.is_whitespace() || is_unicode_punct_gap(ch) {
            pos += ch.len_utf8();
            continue;
        }
        failed.push((start_pos, rem_len));
        return None;
    }
    failed.push((start_pos, rem_len));
    None
}

impl XmlPhraseEngine {
    pub fn from_xml_phrase_pattern(pattern: &str) -> Option<Self> {
        if !pattern.contains(XML_PHRASE_GAP) {
            return None;
        }
        let inner = if pattern.starts_with("(?:") && pattern.ends_with(')') {
            &pattern[3..pattern.len() - 1]
        } else {
            pattern
        };
        const SENTINEL: &str = "\u{E000}";
        let replaced = inner.replace(XML_PHRASE_GAP, SENTINEL);
        let mut branches = Vec::new();
        for alt in replaced.split('|') {
            let mut groups: Vec<Vec<Vec<u8>>> = Vec::new();
            for token in alt.split(SENTINEL) {
                if token.is_empty() {
                    continue;
                }
                let variants = parse_char_class_token(token)?;
                if variants.is_empty() {
                    return None;
                }
                groups.push(variants);
            }
            if groups.is_empty() {
                return None;
            }
            let first_finders = groups[0]
                .iter()
                .map(|v| memmem::Finder::new(v).into_owned())
                .collect();
            branches.push(XmlPhraseBranch {
                groups,
                first_finders,
            });
        }
        (!branches.is_empty()).then_some(Self { branches })
    }

    pub fn search_bytes(&self, bytes: &[u8], max_matches: usize) -> Vec<XmlPhraseHit> {
        self.search_bytes_from(bytes, max_matches, 1)
    }

    pub fn search_bytes_from(
        &self,
        bytes: &[u8],
        max_matches: usize,
        base_line_num: usize,
    ) -> Vec<XmlPhraseHit> {
        if max_matches == 0 || bytes.is_empty() {
            return Vec::new();
        }
        // Cache each first-char finder's next match position so absent variants (e.g. 応/应 in
        // a file with only 應) are scanned once instead of O(hits * file_size).
        let mut next_pos: Vec<Vec<Option<usize>>> = self
            .branches
            .iter()
            .map(|br| br.first_finders.iter().map(|f| f.find(bytes)).collect())
            .collect();

        let mut hits: Vec<XmlPhraseHit> = Vec::with_capacity(max_matches.min(16));
        let mut cursor = 0usize;
        let mut counted_until = 0usize;
        let mut current_line = base_line_num.max(1);
        let mut last_line_end_raw: Option<usize> = None;
        let mut failed: Vec<(usize, usize)> = Vec::new();

        while cursor < bytes.len() {
            let mut best_start: Option<usize> = None;
            for (bi, br) in self.branches.iter().enumerate() {
                for (fi, finder) in br.first_finders.iter().enumerate() {
                    let slot = &mut next_pos[bi][fi];
                    if let Some(p) = *slot {
                        if p < cursor {
                            *slot = finder.find(&bytes[cursor..]).map(|off| cursor + off);
                        }
                    }
                    if let Some(p) = *slot {
                        if best_start.is_none_or(|b| p < b) {
                            best_start = Some(p);
                        }
                    }
                }
            }
            let Some(start) = best_start else {
                break;
            };
            let line_start = memchr::memrchr(b'\n', &bytes[..start])
                .map(|p| p + 1)
                .unwrap_or(0);
            // Once max_matches is reached, only matches inside or immediately adjacent to the
            // last hit's line range can still extend that multiline batch.
            if hits.len() >= max_matches
                && last_line_end_raw.is_none_or(|prev_end| line_start > prev_end + 1)
            {
                break;
            }
            // Check branches in pattern order at `start`
            let mut matched_end: Option<usize> = None;
            for br in &self.branches {
                if let Some(after_first) = match_group_at(bytes, start, &br.groups[0]) {
                    failed.clear();
                    if let Some(end) =
                        match_xml_phrase_tail(bytes, after_first, &br.groups[1..], &mut failed)
                    {
                        matched_end = Some(end);
                        break;
                    }
                }
            }
            if let Some(end) = matched_end {
                let line_end_raw = memchr::memchr(b'\n', &bytes[end..])
                    .map(|o| end + o)
                    .unwrap_or(bytes.len());
                if let Some(prev_end) = last_line_end_raw {
                    if line_start <= prev_end + 1 {
                        // Still inside or adjacent to the previous multiline batch
                        if line_end_raw > prev_end {
                            let ext_start = (prev_end + 1).min(bytes.len());
                            let ext_end =
                                if line_end_raw > ext_start && bytes[line_end_raw - 1] == b'\r' {
                                    line_end_raw - 1
                                } else {
                                    line_end_raw
                                };
                            if let Some(last_hit) = hits.last_mut() {
                                last_hit.line_content.push('\n');
                                last_hit.line_content.push_str(
                                    String::from_utf8_lossy(&bytes[ext_start..ext_end]).trim_end(),
                                );
                            }
                            last_line_end_raw = Some(line_end_raw);
                        }
                        cursor = end.max(start + 1);
                        continue;
                    }
                }
                if hits.len() >= max_matches {
                    break;
                }
                let line_end = if line_end_raw > line_start && bytes[line_end_raw - 1] == b'\r' {
                    line_end_raw - 1
                } else {
                    line_end_raw
                };
                if line_start > counted_until {
                    current_line +=
                        memchr::memchr_iter(b'\n', &bytes[counted_until..line_start]).count();
                    counted_until = line_start;
                }
                let line_content = String::from_utf8_lossy(&bytes[line_start..line_end])
                    .trim_end()
                    .to_owned();
                hits.push(XmlPhraseHit {
                    line_number: current_line,
                    line_content,
                    rel_start: start - line_start,
                    rel_end: end - line_start,
                });
                last_line_end_raw = Some(line_end_raw);
                cursor = end.max(start + 1);
            } else {
                // Advance past the UTF-8 character at `start`
                let mut step = start + 1;
                while step < bytes.len() && (bytes[step] & 0xC0) == 0x80 {
                    step += 1;
                }
                cursor = step;
            }
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_utils::{indic_query_pattern, phrase_regex_literal};

    #[test]
    fn index_bin_cache_roundtrip_and_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("test-index.json");
        let f1 = dir.path().join("T08n0235.xml");
        let f2 = dir.path().join("T08n0251.xml");
        std::fs::write(&f1, b"<TEI/>").unwrap();
        std::fs::write(&f2, b"<TEI/>").unwrap();
        let mut meta = BTreeMap::new();
        meta.insert("indexVersion".to_string(), "v1".to_string());
        let entries = vec![
            IndexEntry {
                id: "T08n0235".to_string(),
                title: "金剛般若波羅蜜經".to_string(),
                path: f1.to_string_lossy().to_string(),
                meta: Some(meta),
            },
            IndexEntry {
                id: "T08n0251".to_string(),
                title: "般若波羅蜜多心經".to_string(),
                path: f2.to_string_lossy().to_string(),
                meta: None,
            },
        ];
        write_index_entries_with_bin(&json_path, &entries);
        assert!(json_path.with_extension("bin").exists());
        let loaded = load_index_entries_fast(&json_path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].id, "T08n0235");
        assert_eq!(loaded[1].meta, None);

        // Zero-copy mmap search
        let hits =
            search_index_bin_best_match(&json_path, "金剛般若", 5, false, IndexValidator::Basic)
                .unwrap();
        assert_eq!(hits.first().unwrap().1.id, "T08n0235");

        let by_id = find_index_bin_entries_by_ids(&json_path, &["T08n0251"]).unwrap();
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].title, "般若波羅蜜多心經");

        // Overwrite JSON with different length -> must invalidate stale .bin transparently
        let updated = vec![entries[0].clone()];
        std::fs::write(&json_path, serde_json::to_vec(&updated).unwrap()).unwrap();
        let reloaded = load_index_entries_fast(&json_path).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].id, "T08n0235");
    }

    #[test]
    fn xml_phrase_engine_matches_notes_multiline_and_backtracking() {
        let xml = concat!(
            "<TEI>\n",
            "<lb n=\"0749c22\"/>應<note type=\"inline\">割註</note>無所\n",
            "<lb n=\"0749c23\"/>住而生其心。\n",
            "<lb n=\"0749c24\"/>甲<note>乙</note>丙\n",
        );
        let pat = phrase_regex_literal("応無所住而生其心", XML_PHRASE_GAP).unwrap();
        let eng = XmlPhraseEngine::from_xml_phrase_pattern(&pat).unwrap();
        let hits = eng.search_bytes(xml.as_bytes(), 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_number, 2);
        assert!(hits[0].line_content.contains("0749c22"));
        assert!(hits[0].line_content.contains("0749c23"));

        // Backtracking into <note> when target is inside <note>
        let pat2 = phrase_regex_literal("甲乙", XML_PHRASE_GAP).unwrap();
        let eng2 = XmlPhraseEngine::from_xml_phrase_pattern(&pat2).unwrap();
        let hits2 = eng2.search_bytes(xml.as_bytes(), 5);
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].line_number, 4);
    }

    #[test]
    fn phrase_prefilter_variants_and_alternatives() {
        let pf = PhrasePrefilter::from_raw_literal("応無所住而生其心").unwrap();
        assert!(pf.may_match("應無所住而生其心".as_bytes()));
        assert!(!pf.may_match("般若波羅蜜多心經".as_bytes()));

        let pat = phrase_regex_literal("応無所住|般若心経", XML_PHRASE_GAP).unwrap();
        let pf2 = PhrasePrefilter::from_xml_phrase_pattern(&pat).unwrap();
        assert!(pf2.may_match("應<lb/>無所住".as_bytes()));
        assert!(pf2.may_match("般若心經".as_bytes()));
        assert!(!pf2.may_match("法華經".as_bytes()));
    }

    #[test]
    fn cjk_bloom_zero_false_negatives_across_notes_and_sic() {
        let xml = "<TEI><text><body><p>應<note type=\"inline\">割註</note>無所<lb/>住<choice><sic>舊</sic><corr>而</corr></choice>生其心</p></body></text></TEI>";
        let mut flt = vec![0u8; 512];
        populate_cjk_bloom(xml, &mut flt);
        let (uni_flt, bi_flt) = flt.split_at(256);
        let matches_split = |q: &str| {
            cjk_query_bloom_keys(q)
                .unwrap()
                .iter()
                .any(|(uni, bi)| test_bits(uni_flt, uni) && test_bits(bi_flt, bi))
        };

        // Bridging <note> and <choice><corr>
        assert!(matches_split("応無所住而生其心"));
        // Inside <note>
        assert!(matches_split("割註"));
        // Across <choice><sic> (matched_in: "sic")
        assert!(matches_split("住舊生"));
        // Non-present phrase should fail bloom
        assert!(!matches_split("即身成佛義真言"));
        // ASCII query safely bypasses CJK bloom
        assert!(cjk_query_bloom_keys("T08n0235").is_none());
    }

    #[test]
    fn indic_bloom_zero_false_negatives_loose_hk_and_devanagari() {
        let text = "yogaś cittavṛttinirodhaḥ saṅgha saṃgha nāciketaḥ नाचिकेता";
        let mut flt = vec![0u8; 512];
        populate_indic_bloom(text, &mut flt);
        let (small_flt, quad_flt) = flt.split_at(256);

        for q in [
            indic_query_pattern("cittavrttinirodha", true),
            indic_query_pattern("citta vrtti", true),
            indic_query_pattern("saGgha", true),
            indic_query_pattern("saṃgha", false),
            indic_query_pattern("samgha", true),
            indic_query_pattern("yogaz", true),
            indic_query_pattern("नच", true),
            indic_query_pattern("नाचिकेता", false),
        ] {
            let (sk, qk) = indic_query_bloom_keys(&q).unwrap_or_else(|| panic!("no keys for {q}"));
            assert!(
                test_bits(small_flt, &sk) && test_bits(quad_flt, &qk),
                "false negative for query pattern: {q}"
            );
        }
        // User regex with alternation must safely bypass bloom
        assert!(indic_query_bloom_keys("(?i)(?:dharma|karma)").is_none());
    }
}
