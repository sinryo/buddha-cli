//! PHOTON-inspired vertical multi-resolution search engine:
//!
//! 1. **Hierarchical Inverted Posting Index (`BUDINV01`, `*-inv.bin`)**:
//!    - Stores sorted canonical `doc_id` posting lists (delta-varint compressed) keyed by
//!      zero-false-negative CJK unigrams/3-stream bigrams or Indic 2/3/4-grams & non-ASCII n-grams.
//!    - Zero-copy `mmap` open (no eager path `String` allocations); O(log K) binary search +
//!      rarest-first posting intersection returns exact candidate `doc_id`s already in canonical order
//!      in < 0.1ms.
//!
//! 2. **Bottom-Up Pre-Normalized Stream + Sparse XML Anchor Table (`BUDNRM01`, `*-norm.bin`)**:
//!    - **CJK (`NRM_KIND_CJK`)**: Packs canonical `lem`-stream body text (matching `XML_PHRASE_GAP`
//!      exact skip rules), sparse line-aligned `(norm_off, xml_off, xml_line)` anchors, and compact
//!      `<note|rdg|sic|add|metamark>` local context windows into one contiguous `mmap` file.
//!      Confirms `totalFilesMatched` without opening XML files, then top-down seeks only the
//!      returned page slice (`offset..offset+max_results`) straight to the matching XML chunk.
//!    - **Indic/Research (`NRM_KIND_INDIC`)**: Packs 1-to-1 line-aligned ASCII-folded text plus
//!      sparse 64-line original-byte offsets into one contiguous `mmap` file. Finds exact matching
//!      lines via SIMD `memmem`, then `pread`s only the matched 64-line window from disk.
//!
//! 3. **Zero-Regex `IndicLooseLineMatcher`**:
//!    - Matches `indic_query_pattern(..., loose = true)` Latin patterns directly on single lines
//!      with O(1) compile time (~0.001ms vs ~8ms `grep_regex` NFA compilation).

use crate::fast_search::{
    cjk_query_bloom_keys, fold_latin_base, indic_query_bloom_keys, is_latin_or_ccc_combining,
    is_unicode_punct_gap, is_xml_lem_skip_tag, is_xml_sic_skip_tag, key_ascii_4gram,
    key_ascii_bigram, key_ascii_trigram, key_bigram, key_unigram, parse_char_class_token,
    recover_indic_pattern_chars, try_skip_gap_element,
};
use crate::text_utils::{cjk_canonical_char, is_query_punct_char, XML_PHRASE_GAP};
use memchr::memmem;
use memmap2::Mmap;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use unicode_normalization::UnicodeNormalization;

const INV_MAGIC: &[u8; 8] = b"BUDINV01";
const NRM_MAGIC: &[u8; 8] = b"BUDNRM01";

pub const INV_KIND_CJK: u8 = 1;
pub const INV_KIND_INDIC: u8 = 2;

pub const NRM_KIND_CJK: u8 = 1;
pub const NRM_KIND_INDIC: u8 = 2;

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

#[inline]
fn get_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    if *pos + 4 > data.len() {
        return None;
    }
    let v = u32::from_le_bytes(data[*pos..*pos + 4].try_into().ok()?);
    *pos += 4;
    Some(v)
}

#[inline]
fn get_str_slice<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let len = get_u32(data, pos)? as usize;
    if *pos + len > data.len() {
        return None;
    }
    let s = std::str::from_utf8(&data[*pos..*pos + len]).ok()?;
    *pos += len;
    Some(s)
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    if let Err(e) = std::fs::write(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)
}

#[inline]
fn put_varint(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[inline]
fn decode_varint(slice: &[u8], pos: &mut usize) -> Option<u32> {
    let mut val = 0u32;
    let mut shift = 0u32;
    while *pos < slice.len() {
        let b = slice[*pos];
        *pos += 1;
        val |= ((b & 0x7F) as u32) << shift;
        if b < 0x80 {
            return Some(val);
        }
        shift += 7;
        if shift >= 35 {
            return None;
        }
    }
    None
}

fn decode_postings(slice: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(slice.len());
    let mut pos = 0usize;
    let mut prev = 0u32;
    let mut first = true;
    while pos < slice.len() {
        let Some(delta) = decode_varint(slice, &mut pos) else {
            break;
        };
        let doc = if first {
            first = false;
            delta
        } else {
            prev + delta
        };
        out.push(doc);
        prev = doc;
    }
    out
}

/// Intersect sorted `cur` doc IDs in-place with a delta-varint posting slice.
fn intersect_postings_in_place(cur: &mut Vec<u32>, slice: &[u8]) {
    if cur.is_empty() {
        return;
    }
    let mut out_idx = 0usize;
    let mut ci = 0usize;
    let mut pos = 0usize;
    let mut prev = 0u32;
    let mut first = true;
    let cur_len = cur.len();

    while ci < cur_len && pos < slice.len() {
        let Some(delta) = decode_varint(slice, &mut pos) else {
            break;
        };
        let doc = if first {
            first = false;
            delta
        } else {
            prev + delta
        };
        prev = doc;
        while ci < cur_len && cur[ci] < doc {
            ci += 1;
        }
        if ci < cur_len && cur[ci] == doc {
            cur[out_idx] = doc;
            out_idx += 1;
            ci += 1;
        }
    }
    cur.truncate(out_idx);
}

#[inline]
pub fn photon_disabled() -> bool {
    std::env::var_os("BUDDHA_DISABLE_BLOOM").is_some()
        || std::env::var_os("BUDDHA_DISABLE_PHOTON").is_some()
}

// ============================================================================
// 1. Hierarchical Inverted Posting Index (`BUDINV01`, `*-inv.bin`)
// ============================================================================

fn extract_cjk_doc_keys(text: &str) -> Vec<u64> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut prev_all: Option<char> = None;
    let mut prev_lem: Option<char> = None;
    let mut prev_sic: Option<char> = None;
    let mut lem_skip_depth: u32 = 0;
    let mut sic_skip_depth: u32 = 0;
    let mut keys: HashSet<u64> = HashSet::with_capacity(1024);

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
                keys.insert(key_unigram(canon));
                if let Some(p) = prev_all {
                    keys.insert(key_bigram(p, canon));
                }
                prev_all = Some(canon);
                if lem_skip_depth == 0 {
                    if let Some(p) = prev_lem {
                        keys.insert(key_bigram(p, canon));
                    }
                    prev_lem = Some(canon);
                }
                if sic_skip_depth == 0 {
                    if let Some(p) = prev_sic {
                        keys.insert(key_bigram(p, canon));
                    }
                    prev_sic = Some(canon);
                }
            }
        }
        i = next_lt;
    }
    keys.into_iter().collect()
}

fn extract_indic_doc_keys(text: &str) -> Vec<u64> {
    let mut a0: Option<u8> = None;
    let mut a1: Option<u8> = None;
    let mut a2: Option<u8> = None;
    let mut prev_non_ascii: Option<char> = None;
    let mut keys: HashSet<u64> = HashSet::with_capacity(2048);

    for ch in text.chars() {
        if let Some(b) = fold_latin_base(ch) {
            if let Some(p2) = a2 {
                keys.insert(key_ascii_bigram(p2, b));
                if let Some(p1) = a1 {
                    keys.insert(key_ascii_trigram(p1, p2, b));
                    if let Some(p0) = a0 {
                        keys.insert(key_ascii_4gram(p0, p1, p2, b));
                    }
                }
            }
            a0 = a1;
            a1 = a2;
            a2 = Some(b);
            prev_non_ascii = None;
        } else if is_latin_or_ccc_combining(ch) {
            continue;
        } else if ch.is_ascii() {
            if !ch.is_ascii_alphanumeric() {
                a0 = None;
                a1 = None;
                a2 = None;
            }
            prev_non_ascii = None;
        } else {
            a0 = None;
            a1 = None;
            a2 = None;
            if !ch.is_whitespace() && !is_query_punct_char(ch) {
                let canon = cjk_canonical_char(ch);
                keys.insert(key_unigram(canon));
                if let Some(p) = prev_non_ascii {
                    keys.insert(key_bigram(p, canon));
                }
                prev_non_ascii = Some(canon);
            }
        }
    }
    keys.into_iter().collect()
}

