//! 索引ファイル `<source>-concord.bin` の作成と読み取り。
//!
//! - `F`  : 畳んだ本文を全文献ぶん続けた UTF-8。句・正規表現・あいまい照合はここで行う。
//! - `SA` : `F` の字（ラテン文字は語頭）の位置を、そこから始まる文字列の順に並べた表
//!   （接尾辞配列）。どの長さの句も、二分探索で件数と全位置が分かる。
//! - `MK` : 句読点・文末・行頭の印（`fold::MARK_*`）。
//! - `D`  : 表示用の本文を zstd で小分けに圧縮したもの。`AN` の錨から1行ずつ読み、位置を対応させる。

use super::extract::{encode_line, Extracted, Line};
use super::fold::{Emitted, Folder, BREAK, SEGMENT};
use super::meta::Titles;
use crate::path_resolver::cache_dir;
use memmap2::Mmap;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const MAGIC: &[u8; 8] = b"BUDCON04";
const BLOCK: usize = 32 * 1024;
const ANCHOR: usize = 1536;
/// 接尾辞を並べるときに比べる長さの上限。これより長い句は、当たりを1件ずつ確かめる。
pub const SORT_DEPTH: usize = 240;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Main,
    Note,
    Variant,
    /// 短い割注を、前後の本文とつないだ行。
    Joined,
}

/// 索引に入れる一つの文献。
#[derive(Debug, Clone, Default)]
pub struct DocInput {
    pub id: String,
    pub rel_path: String,
    pub mtime: u64,
    pub size: u64,
    /// 直前の文献から句が続く（活字叢書の次の頁）。
    pub continues: bool,
    pub body: Extracted,
}

#[derive(Debug, Clone, Copy)]
struct Anchor {
    f: u32,
    d: u64,
    state: u8,
}

struct Encoded {
    f: Vec<u8>,
    marks: Vec<u8>,
    d: String,
    anchors: Vec<Anchor>,
}

fn set_mark(marks: &mut [u8], at: usize, len: usize, bits: u8) {
    for k in 0..len.min(3) {
        if bits & (1 << k) != 0 {
            marks[(at + k) / 8] |= 1 << ((at + k) % 8);
        }
    }
}

/// `D` の1行を `F` へ畳む。索引作成と表示の両方がこれを通る。
pub(super) fn fold_line(line: &str, folder: &mut Folder, mut emit: impl FnMut(FoldEvent, usize)) {
    let (label, text) = line.split_once('\t').unwrap_or(("", line));
    let text_at = line.len() - text.len();
    if label.starts_with(SEGMENT) {
        *folder = Folder::default();
        emit(FoldEvent::Break, 0);
    }
    let mut put = |e: Emitted, at: usize| {
        if e.space {
            emit(FoldEvent::Space, at);
        }
        emit(FoldEvent::Char(e.ch, e.marks), at);
    };
    for (i, c) in text.char_indices() {
        folder.push(c, &mut |e| put(e, text_at + i));
    }
    folder.newline(&mut |e| put(e, line.len()));
}

#[derive(Clone, Copy, Debug)]
pub(super) enum FoldEvent {
    Break,
    Space,
    Char(char, u8),
}

fn encode(lines: &[Line], first_breaks: bool) -> Encoded {
    let mut out = Encoded {
        f: Vec::new(),
        marks: Vec::new(),
        d: String::new(),
        anchors: Vec::new(),
    };
    let mut folder = Folder::default();
    let mut since = usize::MAX;
    let mut one = String::new();
    for (i, line) in lines.iter().enumerate() {
        one.clear();
        if i == 0 && first_breaks != line.segment {
            encode_line(
                &Line {
                    segment: first_breaks,
                    ..line.clone()
                },
                &mut one,
            );
        } else {
            encode_line(line, &mut one);
        }
        if since >= ANCHOR {
            out.anchors.push(Anchor {
                f: out.f.len() as u32,
                d: out.d.len() as u64,
                state: folder.pack(),
            });
            since = 0;
        }
        fold_line(one.trim_end_matches('\n'), &mut folder, |e, _| {
            let at = out.f.len();
            match e {
                FoldEvent::Break => out.f.push(BREAK),
                FoldEvent::Space => out.f.push(b' '),
                FoldEvent::Char(ch, bits) => {
                    let mut b = [0u8; 4];
                    let s = ch.encode_utf8(&mut b);
                    out.f.extend_from_slice(s.as_bytes());
                    out.marks.resize(out.f.len().div_ceil(8), 0);
                    set_mark(&mut out.marks, at, s.len(), bits);
                }
            }
        });
        since += one.len();
        out.d.push_str(&one);
    }
    out.marks.resize(out.f.len().div_ceil(8), 0);
    out
}