fn decode_file_text(bytes: &[u8], decode_utf16: bool) -> String {
    if decode_utf16 && bytes.starts_with(&[0xFF, 0xFE]) {
        encoding_rs::UTF_16LE.decode(bytes).0.into_owned()
    } else if decode_utf16 && bytes.starts_with(&[0xFE, 0xFF]) {
        encoding_rs::UTF_16BE.decode(bytes).0.into_owned()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Build and write `*-inv.bin` (`BUDINV01`) for a canonically ordered list of corpus paths.
pub fn build_inverted_index(
    name: &str,
    root: &Path,
    ordered_paths: &[PathBuf],
    kind: u8,
    decode_utf16: bool,
) -> Option<PathBuf> {
    if ordered_paths.is_empty() {
        return None;
    }
    let cache = crate::path_resolver::cache_dir();
    let out_path = cache.join(format!("{name}-inv.bin"));
    let root_canon = std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .to_string();

    // Extract keys per doc in parallel
    let per_doc: Vec<(String, Vec<u64>)> = ordered_paths
        .par_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string();
            let keys = match std::fs::read(p) {
                Ok(bytes) => {
                    let content = decode_file_text(&bytes, decode_utf16);
                    if kind == INV_KIND_CJK {
                        extract_cjk_doc_keys(&content)
                    } else {
                        extract_indic_doc_keys(&content)
                    }
                }
                Err(_) => Vec::new(),
            };
            (rel, keys)
        })
        .collect();

    // Build posting lists (doc_id arrives in strict ascending order 0..N!)
    let mut map: HashMap<u64, Vec<u32>> = HashMap::with_capacity(65536);
    for (doc_id, (_, keys)) in per_doc.iter().enumerate() {
        let did = doc_id as u32;
        for &k in keys {
            map.entry(k).or_default().push(did);
        }
    }
    let mut sorted_keys: Vec<(u64, Vec<u32>)> = map.into_iter().collect();
    sorted_keys.par_sort_unstable_by_key(|(k, _)| *k);

    // Encode rel_paths blob
    let doc_count = per_doc.len();
    let mut rel_offsets: Vec<u32> = Vec::with_capacity(doc_count + 1);
    let mut rel_blob: Vec<u8> = Vec::with_capacity(doc_count * 40);
    for (rel, _) in &per_doc {
        rel_offsets.push(rel_blob.len() as u32);
        rel_blob.extend_from_slice(rel.as_bytes());
    }
    rel_offsets.push(rel_blob.len() as u32);

    // Encode postings blob (delta-varint)
    let key_count = sorted_keys.len();
    let mut post_offsets: Vec<u32> = Vec::with_capacity(key_count + 1);
    let mut post_blob: Vec<u8> = Vec::with_capacity(key_count * 16);
    for (_, docs) in &sorted_keys {
        post_offsets.push(post_blob.len() as u32);
        let mut prev = 0u32;
        for (idx, &d) in docs.iter().enumerate() {
            let delta = if idx == 0 { d } else { d - prev };
            put_varint(&mut post_blob, delta);
            prev = d;
        }
    }
    post_offsets.push(post_blob.len() as u32);

    let total_size = 8
        + 1
        + 4
        + root_canon.len()
        + 4
        + (doc_count + 1) * 4
        + 4
        + rel_blob.len()
        + 4
        + key_count * 8
        + (key_count + 1) * 4
        + 4
        + post_blob.len();
    let mut buf = Vec::with_capacity(total_size);
    buf.extend_from_slice(INV_MAGIC);
    buf.push(kind);
    put_str(&mut buf, &root_canon);
    put_u32(&mut buf, doc_count as u32);
    for off in rel_offsets {
        put_u32(&mut buf, off);
    }
    put_u32(&mut buf, rel_blob.len() as u32);
    buf.extend_from_slice(&rel_blob);
    put_u32(&mut buf, key_count as u32);
    for (k, _) in &sorted_keys {
        put_u64(&mut buf, *k);
    }
    for off in post_offsets {
        put_u32(&mut buf, off);
    }
    put_u32(&mut buf, post_blob.len() as u32);
    buf.extend_from_slice(&post_blob);

    write_atomic(&out_path, &buf).ok()?;
    if let Some(m) = INV_MMAP_CACHE.get() {
        m.lock().unwrap().remove(name);
    }
    Some(out_path)
}

pub struct LoadedInvIndex {
    mmap: Mmap,
    kind: u8,
    root_canon: String,
    doc_count: usize,
    rel_offsets_off: usize,
    rel_blob_off: usize,
    key_count: usize,
    keys_off: usize,
    post_offsets_off: usize,
    post_blob_off: usize,
}

impl LoadedInvIndex {
    #[inline]
    pub fn doc_count(&self) -> usize {
        self.doc_count
    }

    #[inline]
    pub fn rel_path(&self, doc_id: u32) -> Option<&str> {
        let i = doc_id as usize;
        if i >= self.doc_count {
            return None;
        }
        let d = &self.mmap;
        let p0 = self.rel_offsets_off + i * 4;
        let s = u32::from_le_bytes(d[p0..p0 + 4].try_into().ok()?) as usize;
        let e = u32::from_le_bytes(d[p0 + 4..p0 + 8].try_into().ok()?) as usize;
        std::str::from_utf8(&d[self.rel_blob_off + s..self.rel_blob_off + e]).ok()
    }

    #[inline]
    fn key_at(&self, idx: usize) -> u64 {
        let p = self.keys_off + idx * 8;
        u64::from_le_bytes(self.mmap[p..p + 8].try_into().unwrap())
    }

    #[inline]
    fn posting_slice(&self, key: u64) -> Option<&[u8]> {
        // Binary search on mmap u64 keys table (O(log K), zero allocations)
        let mut lo = 0usize;
        let mut hi = self.key_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let k = self.key_at(mid);
            match k.cmp(&key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let p = self.post_offsets_off + mid * 4;
                    let s = u32::from_le_bytes(self.mmap[p..p + 4].try_into().ok()?) as usize;
                    let e = u32::from_le_bytes(self.mmap[p + 4..p + 8].try_into().ok()?) as usize;
                    return Some(&self.mmap[self.post_blob_off + s..self.post_blob_off + e]);
                }
            }
        }
        None
    }

    fn intersect_keys(&self, keys: &[u64]) -> Vec<u32> {
        if keys.is_empty() {
            return Vec::new();
        }
        let mut slices: Vec<&[u8]> = Vec::with_capacity(keys.len());
        for &k in keys {
            match self.posting_slice(k) {
                Some(s) if !s.is_empty() => slices.push(s),
                _ => return Vec::new(),
            }
        }
        // Intersect rarest (shortest compressed posting list) first!
        slices.sort_unstable_by_key(|s| s.len());
        let mut acc = decode_postings(slices[0]);
        for s in &slices[1..] {
            intersect_postings_in_place(&mut acc, s);
            if acc.is_empty() {
                break;
            }
        }
        acc
    }

    /// Return sorted canonical candidate `doc_id`s matching `query`, or `None` if `query`
    /// is a general user regex that cannot be pruned by n-gram postings.
    pub fn query_doc_ids(&self, query: &str) -> Option<Vec<u32>> {
        match self.kind {
            INV_KIND_CJK => {
                let branches = cjk_query_bloom_keys(query)?;
                let mut merged: Vec<u32> = Vec::new();
                for (uni, bi) in branches {
                    // Use bigrams when available (much more selective), fall back to unigrams for 1-char queries.
                    let branch_docs = if !bi.is_empty() {
                        self.intersect_keys(&bi)
                    } else {
                        self.intersect_keys(&uni)
                    };
                    if merged.is_empty() {
                        merged = branch_docs;
                    } else if !branch_docs.is_empty() {
                        merged.extend(branch_docs);
                        merged.sort_unstable();
                        merged.dedup();
                    }
                }
                Some(merged)
            }
            INV_KIND_INDIC => {
                let (small_keys, quad_keys) = indic_query_bloom_keys(query)?;
                let mut all_keys = Vec::with_capacity(small_keys.len() + quad_keys.len());
                all_keys.extend(quad_keys);
                all_keys.extend(small_keys);
                Some(self.intersect_keys(&all_keys))
            }
            _ => None,
        }
    }
}

static INV_MMAP_CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<LoadedInvIndex>>>>> =
    OnceLock::new();

pub fn load_inverted_index(name: &str, root: &Path) -> Option<Arc<LoadedInvIndex>> {
    if photon_disabled() {
        return None;
    }
    let root_canon = std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .to_string();

    let cache = INV_MMAP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(entry) = cache.lock().unwrap().get(name).cloned() {
        return entry.filter(|idx| idx.root_canon == root_canon);
    }

    let path = crate::path_resolver::cache_dir().join(format!("{name}-inv.bin"));
    let loaded = (|| -> Option<Arc<LoadedInvIndex>> {
        let file = File::open(&path).ok()?;
        let mmap = unsafe { Mmap::map(&file).ok()? };
        let data: &[u8] = &mmap;
        if data.len() < 24 || &data[0..8] != INV_MAGIC {
            return None;
        }
        let kind = data[8];
        let mut pos = 9usize;
        let stored_root = get_str_slice(data, &mut pos)?.to_owned();
        let doc_count = get_u32(data, &mut pos)? as usize;
        let rel_offsets_off = pos;
        pos = pos.checked_add((doc_count + 1).checked_mul(4)?)?;
        let rel_blob_len = get_u32(data, &mut pos)? as usize;
        let rel_blob_off = pos;
        pos = pos.checked_add(rel_blob_len)?;
        let key_count = get_u32(data, &mut pos)? as usize;
        let keys_off = pos;
        pos = pos.checked_add(key_count.checked_mul(8)?)?;
        let post_offsets_off = pos;
        pos = pos.checked_add((key_count + 1).checked_mul(4)?)?;
        let post_blob_len = get_u32(data, &mut pos)? as usize;
        let post_blob_off = pos;
        if post_blob_off.checked_add(post_blob_len)? > data.len() {
            return None;
        }
        Some(Arc::new(LoadedInvIndex {
            mmap,
            kind,
            root_canon: stored_root,
            doc_count,
            rel_offsets_off,
            rel_blob_off,
            key_count,
            keys_off,
            post_offsets_off,
            post_blob_off,
        }))
    })();

    cache
        .lock()
        .unwrap()
        .insert(name.to_string(), loaded.clone());
    loaded.filter(|idx| idx.root_canon == root_canon)
}

/// Drop-in high-speed replacement for `filter_paths_with_bloom`: tries `BUDINV01` inverted
/// postings first (<0.1ms, zero Bloom false positives, canonical order), falling back to Bloom.
pub fn filter_paths_fast(corpus_name: &str, root: &Path, query: &str) -> Option<Vec<PathBuf>> {
    if photon_disabled() {
        return None;
    }
    if let Some(inv) = load_inverted_index(corpus_name, root) {
        if let Some(doc_ids) = inv.query_doc_ids(query) {
            let mut out = Vec::with_capacity(doc_ids.len());
            for did in doc_ids {
                if let Some(rel) = inv.rel_path(did) {
                    out.push(root.join(rel));
                }
            }
            return Some(out);
        }
    }
    crate::fast_search::filter_paths_with_bloom(corpus_name, root, query)
}

// ============================================================================
// 2. Bottom-Up Pre-Normalized Stream (`BUDNRM01`, `*-norm.bin`)
// ============================================================================

/// Packed per-document pre-normalized CJK data:
/// - `lem_bytes`: canonical UTF-8 stream matching `XML_PHRASE_GAP` exact skip rules
/// - `anchors`: line-aligned `(norm_off, xml_off, xml_line)` every >=256 bytes of `lem_bytes`
/// - `note_spans`: canonical UTF-8 windows (`16 chars before + note inner + 16 chars after`) separated by `\0`
struct BuiltCjkNormDoc {
    lem_bytes: Vec<u8>,
    anchors: Vec<(u32, u32, u32)>,
    note_spans: Vec<u8>,
}

fn push_canon_char(out: &mut Vec<u8>, ch: char) {
    let c = if ch.is_ascii_alphabetic() {
        ch.to_ascii_lowercase()
    } else {
        cjk_canonical_char(ch)
    };
    let mut b = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
}