struct Section {
    off: u64,
    len: u64,
}

pub struct Builder {
    f: Vec<u8>,
    marks: Vec<u8>,
    anchors: Vec<Anchor>,
    ranges: Vec<(u32, u32)>,
    docs: Vec<[u32; 6]>,
    strings: Vec<u8>,
    d_pending: Vec<u8>,
    d_total: u64,
    blocks: Vec<(u64, u64)>,
    d_file: BufWriter<File>,
    d_path: PathBuf,
    d_written: u64,
    out: PathBuf,
    root: String,
    pending_extras: Vec<(u32, Kind, Encoded)>,
}

fn io_err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Builder {
    pub fn new(source: &str, root: &Path) -> Result<Self, String> {
        let dir = cache_dir();
        std::fs::create_dir_all(&dir).map_err(io_err)?;
        let d_path = dir.join(format!(".{source}-concord.{}.d.tmp", std::process::id()));
        Ok(Self {
            f: Vec::new(),
            marks: Vec::new(),
            anchors: Vec::new(),
            ranges: Vec::new(),
            docs: Vec::new(),
            strings: Vec::new(),
            d_pending: Vec::new(),
            d_total: 0,
            blocks: Vec::new(),
            d_file: BufWriter::new(File::create(&d_path).map_err(io_err)?),
            d_path,
            d_written: 0,
            out: index_path(source),
            root: root.to_string_lossy().into_owned(),
            pending_extras: Vec::new(),
        })
    }

    fn string(&mut self, s: &str) -> u32 {
        let at = self.strings.len() as u32;
        self.strings.extend_from_slice(s.as_bytes());
        self.strings.push(0);
        at
    }

    fn append(&mut self, doc: u32, kind: Kind, e: Encoded) -> Result<(), String> {
        if e.f.is_empty() {
            return Ok(());
        }
        let base = self.f.len();
        if base + e.f.len() >= u32::MAX as usize {
            return Err("corpus is too large for one index".into());
        }
        self.ranges.push((base as u32, doc << 2 | kind as u32));
        self.marks.resize((base + e.f.len()).div_ceil(8), 0);
        for (i, b) in e.marks.iter().enumerate() {
            if *b != 0 {
                let bit = base + i * 8;
                self.marks[bit / 8] |= b << (bit % 8);
                if bit % 8 != 0 {
                    if let Some(next) = self.marks.get_mut(bit / 8 + 1) {
                        *next |= b >> (8 - bit % 8);
                    }
                }
            }
        }
        self.f.extend_from_slice(&e.f);
        self.anchors.extend(e.anchors.iter().map(|a| Anchor {
            f: a.f + base as u32,
            d: a.d + self.d_total,
            state: a.state,
        }));
        self.d_total += e.d.len() as u64;
        self.d_pending.extend_from_slice(e.d.as_bytes());
        while self.d_pending.len() >= BLOCK * 64 {
            let rest = self.d_pending.split_off(BLOCK * 64);
            let full = std::mem::replace(&mut self.d_pending, rest);
            self.write_blocks(&full)?;
        }
        Ok(())
    }

    fn write_blocks(&mut self, data: &[u8]) -> Result<(), String> {
        let packed: Vec<Vec<u8>> = data
            .par_chunks(BLOCK)
            .map(|c| zstd::bulk::compress(c, 9).map_err(io_err))
            .collect::<Result<_, _>>()?;
        for p in packed {
            self.blocks.push((self.d_written, p.len() as u64));
            self.d_file.write_all(&p).map_err(io_err)?;
            self.d_written += p.len() as u64;
        }
        Ok(())
    }

    fn flush_extras(&mut self) -> Result<(), String> {
        for (doc, kind, e) in std::mem::take(&mut self.pending_extras) {
            self.append(doc, kind, e)?;
        }
        Ok(())
    }

    pub fn add(&mut self, batch: Vec<DocInput>) -> Result<(), String> {
        let encoded: Vec<(DocInput, Encoded, [Encoded; 3])> = batch
            .into_par_iter()
            .map(|mut d| {
                let body = std::mem::take(&mut d.body);
                let main = encode(&body.main, !d.continues);
                let notes = encode(&body.notes, true);
                let variants = encode(&body.variants, true);
                let joined = encode(&body.joined, true);
                d.body.title = body.title;
                d.body.author = body.author;
                (d, main, [notes, variants, joined])
            })
            .collect();
        for (d, main, extras) in encoded {
            if !d.continues {
                self.flush_extras()?;
            }
            let n = self.docs.len() as u32;
            let rec = [
                self.string(&d.id),
                self.string(&d.rel_path),
                self.string(&d.body.title),
                self.string(&d.body.author),
                d.mtime as u32,
                d.size.min(u32::MAX as u64) as u32,
            ];
            self.docs.push(rec);
            self.append(n, Kind::Main, main)?;
            for (kind, e) in [Kind::Note, Kind::Variant, Kind::Joined]
                .into_iter()
                .zip(extras)
            {
                self.pending_extras.push((n, kind, e));
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<BuildStats, String> {
        self.flush_extras()?;
        let tail = std::mem::take(&mut self.d_pending);
        self.write_blocks(&tail)?;
        self.d_file.flush().map_err(io_err)?;
        let tmp = self
            .out
            .with_extension(format!("{}.tmp", std::process::id()));
        let result = self.write(&tmp);
        let _ = std::fs::remove_file(&self.d_path);
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        let (positions, bytes) = result?;
        // 名前を付け替えた後に電源が落ちても、中身の欠けた索引が残らないようにする。
        File::open(&tmp)
            .and_then(|f| f.sync_all())
            .map_err(io_err)?;
        std::fs::rename(&tmp, &self.out).map_err(io_err)?;
        Ok(BuildStats {
            docs: self.docs.len(),
            text_bytes: self.f.len(),
            positions,
            file_bytes: bytes,
        })
    }

    fn write(&self, tmp: &Path) -> Result<(usize, u64), String> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(tmp).map_err(io_err)?);
        w.write_all(&[0u8; 256]).map_err(io_err)?;
        let mut at = 256u64;
        let mut sections: Vec<Section> = Vec::new();
        let words = |v: &[u32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        sections.push(put(&mut w, &mut at, self.root.as_bytes())?);
        sections.push(put(&mut w, &mut at, self.f.as_slice())?);
        sections.push(put(&mut w, &mut at, self.marks.as_slice())?);
        let mut positions = 0usize;
        sections.push(suffix_array(&self.f, &mut w, &mut at, &mut positions)?);
        let ranges: Vec<u32> = self.ranges.iter().flat_map(|r| [r.0, r.1]).collect();
        sections.push(put(&mut w, &mut at, words(&ranges).as_slice())?);
        let docs: Vec<u32> = self.docs.iter().flatten().copied().collect();
        sections.push(put(&mut w, &mut at, words(&docs).as_slice())?);
        sections.push(put(&mut w, &mut at, self.strings.as_slice())?);
        let anchors: Vec<u32> = self
            .anchors
            .iter()
            .flat_map(|a| {
                [
                    a.f,
                    a.d as u32,
                    (a.d >> 32) as u32 | u32::from(a.state) << 16,
                ]
            })
            .collect();
        sections.push(put(&mut w, &mut at, words(&anchors).as_slice())?);
        let blocks: Vec<u8> = self
            .blocks
            .iter()
            .flat_map(|b| [b.0.to_le_bytes(), b.1.to_le_bytes()].concat())
            .collect();
        sections.push(put(&mut w, &mut at, blocks.as_slice())?);
        let d = File::open(&self.d_path).map_err(io_err)?;
        if self.d_written > 0 {
            let d = unsafe { Mmap::map(&d).map_err(io_err)? };
            sections.push(put(&mut w, &mut at, &d[..])?);
        } else {
            sections.push(put(&mut w, &mut at, &[])?);
        }
        let mut head = Vec::with_capacity(256);
        head.extend_from_slice(MAGIC);
        head.extend_from_slice(&self.d_total.to_le_bytes());
        for s in &sections {
            head.extend_from_slice(&s.off.to_le_bytes());
            head.extend_from_slice(&s.len.to_le_bytes());
        }
        w.seek(SeekFrom::Start(0)).map_err(io_err)?;
        w.write_all(&head).map_err(io_err)?;
        w.flush().map_err(io_err)?;
        Ok((positions, at))
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildStats {
    pub docs: usize,
    pub text_bytes: usize,
    pub positions: usize,
    pub file_bytes: u64,
}

fn is_sample(f: &[u8], p: usize) -> bool {
    let b = f[p];
    if b >= 0x80 {
        return b >= 0xc0;
    }
    b.is_ascii_alphanumeric() && (p == 0 || !f[p - 1].is_ascii_alphanumeric())
}

fn suffix(f: &[u8], p: u32) -> &[u8] {
    let p = p as usize;
    &f[p..(p + SORT_DEPTH).min(f.len())]
}

fn key8(f: &[u8], p: u32) -> u64 {
    let mut k = [0u8; 8];
    let s = suffix(f, p);
    let n = s.len().min(8);
    k[..n].copy_from_slice(&s[..n]);
    u64::from_be_bytes(k)
}

/// 8バイト境界にそろえて一区画を書く。
fn put(w: &mut BufWriter<File>, at: &mut u64, data: &[u8]) -> Result<Section, String> {
    let pad = (8 - *at % 8) % 8;
    w.write_all(&[0u8; 8][..pad as usize]).map_err(io_err)?;
    let off = *at + pad;
    w.write_all(data).map_err(io_err)?;
    *at = off + data.len() as u64;
    Ok(Section {
        off,
        len: data.len() as u64,
    })
}

/// 接尾辞配列を作って書く。使う記憶域を抑えるため、綴りの範囲で分けて順に並べる。
fn suffix_array(
    f: &[u8],
    w: &mut BufWriter<File>,
    at: &mut u64,
    count: &mut usize,
) -> Result<Section, String> {
    const CHUNK: usize = 1 << 22;
    const PER_ROUND: usize = 32 << 20;
    let chunks = f.len().div_ceil(CHUNK);
    let range = |c: usize| c * CHUNK..((c + 1) * CHUNK).min(f.len());
    let total: usize = (0..chunks)
        .into_par_iter()
        .map(|c| range(c).filter(|p| is_sample(f, *p)).count())
        .sum();
    let rounds = total.div_ceil(PER_ROUND).max(1);
    let mut sampled: Vec<u64> = (0..f.len())
        .step_by((f.len() / 200_000).max(1))
        .filter(|p| is_sample(f, *p))
        .map(|p| key8(f, p as u32))
        .collect();
    sampled.sort_unstable();
    let mut bounds: Vec<u64> = (1..rounds)
        .filter_map(|r| sampled.get(r * sampled.len() / rounds).copied())
        .collect();
    bounds.dedup();
    let section = put(w, at, &[])?;
    let mut low = 0u64;
    for high in bounds.into_iter().map(Some).chain([None]) {
        let mut keyed: Vec<(u64, u32)> = (0..chunks)
            .into_par_iter()
            .flat_map_iter(|c| {
                range(c)
                    .filter(|p| is_sample(f, *p))
                    .map(|p| (key8(f, p as u32), p as u32))
                    .filter(|k| k.0 >= low && high.is_none_or(|h| k.0 < h))
            })
            .collect();
        keyed.par_sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    let (x, y) = (suffix(f, a.1), suffix(f, b.1));
                    x[x.len().min(8)..].cmp(&y[y.len().min(8)..])
                })
                .then(a.1.cmp(&b.1))
        });
        *count += keyed.len();
        for part in keyed.chunks(1 << 18) {
            let bytes: Vec<u8> = part.iter().flat_map(|k| k.1.to_le_bytes()).collect();
            w.write_all(&bytes).map_err(io_err)?;
            *at += bytes.len() as u64;
        }
        low = high.unwrap_or(low);
    }
    Ok(Section {
        off: section.off,
        len: *at - section.off,
    })
}