fn build_cjk_norm_doc(bytes: &[u8]) -> BuiltCjkNormDoc {
    let mut lem_bytes: Vec<u8> = Vec::with_capacity(bytes.len() / 5);
    let mut anchors: Vec<(u32, u32, u32)> = Vec::new();
    let mut note_spans: Vec<u8> = Vec::new();
    // Ring buffer of last 16 canonical chars for context before a `<note|rdg|sic|add|metamark>`
    let mut recent: Vec<char> = Vec::with_capacity(32);

    let mut pos = 0usize;
    let mut cur_line = 1u32;
    let mut cur_line_start = 0u32;
    let mut last_anchor_norm = 0usize;
    let mut recorded_line_anchor = false;
    anchors.push((0, 0, 1));

    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'\n' {
            cur_line += 1;
            cur_line_start = (pos + 1) as u32;
            recorded_line_anchor = false;
            pos += 1;
            continue;
        }
        if b == b'<' {
            if let Some((after_open, after_close)) = try_skip_gap_element(bytes, pos) {
                // Capture inner text of `<note|rdg|sic|add|metamark>` into `note_spans` with ±16 chars context.
                // Record BOTH skipped-gap lookahead and raw-next lookahead so matches bridging `<note1><note2>`
                // as well as `<note1>` + main text are captured in `note_spans`.
                let close_lt = memchr::memchr(b'<', &bytes[after_open..after_close])
                    .map(|o| after_open + o)
                    .unwrap_or(after_open);
                let inner = &bytes[after_open..close_lt];
                if let Ok(inner_str) = std::str::from_utf8(inner) {
                    let mut has_inner_char = false;
                    let span_start = note_spans.len();
                    if !note_spans.is_empty() {
                        note_spans.push(0);
                    }
                    let ctx_start = recent.len().saturating_sub(16);
                    for &rc in &recent[ctx_start..] {
                        push_canon_char(&mut note_spans, rc);
                    }
                    let inner_canon_start = note_spans.len();
                    for ch in inner_str.chars() {
                        if ch.is_whitespace() || is_unicode_punct_gap(ch) {
                            continue;
                        }
                        has_inner_char = true;
                        push_canon_char(&mut note_spans, ch);
                    }
                    if has_inner_char {
                        // Lookahead 1: skipping subsequent gap elements (main text after `</note>`)
                        let mut la = after_close;
                        let mut taken = 0usize;
                        let mut saw_nested_gap = false;
                        while la < bytes.len() && taken < 16 {
                            let lb = bytes[la];
                            if lb == b'<' {
                                if let Some((_, ac)) = try_skip_gap_element(bytes, la) {
                                    saw_nested_gap = true;
                                    la = ac;
                                    continue;
                                }
                                let Some(gt) = memchr::memchr(b'>', &bytes[la + 1..]) else {
                                    break;
                                };
                                la = la + 1 + gt + 1;
                                continue;
                            }
                            if lb < 0x80 {
                                if lb.is_ascii_whitespace() || lb.is_ascii_punctuation() {
                                    la += 1;
                                    continue;
                                }
                                push_canon_char(&mut note_spans, lb as char);
                                taken += 1;
                                la += 1;
                                continue;
                            }
                            let rem = &bytes[la..bytes.len().min(la + 4)];
                            let s = match std::str::from_utf8(rem) {
                                Ok(s) => s,
                                Err(e) => {
                                    let v = e.valid_up_to();
                                    if v == 0 {
                                        break;
                                    }
                                    unsafe { std::str::from_utf8_unchecked(&rem[..v]) }
                                }
                            };
                            let Some(ch) = s.chars().next() else {
                                break;
                            };
                            if !ch.is_whitespace() && !is_unicode_punct_gap(ch) {
                                push_canon_char(&mut note_spans, ch);
                                taken += 1;
                            }
                            la += ch.len_utf8();
                        }
                        // Lookahead 2 (only when another `<note|rdg|...>` appeared within 16 chars):
                        // also capture entering that next gap element so `<rdg1><rdg2>` matches are seen.
                        if saw_nested_gap {
                            let inner_copy = note_spans[inner_canon_start..].to_vec();
                            let inner_len_only = inner_copy
                                .len()
                                .saturating_sub(note_spans.len() - inner_canon_start);
                            let _ = inner_len_only;
                            note_spans.push(0);
                            // Re-emit inner text (without lookahead 1) followed by unskipped lookahead
                            for ch in inner_str.chars() {
                                if !ch.is_whitespace() && !is_unicode_punct_gap(ch) {
                                    push_canon_char(&mut note_spans, ch);
                                }
                            }
                            let mut la2 = after_close;
                            let mut taken2 = 0usize;
                            while la2 < bytes.len() && taken2 < 16 {
                                let lb = bytes[la2];
                                if lb == b'<' {
                                    let Some(gt) = memchr::memchr(b'>', &bytes[la2 + 1..]) else {
                                        break;
                                    };
                                    la2 = la2 + 1 + gt + 1;
                                    continue;
                                }
                                if lb < 0x80 {
                                    if lb.is_ascii_whitespace() || lb.is_ascii_punctuation() {
                                        la2 += 1;
                                        continue;
                                    }
                                    push_canon_char(&mut note_spans, lb as char);
                                    taken2 += 1;
                                    la2 += 1;
                                    continue;
                                }
                                let rem = &bytes[la2..bytes.len().min(la2 + 4)];
                                let s = match std::str::from_utf8(rem) {
                                    Ok(s) => s,
                                    Err(e) => {
                                        let v = e.valid_up_to();
                                        if v == 0 {
                                            break;
                                        }
                                        unsafe { std::str::from_utf8_unchecked(&rem[..v]) }
                                    }
                                };
                                let Some(ch) = s.chars().next() else {
                                    break;
                                };
                                if !ch.is_whitespace() && !is_unicode_punct_gap(ch) {
                                    push_canon_char(&mut note_spans, ch);
                                    taken2 += 1;
                                }
                                la2 += ch.len_utf8();
                            }
                        }
                    } else {
                        note_spans.truncate(span_start);
                    }
                }
                // Count any newlines inside skipped `<note>...</note>`
                let skipped = &bytes[pos..after_close];
                if let Some(last_nl) = memchr::memrchr(b'\n', skipped) {
                    cur_line += memchr::memchr_iter(b'\n', skipped).count() as u32;
                    cur_line_start = (pos + last_nl + 1) as u32;
                    recorded_line_anchor = false;
                }
                pos = after_close;
                continue;
            }
            if let Some(gt) = memchr::memchr(b'>', &bytes[pos + 1..]) {
                let tag_end = pos + 1 + gt + 1;
                let tag_bytes = &bytes[pos..tag_end];
                if let Some(last_nl) = memchr::memrchr(b'\n', tag_bytes) {
                    cur_line += memchr::memchr_iter(b'\n', tag_bytes).count() as u32;
                    cur_line_start = (pos + last_nl + 1) as u32;
                    recorded_line_anchor = false;
                }
                pos = tag_end;
                continue;
            }
            break;
        }
        if b < 0x80 {
            if b.is_ascii_whitespace() || b.is_ascii_punctuation() {
                pos += 1;
                continue;
            }
            if !recorded_line_anchor && lem_bytes.len().saturating_sub(last_anchor_norm) >= 256 {
                anchors.push((lem_bytes.len() as u32, cur_line_start, cur_line));
                last_anchor_norm = lem_bytes.len();
                recorded_line_anchor = true;
            }
            let ch = (b as char).to_ascii_lowercase();
            lem_bytes.push(ch as u8);
            recent.push(ch);
            if recent.len() > 32 {
                recent.drain(..16);
            }
            pos += 1;
            continue;
        }
        let rem = &bytes[pos..bytes.len().min(pos + 4)];
        let s = match std::str::from_utf8(rem) {
            Ok(s) => s,
            Err(e) => {
                let v = e.valid_up_to();
                if v == 0 {
                    lem_bytes.push(0);
                    pos += 1;
                    continue;
                }
                unsafe { std::str::from_utf8_unchecked(&rem[..v]) }
            }
        };
        let Some(ch) = s.chars().next() else {
            pos += 1;
            continue;
        };
        if !ch.is_whitespace() && !is_unicode_punct_gap(ch) {
            if !recorded_line_anchor && lem_bytes.len().saturating_sub(last_anchor_norm) >= 256 {
                anchors.push((lem_bytes.len() as u32, cur_line_start, cur_line));
                last_anchor_norm = lem_bytes.len();
                recorded_line_anchor = true;
            }
            let canon = cjk_canonical_char(ch);
            push_canon_char(&mut lem_bytes, canon);
            recent.push(canon);
            if recent.len() > 32 {
                recent.drain(..16);
            }
        }
        pos += ch.len_utf8();
    }
    BuiltCjkNormDoc {
        lem_bytes,
        anchors,
        note_spans,
    }
}

/// Packed per-document pre-normalized Indic/Research data:
/// - `folded_bytes`: 1-to-1 line-aligned ASCII-folded (`z->s`, no combining marks) UTF-8 text
/// - `line_anchors`: original-file byte offset of lines `1, 65, 129, ...` (for O(1) `pread`)
/// - `file_size`: original file length in bytes
struct BuiltIndicNormDoc {
    folded_bytes: Vec<u8>,
    line_anchors: Vec<u32>,
    file_size: u64,
}

fn build_indic_norm_doc(bytes: &[u8]) -> BuiltIndicNormDoc {
    // Sentinel for files containing NUL bytes (ripgrep BinaryDetection::quit(0) edge case):
    // store empty folded_bytes + file_size = u64::MAX so search falls back to ripgrep cleanly.
    if memchr::memchr(b'\0', bytes).is_some() {
        return BuiltIndicNormDoc {
            folded_bytes: Vec::new(),
            line_anchors: Vec::new(),
            file_size: u64::MAX,
        };
    }
    let mut folded_bytes = Vec::with_capacity(bytes.len());
    let mut line_anchors = Vec::with_capacity((bytes.len() / 2048).max(1));
    let mut line_start = 0usize;
    let mut line_idx = 0usize;

    let fold_line = |line: &[u8], out: &mut Vec<u8>| {
        let mut i = 0usize;
        let len = line.len();
        while i < len {
            let b = line[i];
            if b < 0x80 {
                if b.is_ascii_alphabetic() {
                    let lo = b | 0x20;
                    out.push(if lo == b'z' { b's' } else { lo });
                } else {
                    out.push(b);
                }
                i += 1;
            } else {
                let rem = &line[i..len.min(i + 4)];
                let s = match std::str::from_utf8(rem) {
                    Ok(s) => s,
                    Err(e) => {
                        let v = e.valid_up_to();
                        if v == 0 {
                            out.push(b'?');
                            i += 1;
                            continue;
                        }
                        unsafe { std::str::from_utf8_unchecked(&rem[..v]) }
                    }
                };
                if let Some(ch) = s.chars().next() {
                    if let Some(fb) = fold_latin_base(ch) {
                        out.push(fb);
                    } else if is_latin_or_ccc_combining(ch) {
                        // Drop combining marks so folded stream matches loose queries directly
                    } else {
                        let mut tmp = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                    }
                    i += ch.len_utf8();
                } else {
                    i += 1;
                }
            }
        }
    };

    for nl in memchr::memchr_iter(b'\n', bytes) {
        if line_idx % 64 == 0 {
            line_anchors.push(line_start as u32);
        }
        let mut end = nl;
        if end > line_start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        fold_line(&bytes[line_start..end], &mut folded_bytes);
        folded_bytes.push(b'\n');
        line_start = nl + 1;
        line_idx += 1;
    }
    if line_start < bytes.len() {
        if line_idx % 64 == 0 {
            line_anchors.push(line_start as u32);
        }
        let mut end = bytes.len();
        if end > line_start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        fold_line(&bytes[line_start..end], &mut folded_bytes);
    }
    BuiltIndicNormDoc {
        folded_bytes,
        line_anchors,
        file_size: bytes.len() as u64,
    }
}

/// Build and write `*-norm.bin` (`BUDNRM01`) matching the exact `doc_id` order of `ordered_paths`.
pub fn build_norm_stream(
    name: &str,
    root: &Path,
    ordered_paths: &[PathBuf],
    kind: u8,
) -> Option<PathBuf> {
    build_norm_stream_opts(name, root, ordered_paths, kind, false)
}

/// Variant of [`build_norm_stream`] supporting UTF-16LE/BE source decoding (e.g., Tipitaka).
pub fn build_norm_stream_opts(
    name: &str,
    root: &Path,
    ordered_paths: &[PathBuf],
    kind: u8,
    decode_utf16: bool,
) -> Option<PathBuf> {
    if ordered_paths.is_empty() {
        return None;
    }
    let cache = crate::path_resolver::cache_dir();
    let out_path = cache.join(format!("{name}-norm.bin"));
    let root_canon = std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .to_string();

    let doc_count = ordered_paths.len();
    let mut header = Vec::with_capacity(64 + root_canon.len() + doc_count * 24);
    header.extend_from_slice(NRM_MAGIC);
    header.push(kind);
    put_str(&mut header, &root_canon);
    put_u32(&mut header, doc_count as u32);

    if kind == NRM_KIND_CJK {
        let docs: Vec<BuiltCjkNormDoc> = ordered_paths
            .par_iter()
            .map(|p| match std::fs::read(p) {
                Ok(b) => build_cjk_norm_doc(&b),
                Err(_) => BuiltCjkNormDoc {
                    lem_bytes: Vec::new(),
                    anchors: Vec::new(),
                    note_spans: Vec::new(),
                },
            })
            .collect();

        // Directory entry per doc (24 bytes):
        //   lem_off: u64, lem_len: u32, anchor_off: u64, anchor_count: u32, note_off: u64, note_len: u32
        //   (36 bytes per doc)
        let dir_size = doc_count * 36;
        let data_base = (header.len() + dir_size) as u64;
        let mut cursor = data_base;
        let mut dir_buf = Vec::with_capacity(dir_size);
        let mut payload_len = 0usize;
        for d in &docs {
            let lem_off = cursor;
            let lem_len = d.lem_bytes.len() as u32;
            cursor += lem_len as u64;
            let anchor_off = cursor;
            let anchor_count = d.anchors.len() as u32;
            cursor += (d.anchors.len() * 12) as u64;
            let note_off = cursor;
            let note_len = d.note_spans.len() as u32;
            cursor += note_len as u64;
            payload_len += lem_len as usize + d.anchors.len() * 12 + note_len as usize;

            put_u64(&mut dir_buf, lem_off);
            put_u32(&mut dir_buf, lem_len);
            put_u64(&mut dir_buf, anchor_off);
            put_u32(&mut dir_buf, anchor_count);
            put_u64(&mut dir_buf, note_off);
            put_u32(&mut dir_buf, note_len);
        }

        let mut buf = Vec::with_capacity(header.len() + dir_buf.len() + payload_len);
        buf.extend_from_slice(&header);
        buf.extend_from_slice(&dir_buf);
        for d in docs {
            buf.extend_from_slice(&d.lem_bytes);
            for (no, xo, xl) in d.anchors {
                put_u32(&mut buf, no);
                put_u32(&mut buf, xo);
                put_u32(&mut buf, xl);
            }
            buf.extend_from_slice(&d.note_spans);
        }
        write_atomic(&out_path, &buf).ok()?;
    } else {
        let docs: Vec<BuiltIndicNormDoc> = ordered_paths
            .par_iter()
            .map(|p| match std::fs::read(p) {
                Ok(b) => {
                    if decode_utf16 {
                        let decoded = decode_file_text(&b, true);
                        build_indic_norm_doc(decoded.as_bytes())
                    } else {
                        build_indic_norm_doc(&b)
                    }
                }
                Err(_) => BuiltIndicNormDoc {
                    folded_bytes: Vec::new(),
                    line_anchors: Vec::new(),
                    file_size: 0,
                },
            })
            .collect();

        // Directory entry per doc (32 bytes):
        //   folded_off: u64, folded_len: u32, anchor_off: u64, anchor_count: u32, file_size: u64
        let dir_size = doc_count * 32;
        let data_base = (header.len() + dir_size) as u64;
        let mut cursor = data_base;
        let mut dir_buf = Vec::with_capacity(dir_size);
        let mut payload_len = 0usize;
        for d in &docs {
            let folded_off = cursor;
            let folded_len = d.folded_bytes.len() as u32;
            cursor += folded_len as u64;
            let anchor_off = cursor;
            let anchor_count = d.line_anchors.len() as u32;
            cursor += (d.line_anchors.len() * 4) as u64;
            payload_len += folded_len as usize + d.line_anchors.len() * 4;

            put_u64(&mut dir_buf, folded_off);
            put_u32(&mut dir_buf, folded_len);
            put_u64(&mut dir_buf, anchor_off);
            put_u32(&mut dir_buf, anchor_count);
            put_u64(&mut dir_buf, d.file_size);
        }

        let mut buf = Vec::with_capacity(header.len() + dir_buf.len() + payload_len);
        buf.extend_from_slice(&header);
        buf.extend_from_slice(&dir_buf);
        for d in docs {
            buf.extend_from_slice(&d.folded_bytes);
            for off in d.line_anchors {
                put_u32(&mut buf, off);
            }
        }
        write_atomic(&out_path, &buf).ok()?;
    }

    if let Some(m) = NRM_MMAP_CACHE.get() {
        m.lock().unwrap().remove(name);
    }
    Some(out_path)
}

pub struct LoadedNormStream {
    mmap: Mmap,
    kind: u8,
    root_canon: String,
    doc_count: usize,
    dir_off: usize,
}

impl LoadedNormStream {
    #[inline]
    pub fn doc_count(&self) -> usize {
        self.doc_count
    }