pub fn index_path(source: &str) -> PathBuf {
    cache_dir().join(format!("{source}-concord.bin"))
}

/// 開いた索引。
pub struct Index {
    pub source: String,
    pub root: PathBuf,
    map: Mmap,
    f: (usize, usize),
    mk: (usize, usize),
    sa: (usize, usize),
    rg: (usize, usize),
    dc: (usize, usize),
    st: (usize, usize),
    an: (usize, usize),
    bl: (usize, usize),
    d: (usize, usize),
    lengths: OnceLock<Vec<u32>>,
    titles: OnceLock<Titles>,
}

/// 索引の中の一つの文献。
#[derive(Clone, Copy)]
pub struct Doc<'a> {
    pub id: &'a str,
    pub rel_path: &'a str,
    pub title: &'a str,
    pub author: &'a str,
    pub mtime: u32,
    pub size: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub doc: u32,
    pub kind: Kind,
}

fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap())
}

type Stamp = (u64, u64);
type OpenIndexes = HashMap<PathBuf, (Stamp, Arc<Index>)>;

pub fn file_stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((t.as_nanos() as u64, m.len()))
}

impl Index {
    /// 索引を開く。作り直されていれば開き直す。
    pub fn open(source: &str, root: &Path) -> Option<Arc<Index>> {
        static OPEN: OnceLock<Mutex<OpenIndexes>> = OnceLock::new();
        if std::env::var("BUDDHA_DISABLE_CONCORD").is_ok_and(|v| v == "1") {
            return None;
        }
        let path = index_path(source);
        let stamp = file_stamp(&path)?;
        let cache = OPEN.get_or_init(Default::default);
        let hit = cache.lock().unwrap().get(&path).cloned();
        let index = match hit {
            Some((s, i)) if s == stamp => i,
            _ => {
                let i = Arc::new(Self::load(source, &path)?);
                cache.lock().unwrap().insert(path, (stamp, i.clone()));
                i
            }
        };
        (index.root == root).then_some(index)
    }

    fn load(source: &str, path: &Path) -> Option<Index> {
        let map = unsafe { Mmap::map(&File::open(path).ok()?).ok()? };
        if map.len() < 256 || &map[..8] != MAGIC {
            return None;
        }
        let u = |i: usize| u64::from_le_bytes(map[i..i + 8].try_into().unwrap()) as usize;
        let sec = |i: usize| {
            let (off, len) = (u(16 + i * 16), u(24 + i * 16));
            (off.checked_add(len)? <= map.len()).then_some((off, off + len))
        };
        let root = sec(0)?;
        let root = PathBuf::from(std::str::from_utf8(&map[root.0..root.1]).ok()?);
        let (f, mk, sa, rg, dc) = (sec(1)?, sec(2)?, sec(3)?, sec(4)?, sec(5)?);
        let (st, an, bl, d) = (sec(6)?, sec(7)?, sec(8)?, sec(9)?);
        // 途中で切れた索引や、区画の大きさが合わない索引は使わない。
        let size = |s: (usize, usize)| s.1 - s.0;
        let whole = [(sa, 4), (rg, 8), (dc, 24), (an, 12), (bl, 16)];
        if whole.iter().any(|(s, unit)| size(*s) % unit != 0)
            || size(mk) < size(f).div_ceil(8)
            || (size(f) > 0 && (size(rg) == 0 || size(dc) == 0))
            || (size(f) == 0 && size(sa) > 0)
            || u(8) > size(bl) / 16 * BLOCK
        {
            return None;
        }
        Some(Index {
            source: source.to_string(),
            root,
            map,
            f,
            mk,
            sa,
            rg,
            dc,
            st,
            an,
            bl,
            d,
            lengths: OnceLock::new(),
            titles: OnceLock::new(),
        })
    }