    #[inline]
    pub fn cjk_doc_slices(&self, doc_id: u32) -> Option<(&[u8], &[u8], usize, usize)> {
        if self.kind != NRM_KIND_CJK {
            return None;
        }
        let i = doc_id as usize;
        if i >= self.doc_count {
            return None;
        }
        let d = &self.mmap;
        let p = self.dir_off + i * 36;
        let lem_off = u64::from_le_bytes(d[p..p + 8].try_into().ok()?) as usize;
        let lem_len = u32::from_le_bytes(d[p + 8..p + 12].try_into().ok()?) as usize;
        let anchor_off = u64::from_le_bytes(d[p + 12..p + 20].try_into().ok()?) as usize;
        let anchor_count = u32::from_le_bytes(d[p + 20..p + 24].try_into().ok()?) as usize;
        let note_off = u64::from_le_bytes(d[p + 24..p + 32].try_into().ok()?) as usize;
        let note_len = u32::from_le_bytes(d[p + 32..p + 36].try_into().ok()?) as usize;
        Some((
            &d[lem_off..lem_off + lem_len],
            &d[note_off..note_off + note_len],
            anchor_off,
            anchor_count,
        ))
    }

    /// Return the latest line-aligned `(xml_byte_off, xml_line_num)` strictly before or at `norm_hit_pos`,
    /// backed up by 1 anchor so multiline matches spanning an anchor boundary are never split.
    pub fn cjk_anchor_before(
        &self,
        anchor_off: usize,
        anchor_count: usize,
        norm_hit_pos: usize,
    ) -> (usize, usize) {
        if anchor_count == 0 {
            return (0, 1);
        }
        let d = &self.mmap;
        let read_anchor = |idx: usize| -> (usize, usize, usize) {
            let p = anchor_off + idx * 12;
            let no = u32::from_le_bytes(d[p..p + 4].try_into().unwrap()) as usize;
            let xo = u32::from_le_bytes(d[p + 4..p + 8].try_into().unwrap()) as usize;
            let xl = u32::from_le_bytes(d[p + 8..p + 12].try_into().unwrap()) as usize;
            (no, xo, xl)
        };
        let mut lo = 0usize;
        let mut hi = anchor_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (no, _, _) = read_anchor(mid);
            if no <= norm_hit_pos {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // Back up 2 slots (1 for upper_bound -> <=, 1 safety margin for multiline hits)
        let idx = lo.saturating_sub(2);
        let (_, xo, xl) = read_anchor(idx);
        (xo, xl.max(1))
    }

    #[inline]
    pub fn indic_doc_info(&self, doc_id: u32) -> Option<(&[u8], usize, usize, u64)> {
        if self.kind != NRM_KIND_INDIC {
            return None;
        }
        let i = doc_id as usize;
        if i >= self.doc_count {
            return None;
        }
        let d = &self.mmap;
        let p = self.dir_off + i * 32;
        let folded_off = u64::from_le_bytes(d[p..p + 8].try_into().ok()?) as usize;
        let folded_len = u32::from_le_bytes(d[p + 8..p + 12].try_into().ok()?) as usize;
        let anchor_off = u64::from_le_bytes(d[p + 12..p + 20].try_into().ok()?) as usize;
        let anchor_count = u32::from_le_bytes(d[p + 20..p + 24].try_into().ok()?) as usize;
        let file_size = u64::from_le_bytes(d[p + 24..p + 32].try_into().ok()?);
        Some((
            &d[folded_off..folded_off + folded_len],
            anchor_off,
            anchor_count,
            file_size,
        ))
    }

    /// Return `(orig_start_byte, orig_end_byte_opt, block_start_line_1based)` covering `target_line` (1-based).
    pub fn indic_line_window(
        &self,
        anchor_off: usize,
        anchor_count: usize,
        target_line: usize,
    ) -> (u64, Option<u64>, usize) {
        if anchor_count == 0 || target_line == 0 {
            return (0, None, 1);
        }
        let block = ((target_line - 1) / 64).min(anchor_count - 1);
        let d = &self.mmap;
        let p = anchor_off + block * 4;
        let start = u32::from_le_bytes(d[p..p + 4].try_into().unwrap()) as u64;
        let end = if block + 1 < anchor_count {
            let p2 = anchor_off + (block + 1) * 4;
            Some(u32::from_le_bytes(d[p2..p2 + 4].try_into().unwrap()) as u64)
        } else {
            None
        };
        (start, end, block * 64 + 1)
    }
}

static NRM_MMAP_CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<LoadedNormStream>>>>> =
    OnceLock::new();

pub fn load_norm_stream(name: &str, root: &Path) -> Option<Arc<LoadedNormStream>> {
    if photon_disabled() {
        return None;
    }
    let root_canon = std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .to_string();

    let cache = NRM_MMAP_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(entry) = cache.lock().unwrap().get(name).cloned() {
        return entry.filter(|n| n.root_canon == root_canon);
    }

    let path = crate::path_resolver::cache_dir().join(format!("{name}-norm.bin"));
    let loaded = (|| -> Option<Arc<LoadedNormStream>> {
        let file = File::open(&path).ok()?;
        let mmap = unsafe { Mmap::map(&file).ok()? };
        let data: &[u8] = &mmap;
        if data.len() < 20 || &data[0..8] != NRM_MAGIC {
            return None;
        }
        let kind = data[8];
        let mut pos = 9usize;
        let stored_root = get_str_slice(data, &mut pos)?.to_owned();
        let doc_count = get_u32(data, &mut pos)? as usize;
        let dir_off = pos;
        let entry_sz = if kind == NRM_KIND_CJK { 36 } else { 32 };
        if dir_off.checked_add(doc_count.checked_mul(entry_sz)?)? > data.len() {
            return None;
        }
        Some(Arc::new(LoadedNormStream {
            mmap,
            kind,
            root_canon: stored_root,
            doc_count,
            dir_off,
        }))
    })();

    cache
        .lock()
        .unwrap()
        .insert(name.to_string(), loaded.clone());
    loaded.filter(|n| n.root_canon == root_canon)
}

/// Extract canonical CJK phrase branch strings (each <= 16 chars) from an `XML_PHRASE_GAP` query.
pub fn canonical_cjk_phrase_branches(pattern: &str) -> Option<Vec<String>> {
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
        let mut s = String::new();
        let mut char_count = 0usize;
        for tok in alt.split(SENTINEL) {
            if tok.is_empty() {
                continue;
            }
            let variants = parse_char_class_token(tok)?;
            let first = std::str::from_utf8(variants.first()?).ok()?;
            let ch = first.chars().next()?;
            if ch.is_ascii() || ch.is_whitespace() || is_unicode_punct_gap(ch) {
                return None;
            }
            s.push(cjk_canonical_char(ch));
            char_count += 1;
        }
        if char_count == 0 || char_count > 16 {
            return None;
        }
        branches.push(s);
    }
    (!branches.is_empty()).then_some(branches)
}

/// Stateful 64-line block reader for sparse `pread` of original lines from an Indic/Research file.
pub struct OrigLineReader<'a> {
    file: File,
    norm: &'a LoadedNormStream,
    anchor_off: usize,
    anchor_count: usize,
    cached_block: Option<(usize, Vec<u8>)>,
}

impl<'a> OrigLineReader<'a> {
    pub fn open(
        path: &Path,
        norm: &'a LoadedNormStream,
        anchor_off: usize,
        anchor_count: usize,
    ) -> Option<Self> {
        let file = File::open(path).ok()?;
        Some(Self {
            file,
            norm,
            anchor_off,
            anchor_count,
            cached_block: None,
        })
    }