    pub fn text(&self) -> &[u8] {
        &self.map[self.f.0..self.f.1]
    }

    /// `p` を含む字の先頭の位置。
    pub fn char_start(&self, p: usize) -> usize {
        let f = self.text();
        let mut p = p.min(f.len());
        while p > 0 && p < f.len() && f[p] & 0xc0 == 0x80 {
            p -= 1;
        }
        p
    }

    /// `F` の一部を文字列として読む。境目は字の頭に合わせる。
    pub fn slice(&self, start: usize, end: usize) -> &str {
        let f = self.text();
        let (a, mut b) = (self.char_start(start), end.min(f.len()));
        while b < f.len() && f[b] & 0xc0 == 0x80 {
            b += 1;
        }
        std::str::from_utf8(&f[a..b.max(a)]).unwrap_or("")
    }

    pub fn marks_at(&self, p: usize) -> u8 {
        let mk = &self.map[self.mk.0..self.mk.1];
        let len = match self.text()[p] {
            0..=0x7f => 1,
            0x80..=0xdf => 2,
            _ => 3,
        };
        (0..len).fold(0, |acc, k| {
            let q = p + k;
            acc | (((mk[q / 8] >> (q % 8)) & 1) << k)
        })
    }

    /// `[start, end)` の途中に、句読点などの切れ目（`bits`）があるか。先頭の字の前は見ない。
    pub fn crosses(&self, start: usize, end: usize, bits: u8) -> bool {
        let f = self.text();
        (start + 1..end.min(f.len()))
            .filter(|p| f[*p] & 0xc0 != 0x80)
            .any(|p| self.marks_at(p) & bits != 0)
    }