    pub fn read_line(&mut self, tline: usize) -> Option<&[u8]> {
        if tline == 0 {
            return None;
        }
        let block_idx = (tline - 1) / 64;
        let (start_off, end_off_opt, base_line) =
            self.norm
                .indic_line_window(self.anchor_off, self.anchor_count, tline);
        let need_read = self
            .cached_block
            .as_ref()
            .is_none_or(|(bi, _)| *bi != block_idx);
        if need_read {
            self.file.seek(SeekFrom::Start(start_off)).ok()?;
            let buf = if let Some(end_off) = end_off_opt {
                let len = end_off.saturating_sub(start_off) as usize;
                let mut v = vec![0u8; len];
                self.file.read_exact(&mut v).ok()?;
                v
            } else {
                let mut v = Vec::new();
                self.file.read_to_end(&mut v).ok()?;
                v
            };
            self.cached_block = Some((block_idx, buf));
        }
        let (_, buf) = self.cached_block.as_ref()?;
        let want_rel = tline.saturating_sub(base_line);
        let mut cur_rel = 0usize;
        let mut ls = 0usize;
        for nl in memchr::memchr_iter(b'\n', buf) {
            if cur_rel == want_rel {
                let mut le = nl;
                if le > ls && buf[le - 1] == b'\r' {
                    le -= 1;
                }
                return Some(&buf[ls..le]);
            }
            ls = nl + 1;
            cur_rel += 1;
        }
        if cur_rel == want_rel && ls <= buf.len() {
            let mut le = buf.len();
            if le > ls && buf[le - 1] == b'\r' {
                le -= 1;
            }
            return Some(&buf[ls..le]);
        }
        None
    }
}

/// Read specific 1-based line numbers from `path` using the 64-line sparse anchors in `norm`,
/// reading only the tiny 64-line block(s) via `seek` + `read` instead of reading a multi-MB file.
pub fn read_orig_lines_at(
    path: &Path,
    norm: &LoadedNormStream,
    anchor_off: usize,
    anchor_count: usize,
    target_lines: &[usize],
) -> Option<Vec<(usize, Vec<u8>)>> {
    if target_lines.is_empty() {
        return Some(Vec::new());
    }
    let mut reader = OrigLineReader::open(path, norm, anchor_off, anchor_count)?;
    let mut out = Vec::with_capacity(target_lines.len());
    for &tline in target_lines {
        if let Some(line_bytes) = reader.read_line(tline) {
            out.push((tline, line_bytes.to_vec()));
        }
    }
    Some(out)
}

/// Exact Latin base letter WITHOUT collapsing `z -> s`, matching `indic_query_pattern` character classes.
#[inline]
fn exact_latin_base(ch: char) -> Option<u8> {
    if ch.is_ascii_alphabetic() {
        return Some(ch.to_ascii_lowercase() as u8);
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
        return base;
    }
    None
}

// ============================================================================
// 3. Zero-Regex Indic Loose Line Matcher + Folded Needle Extractor
// ============================================================================

#[derive(Clone, Debug)]
enum LooseAtom {
    /// One Latin character whose exact ASCII base must match any of `exact_bases` (no `z->s` collapse),
    /// followed by zero or more combining marks (`\p{M}*`).
    LatinClass {
        exact_bases: Vec<u8>,
        folded_bases: Vec<u8>,
    },
    /// `\s*` (zero or more whitespace characters).
    WhitespaceStar,
}

/// Zero-regex matcher for Latin `indic_query_pattern(..., loose = true)` patterns.
/// Eliminates the ~8-10ms `grep_regex` NFA compilation cost on `--loose` queries while
/// producing exact UTF-8 byte spans `(start, end)` on original lines.
pub struct IndicLooseLineMatcher {
    atoms: Vec<LooseAtom>,
    /// Precompiled folded ASCII needle combinations for `memmem` on `*-norm.bin`.
    /// Empty when query has `\s*` or too many HK combinations (fallback to atom scan).
    finders: Vec<memmem::Finder<'static>>,
}

impl IndicLooseLineMatcher {
    pub fn from_query(query: &str) -> Option<Self> {
        let rest = query.strip_prefix("(?i)")?;
        if !rest.contains("\\p{M}*") {
            return None;
        }
        let bytes = rest.as_bytes();
        let mut i = 0usize;
        let mut atoms = Vec::new();
        while i < bytes.len() {
            if rest[i..].starts_with("\\s*") {
                atoms.push(LooseAtom::WhitespaceStar);
                i += 3;
            } else if bytes[i] == b'[' {
                let end = memchr::memchr(b']', &bytes[i + 1..])? + i + 1;
                if !rest[end + 1..].starts_with("\\p{M}*") {
                    return None;
                }
                let inside = &rest[i + 1..end];
                let mut exact_bases = Vec::new();
                let mut folded_bases = Vec::new();
                let mut chars = inside.chars();
                while let Some(c) = chars.next() {
                    let actual = if c == '\\' { chars.next()? } else { c };
                    let eb = exact_latin_base(actual)?;
                    if !exact_bases.contains(&eb) {
                        exact_bases.push(eb);
                    }
                    let fb = if eb == b'z' { b's' } else { eb };
                    if !folded_bases.contains(&fb) {
                        folded_bases.push(fb);
                    }
                }
                if exact_bases.is_empty() {
                    return None;
                }
                atoms.push(LooseAtom::LatinClass {
                    exact_bases,
                    folded_bases,
                });
                i = end + 1 + 6;
            } else {
                // Non-Latin loose char (e.g. Devanagari) or punctuation/digits: fall back to RegexMatcher
                return None;
            }
        }
        if atoms.is_empty() {
            return None;
        }

        // Build folded ASCII needles when there is no `\s*` and total branch combinations <= 8
        let mut folded_needles: Vec<Vec<u8>> = Vec::new();
        let has_ws = atoms.iter().any(|a| matches!(a, LooseAtom::WhitespaceStar));
        if !has_ws {
            let mut combos: Vec<Vec<u8>> = vec![Vec::with_capacity(atoms.len())];
            let mut ok = true;
            for atom in &atoms {
                if let LooseAtom::LatinClass { folded_bases, .. } = atom {
                    if combos.len() * folded_bases.len() > 8 {
                        ok = false;
                        break;
                    }
                    let mut next = Vec::with_capacity(combos.len() * folded_bases.len());
                    for prefix in &combos {
                        for &b in folded_bases {
                            let mut v = prefix.clone();
                            v.push(b);
                            next.push(v);
                        }
                    }
                    combos = next;
                }
            }
            if ok {
                folded_needles = combos;
            }
        }
        let finders = folded_needles
            .iter()
            .map(|n| memmem::Finder::new(n).into_owned())
            .collect();
        Some(Self { atoms, finders })
    }

    #[inline]
    pub fn has_direct_needles(&self) -> bool {
        !self.finders.is_empty()
    }

    /// Stream candidate 1-based line numbers in `folded_bytes` containing any folded needle,
    /// invoking `on_line(line_num) -> bool` (return `false` to stop early).
    pub fn for_each_folded_line(
        &self,
        folded_bytes: &[u8],
        mut on_line: impl FnMut(usize) -> bool,
    ) {
        if self.finders.is_empty() || folded_bytes.is_empty() {
            return;
        }
        let mut next_pos: Vec<Option<usize>> =
            self.finders.iter().map(|f| f.find(folded_bytes)).collect();
        let mut cursor = 0usize;
        let mut counted_until = 0usize;
        let mut cur_line = 1usize;

        while cursor < folded_bytes.len() {
            let mut best: Option<usize> = None;
            for (fi, f) in self.finders.iter().enumerate() {
                if let Some(p) = next_pos[fi] {
                    if p < cursor {
                        next_pos[fi] = f.find(&folded_bytes[cursor..]).map(|o| cursor + o);
                    }
                }
                if let Some(p) = next_pos[fi] {
                    if best.is_none_or(|b| p < b) {
                        best = Some(p);
                    }
                }
            }
            let Some(hit) = best else {
                break;
            };
            if hit > counted_until {
                cur_line += memchr::memchr_iter(b'\n', &folded_bytes[counted_until..hit]).count();
                counted_until = hit;
            }
            if !on_line(cur_line) {
                break;
            }
            cursor = memchr::memchr(b'\n', &folded_bytes[hit..])
                .map(|o| hit + o + 1)
                .unwrap_or(folded_bytes.len());
        }
    }