    pub fn sa_len(&self) -> usize {
        (self.sa.1 - self.sa.0) / 4
    }

    pub fn sa(&self, i: usize) -> usize {
        // 表が壊れていても、本文の外は読まない。
        let p = le32(&self.map[self.sa.0..self.sa.1], i) as usize;
        p.min((self.f.1 - self.f.0).saturating_sub(1))
    }

    /// 接尾辞配列の中で、`q` より前（`upper` なら `q` で始まるものも含む）の個数。
    fn bound(&self, q: &[u8], from: usize, upper: bool) -> usize {
        let f = self.text();
        let (mut lo, mut hi) = (from, self.sa_len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let p = self.sa(mid);
            let s = &f[p..(p + q.len()).min(f.len())];
            if s < q || (upper && s == q) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// `q` で始まる接尾辞の範囲。
    pub fn range(&self, q: &str) -> (usize, usize) {
        let mut cut = q.len().min(SORT_DEPTH);
        while !q.is_char_boundary(cut) {
            cut -= 1;
        }
        let q = &q.as_bytes()[..cut];
        if q.is_empty() {
            return (0, 0);
        }
        let lo = self.bound(q, 0, false);
        (lo, self.bound(q, lo, true))
    }

    /// `q` の全位置（昇順）。
    pub fn positions(&self, q: &str) -> Vec<u32> {
        let (lo, hi) = self.range(q);
        let mut out: Vec<u32> = if hi - lo > 1 << 16 {
            (lo..hi)
                .into_par_iter()
                .map(|i| self.sa(i) as u32)
                .collect()
        } else {
            (lo..hi).map(|i| self.sa(i) as u32).collect()
        };
        if q.len() > SORT_DEPTH {
            let f = self.text();
            out.retain(|p| f[*p as usize..].starts_with(q.as_bytes()));
        }
        if out.len() > 1 << 16 {
            out.par_sort_unstable();
        } else {
            out.sort_unstable();
        }
        out
    }

    /// ラテン文字の語の途中も含めた全位置。`F` を端から読む。
    pub fn scan(&self, q: &str) -> Vec<u32> {
        let f = self.text();
        let finder = memchr::memmem::Finder::new(q.as_bytes());
        let chunk = 1 << 22;
        (0..f.len().div_ceil(chunk))
            .into_par_iter()
            .flat_map_iter(|c| {
                let from = c * chunk;
                let to = (from + chunk + q.len() - 1).min(f.len());
                finder
                    .find_iter(&f[from..to])
                    .map(move |i| (from + i) as u32)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// `q` の先頭から、本文にある最も長い一致の長さと、その範囲。
    pub fn longest(&self, q: &[u8]) -> usize {
        let f = self.text();
        let n = q.len().min(SORT_DEPTH);
        let at = self.bound(&q[..n], 0, false);
        let lcp = |i: usize| {
            let p = self.sa(i);
            f[p..]
                .iter()
                .zip(&q[..n])
                .take_while(|(a, b)| a == b)
                .count()
        };
        let mut best = 0;
        if at < self.sa_len() {
            best = best.max(lcp(at));
        }
        if at > 0 {
            best = best.max(lcp(at - 1));
        }
        while best > 0 && best < q.len() && q[best] & 0xc0 == 0x80 {
            best -= 1;
        }
        best
    }

    fn ranges(&self) -> &[u8] {
        &self.map[self.rg.0..self.rg.1]
    }

    pub fn range_count(&self) -> usize {
        (self.rg.1 - self.rg.0) / 8
    }

    pub fn span(&self, i: usize) -> Span {
        let r = self.ranges();
        let packed = le32(r, i * 2 + 1);
        let length = self.f.1 - self.f.0;
        let start = (le32(r, i * 2) as usize).min(length);
        let end = if i + 1 < self.range_count() {
            le32(r, i * 2 + 2) as usize
        } else {
            length
        };
        Span {
            start,
            end: end.clamp(start, length),
            doc: (packed >> 2).min(self.doc_count() as u32 - 1),
            kind: match packed & 3 {
                0 => Kind::Main,
                1 => Kind::Note,
                2 => Kind::Variant,
                _ => Kind::Joined,
            },
        }
    }

    pub fn span_index(&self, p: usize) -> usize {
        let r = self.ranges();
        let (mut lo, mut hi) = (0, self.range_count());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if le32(r, mid * 2) as usize <= p {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.saturating_sub(1)
    }

    pub fn doc_count(&self) -> usize {
        (self.dc.1 - self.dc.0) / 24
    }

    fn string(&self, off: u32) -> &str {
        let s = &self.map[(self.st.0 + off as usize).min(self.st.1)..self.st.1];
        let end = memchr::memchr(0, s).unwrap_or(s.len());
        std::str::from_utf8(&s[..end]).unwrap_or("")
    }

    pub fn doc(&self, i: u32) -> Doc<'_> {
        let d = &self.map[self.dc.0..self.dc.1];
        let w = |k: usize| le32(d, i as usize * 6 + k);
        Doc {
            id: self.string(w(0)),
            rel_path: self.string(w(1)),
            title: self.string(w(2)),
            author: self.string(w(3)),
            mtime: w(4),
            size: w(5),
        }
    }

    /// 一つの文献の、照合用の本文の長さ（バイト）。
    pub fn doc_text_len(&self, doc: u32) -> usize {
        self.lengths.get_or_init(|| {
            let mut v = vec![0u32; self.doc_count()];
            for i in 0..self.range_count() {
                let s = self.span(i);
                v[s.doc as usize] += (s.end - s.start) as u32;
            }
            v
        })[doc as usize] as usize
    }

    pub fn titles(&self) -> &Titles {
        self.titles.get_or_init(|| Titles::new(self))
    }

    /// 撰者・訳者。活字叢書の頁では、その頁が属する作品の著者。
    pub fn author(&self, i: u32) -> &str {
        if crate::print_corpus::corpus(&self.source).is_none() {
            return self.doc(i).author;
        }
        let work = self.titles().works.get(i as usize);
        work.map_or("", |w| w.author.as_str())
    }

    pub fn doc_path(&self, i: u32) -> PathBuf {
        self.root.join(self.doc(i).rel_path)
    }

    fn anchor(&self, i: usize) -> Anchor {
        let a = &self.map[self.an.0..self.an.1];
        let hi = le32(a, i * 3 + 2);
        Anchor {
            f: le32(a, i * 3),
            d: u64::from(le32(a, i * 3 + 1)) | u64::from(hi & 0xffff) << 32,
            state: (hi >> 16) as u8,
        }
    }

    fn anchor_before(&self, p: usize) -> usize {
        let a = &self.map[self.an.0..self.an.1];
        let (mut lo, mut hi) = (0, a.len() / 12);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if le32(a, mid * 3) as usize <= p {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.saturating_sub(1)
    }

    fn display_bytes(&self, from: u64, to: u64) -> Vec<u8> {
        let bl = &self.map[self.bl.0..self.bl.1];
        let count = bl.len() / 16;
        let (first, last) = (
            from as usize / BLOCK,
            (to as usize).div_ceil(BLOCK).min(count),
        );
        let mut out = Vec::new();
        for i in first..last {
            let u = |k: usize| {
                u64::from_le_bytes(bl[i * 16 + k..i * 16 + k + 8].try_into().unwrap()) as usize
            };
            let packed = self.map[self.d.0..self.d.1].get(u(0)..u(0).saturating_add(u(8)));
            let block = packed.and_then(|b| zstd::bulk::decompress(b, BLOCK).ok());
            // 読めない所は、別の行を代わりに見せず、空にする。
            let Some(b) = block else { return Vec::new() };
            out.extend_from_slice(&b);
        }
        let skip = from as usize - first * BLOCK;
        let len = to.saturating_sub(from) as usize;
        out.drain(..skip.min(out.len()));
        out.truncate(len);
        out
    }

    fn display_len(&self) -> u64 {
        u64::from_le_bytes(self.map[8..16].try_into().unwrap())
    }

    /// `F` の `[start, end)` を含む表示用の行。範囲は同じ区間（`Span`）の中に収める。
    pub fn lines(&self, start: usize, end: usize) -> Vec<ShownLine> {
        let i = self.anchor_before(start);
        let total = (self.an.1 - self.an.0) / 12;
        if total == 0 {
            return Vec::new();
        }
        let first = self.anchor(i);
        let mut j = i + 1;
        while j < total && (self.anchor(j).f as usize) < end {
            j += 1;
        }
        let to = if j < total {
            self.anchor(j).d
        } else {
            self.display_len()
        };
        let raw = self.display_bytes(first.d, to);
        let raw = String::from_utf8_lossy(&raw);
        let mut folder = Folder::unpack(first.state);
        let mut f = first.f as usize;
        let mut out = Vec::new();
        for line in raw.split_terminator('\n') {
            if f >= end {
                break;
            }
            let mut map: Vec<(u32, u32)> = Vec::new();
            let mut line_start = f;
            fold_line(line, &mut folder, |e, at| match e {
                FoldEvent::Break => {
                    f += 1;
                    line_start = f;
                }
                FoldEvent::Space => f += 1,
                FoldEvent::Char(c, _) => {
                    map.push((at as u32, f as u32));
                    f += c.len_utf8();
                }
            });
            if f > start || (map.is_empty() && !out.is_empty()) {
                let (label, text) = line.split_once('\t').unwrap_or(("", line));
                let text_at = (line.len() - text.len()) as u32;
                out.push(ShownLine {
                    label: label.trim_start_matches(SEGMENT).to_string(),
                    text: text.to_string(),
                    map: map.into_iter().map(|(a, b)| (a - text_at, b)).collect(),
                    start: line_start,
                    end: f,
                });
            }
        }
        out
    }
}

/// 表示用の1行。`map` は（行の中のバイト位置, `F` の位置）の対応。
#[derive(Debug, Clone)]
pub struct ShownLine {
    pub label: String,
    pub text: String,
    pub map: Vec<(u32, u32)>,
    pub start: usize,
    pub end: usize,
}