    /// Find up to `max_lines` distinct 1-based line numbers in `folded_bytes` containing any folded needle.
    pub fn find_folded_lines(&self, folded_bytes: &[u8], max_lines: usize) -> Vec<usize> {
        if max_lines == 0 {
            return Vec::new();
        }
        let mut lines = Vec::with_capacity(max_lines.min(16));
        self.for_each_folded_line(folded_bytes, |ln| {
            lines.push(ln);
            lines.len() < max_lines
        });
        lines
    }

    /// Find the first match `(start_byte, end_byte)` on an original UTF-8 line.
    pub fn find_in_line(&self, line: &str) -> Option<(usize, usize)> {
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let n = chars.len();
        let len_bytes = line.len();
        for start_ci in 0..n {
            if let Some(end_ci) = self.match_from(&chars, start_ci) {
                let start_byte = chars[start_ci].0;
                let end_byte = if end_ci < n {
                    chars[end_ci].0
                } else {
                    len_bytes
                };
                return Some((start_byte, end_byte));
            }
        }
        None
    }

    fn match_from(&self, chars: &[(usize, char)], mut ci: usize) -> Option<usize> {
        let n = chars.len();
        for atom in &self.atoms {
            match atom {
                LooseAtom::LatinClass { exact_bases, .. } => {
                    if ci >= n {
                        return None;
                    }
                    let b = exact_latin_base(chars[ci].1)?;
                    if !exact_bases.contains(&b) {
                        return None;
                    }
                    ci += 1;
                    while ci < n && is_latin_or_ccc_combining(chars[ci].1) {
                        ci += 1;
                    }
                }
                LooseAtom::WhitespaceStar => {
                    while ci < n && chars[ci].1.is_whitespace() {
                        ci += 1;
                    }
                }
            }
        }
        Some(ci)
    }
}

/// Stream 1-based line numbers in `folded_bytes` containing `finder`, calling `on_line(ln) -> bool`.
pub fn for_each_folded_needle_line(
    folded_bytes: &[u8],
    finder: &memmem::Finder<'_>,
    mut on_line: impl FnMut(usize) -> bool,
) {
    let mut cursor = 0usize;
    let mut counted_until = 0usize;
    let mut cur_line = 1usize;
    while cursor < folded_bytes.len() {
        let Some(rel) = finder.find(&folded_bytes[cursor..]) else {
            break;
        };
        let hit = cursor + rel;
        if hit > counted_until {
            cur_line += memchr::memchr_iter(b'\n', &folded_bytes[counted_until..hit]).count();
            counted_until = hit;
        }
        if !on_line(cur_line) {
            break;
        }
        cursor = memchr::memchr(b'\n', &folded_bytes[hit..])
            .map(|o| hit + o + 1)
            .unwrap_or(folded_bytes.len());
    }
}

/// Extract a direct ASCII folded needle for a strict (non-loose) ASCII query so `*-norm.bin`
/// can also accelerate strict queries like `research-search Hatha` or `Patanjali`.
pub fn strict_folded_needle(query: &str) -> Option<Vec<u8>> {
    let raw = if let Some(rest) = query.strip_prefix("(?i)") {
        if rest.contains("\\p{M}*") || rest.contains("\\s*") {
            return None;
        }
        recover_indic_pattern_chars(rest)?
    } else if crate::text_utils::looks_like_user_regex(query) || query.contains('|') {
        return None;
    } else {
        query.to_string()
    };
    if raw.len() < 3 {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    for ch in raw.chars() {
        if let Some(b) = fold_latin_base(ch) {
            out.push(b);
        } else if is_latin_or_ccc_combining(ch) {
            continue;
        } else if ch.is_ascii() {
            out.push(ch as u8);
        } else {
            return None;
        }
    }
    (out.len() >= 3).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_utils::{indic_query_pattern, phrase_regex_literal};

    #[test]
    fn inverted_index_and_cjk_norm_roundtrip_zero_false_negatives() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("T08n0235.xml");
        let f2 = dir.path().join("T08n0251.xml");
        let xml1 = "<TEI>\n<lb n=\"0749c22\"/>應<note>割註</note>無所\n<lb n=\"0749c23\"/>住而生其心。\n</TEI>\n";
        let xml2 = "<TEI>\n<lb n=\"0848c06\"/>觀自在菩薩行深般若波羅蜜多時。\n</TEI>\n";
        std::fs::write(&f1, xml1).unwrap();
        std::fs::write(&f2, xml2).unwrap();

        let paths = vec![f1.clone(), f2.clone()];
        let inv_path =
            build_inverted_index("test_cjk_inv", dir.path(), &paths, INV_KIND_CJK, false).unwrap();
        let nrm_path = build_norm_stream("test_cjk_inv", dir.path(), &paths, NRM_KIND_CJK).unwrap();

        let inv = load_inverted_index("test_cjk_inv", dir.path()).unwrap();
        let nrm = load_norm_stream("test_cjk_inv", dir.path()).unwrap();
        assert_eq!(inv.doc_count(), 2);
        assert_eq!(nrm.doc_count(), 2);

        let pat = phrase_regex_literal("応無所住而生其心", XML_PHRASE_GAP).unwrap();
        let docs = inv.query_doc_ids(&pat).unwrap();
        assert_eq!(docs, vec![0]);

        let (lem, notes, a_off, a_cnt) = nrm.cjk_doc_slices(0).unwrap();
        let branches = canonical_cjk_phrase_branches(&pat).unwrap();
        assert!(memmem::find(lem, branches[0].as_bytes()).is_some());
        assert!(memmem::find(notes, "割註".as_bytes()).is_some());
        assert_eq!(nrm.cjk_anchor_before(a_off, a_cnt, 0), (0, 1));

        // Note-only match must appear in inverted index and note_spans
        let note_pat = phrase_regex_literal("割註", XML_PHRASE_GAP).unwrap();
        assert_eq!(inv.query_doc_ids(&note_pat).unwrap(), vec![0]);

        let _ = std::fs::remove_file(inv_path);
        let _ = std::fs::remove_file(nrm_path);
    }

    #[test]
    fn indic_norm_and_loose_line_matcher_exact_spans() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("ys.xml");
        let xml =
            "<TEI>\n<l>atha yogānuśāsanam</l>\n<l>yogaś cittavṛttinirodhaḥ saṅghaḥ</l>\n</TEI>\n";
        std::fs::write(&f1, xml).unwrap();

        let paths = vec![f1.clone()];
        let inv_path =
            build_inverted_index("test_ind_inv", dir.path(), &paths, INV_KIND_INDIC, false)
                .unwrap();
        let nrm_path =
            build_norm_stream("test_ind_inv", dir.path(), &paths, NRM_KIND_INDIC).unwrap();

        let inv = load_inverted_index("test_ind_inv", dir.path()).unwrap();
        let nrm = load_norm_stream("test_ind_inv", dir.path()).unwrap();

        for (raw, expect_hl) in [
            ("cittavrttinirodha", "cittavṛttinirodha"),
            ("saGgha", "saṅgha"),
            ("yogaz", "yogaś"),
        ] {
            let pat = indic_query_pattern(raw, true);
            assert_eq!(inv.query_doc_ids(&pat).unwrap(), vec![0]);
            let matcher = IndicLooseLineMatcher::from_query(&pat).unwrap();
            let (folded, a_off, a_cnt, _) = nrm.indic_doc_info(0).unwrap();
            let lines = matcher.find_folded_lines(folded, 5);
            assert_eq!(lines, vec![3]);
            let orig = read_orig_lines_at(&f1, &nrm, a_off, a_cnt, &lines).unwrap();
            let line_str = std::str::from_utf8(&orig[0].1).unwrap();
            let (s, e) = matcher.find_in_line(line_str).unwrap();
            assert_eq!(&line_str[s..e], expect_hl);
        }

        let _ = std::fs::remove_file(inv_path);
        let _ = std::fs::remove_file(nrm_path);
    }
}
