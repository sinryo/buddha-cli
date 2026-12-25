//! 全コーパスを同じ作りで引く検索エンジン。
//!
//! 本文を一度畳んで（[`fold`]）接尾辞配列（[`index`]）にしておくので、句はどの長さでも
//! 二分探索だけで全件が分かる。改行・句読点・割注・送り仮名をまたぐ句、字体の違い、
//! 頁をまたぐ句も同じ引き方で当たる。

pub mod extract;
pub mod fold;
pub mod index;
pub mod meta;
pub mod passage;
pub mod pattern;
pub mod query;
pub mod report;

use crate::print_corpus;
use index::{file_stamp, BuildStats, Builder, DocInput, Index};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 索引に入れるファイル。並びがそのまま正典順になる。
fn source_files(source: &str, root: &Path) -> Vec<PathBuf> {
    let xml = |f: &(dyn Fn(&Path, &str) -> bool + Sync)| crate::collect_xml_paths(root, f);
    match source {
        "cbeta" => {
            let mut paths = crate::collect_cbeta_paths(root, |_, n| n.ends_with(".xml"));
            // 大正蔵を先頭に置く（`GrepOrder::Canon` と同じ）。
            paths.sort_by_cached_key(|p| {
                let s = p.to_string_lossy().into_owned();
                (!s.contains("/T/"), crate::stem_from(p), s)
            });
            paths
        }
        "tipitaka" => {
            xml(&|_, n| n.ends_with(".xml") && !n.contains("toc") && !n.contains("sitemap"))
        }
        "gretil" => xml(&|_, n| n.ends_with(".xml")),
        "sarit" => xml(&crate::is_sarit_xml),
        "muktabodha" => xml(&crate::is_muktabodha_file),
        "research" => crate::collect_research_paths(root),
        _ => xml(&|p, n| n.ends_with(".xml") && crate::parse_shinzen_volume_page(p).is_some()),
    }
}

pub(crate) fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let utf16 = |f: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| f([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    Some(match bytes.get(..2)? {
        [0xff, 0xfe] => utf16(u16::from_le_bytes),
        [0xfe, 0xff] => utf16(u16::from_be_bytes),
        _ => String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
    })
}

/// 一つのコーパスの索引を作り直す。コーパスが無ければ `None`。
pub fn build(source: &str) -> Option<Result<BuildStats, String>> {
    let root = crate::operations::root(source)?;
    root.is_dir().then(|| {
        // 先に始まった作り直しが終わるのを待つ。後から始めたほうが新しい本文を読む。
        let _lock = BuildLock::take(source, true).ok_or("could not lock the search index")?;
        build_at(source, &root)
    })
}

fn build_at(source: &str, root: &Path) -> Result<BuildStats, String> {
    let files = source_files(source, root);
    let print = print_corpus::corpus(source);
    let corrections = print
        .map(|c| crate::load_page_corrections(&c.root()))
        .unwrap_or_default();
    let catalog = if source == "research" {
        crate::load_research_catalog_titles(root)
    } else {
        Default::default()
    };
    let mut builder = Builder::new(source, root)?;
    let mut previous: Option<(String, usize)> = None;
    // 一度に抱える原文の量を抑えるため、少しずつ読んで渡す。
    for batch in files.chunks(if print.is_some() { 1024 } else { 128 }) {
        let mut docs: Vec<DocInput> = batch
            .par_iter()
            .filter_map(|p| {
                let raw = read_text(p)?;
                let stem = crate::stem_from(p);
                let (id, body) = if let Some(c) = print {
                    let (volume, page) = print_corpus::parse_page_stem(&stem)?;
                    let id = c.page_id(&volume, &page);
                    let body = extract::print_page(c, &id, &raw, &corrections);
                    (id, body)
                } else if source == "research" {
                    let mut body = text_or_tei(p, &raw, &stem);
                    let file = p.file_name().map(|n| n.to_string_lossy());
                    if let Some(t) = file.and_then(|n| catalog.get(n.as_ref())) {
                        body.title.clone_from(t);
                    }
                    let collection = crate::research_collection_for_path(root, p);
                    body.title = format!("[{collection}] {}", body.title);
                    (crate::research_id_for_path(root, p), body)
                } else if source == "cbeta" {
                    let body = extract::cbeta(&raw, &stem);
                    (stem, body)
                } else if source == "tipitaka" {
                    let body = extract::tipitaka(&raw, &stem);
                    (stem, body)
                } else {
                    let body = text_or_tei(p, &raw, &stem);
                    (stem, body)
                };
                let (mtime, size) = file_stamp(p)?;
                Some(DocInput {
                    id,
                    rel_path: p
                        .strip_prefix(root)
                        .unwrap_or(p)
                        .to_string_lossy()
                        .into_owned(),
                    mtime: mtime / 1_000_000_000,
                    size,
                    continues: false,
                    body,
                })
            })
            .collect();
        if print.is_some() {
            for d in &mut docs {
                let here = print.and_then(|c| c.parse_page_id(&d.id));
                d.continues = matches!((&previous, &here), (Some(a), Some(b)) if a.0 == b.0 && a.1 + 1 == b.1);
                previous = here;
            }
        }
        builder.add(docs)?;
    }
    builder.finish()
}

fn text_or_tei(path: &Path, raw: &str, stem: &str) -> extract::Extracted {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
    {
        extract::tei(raw, stem)
    } else {
        extract::plain(raw, stem)
    }
}

/// そのコーパスの索引を開く。索引が無い、置き場所が違うときは `None`。
pub fn open(source: &str) -> Option<Arc<Index>> {
    Index::open(source, &crate::operations::root(source)?)
}

static RESIDENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 動き続ける process（MCP・常駐）が、始めに一度呼ぶ。以後 `keep_fresh` が働く。
pub fn stay_resident() {
    RESIDENT.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn is_resident() -> bool {
    RESIDENT.load(std::sync::atomic::Ordering::Relaxed)
}

/// 動き続ける process のために、変わったコーパスの索引を裏で作り直す。
///
/// 活字叢書の校訂や論文の追加が、しばらくすれば検索に出るようにする。大きなコーパスは
/// 作り直しに記憶域を多く使うので、`index-rebuild` に任せる。
pub fn keep_fresh(source: &str) {
    if !is_resident() {
        return;
    }
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static CHECKED: OnceLock<Mutex<std::collections::HashMap<String, Instant>>> = OnceLock::new();
    const EVERY: Duration = Duration::from_secs(90);
    const LARGEST: usize = 500 << 20;
    {
        let mut checked = CHECKED.get_or_init(Default::default).lock().unwrap();
        if checked.get(source).is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        checked.insert(source.to_string(), Instant::now());
    }
    let source = source.to_string();
    std::thread::spawn(move || {
        // 読めない間に作り直すと、戻ったときに全部を読み直すことになる。
        if source == "research" && crate::article::research_offline() {
            return;
        }
        let small = open(&source).is_some_and(|i| i.text().len() < LARGEST);
        if small && is_stale(&source) == Some(true) {
            let (lock, root) = (
                BuildLock::take(&source, false),
                crate::operations::root(&source),
            );
            // 鍵を取るまでの間に、ほかの process が作り直していれば何もしない。
            if let (Some(_lock), Some(root), Some(true)) = (lock, root, is_stale(&source)) {
                let _ = build_at(&source, &root);
            }
        }
    });
}

/// 同じ索引を同時に作らないための鍵。持ち主の process が落ちれば、OS が外す。
struct BuildLock {
    _file: std::fs::File,
}

impl BuildLock {
    fn take(source: &str, wait: bool) -> Option<Self> {
        let path = index::index_path(source).with_extension("lock");
        std::fs::create_dir_all(path.parent()?).ok()?;
        let mut options = std::fs::OpenOptions::new();
        let file = options.write(true).create(true).truncate(false);
        let file = file.open(&path).ok()?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let how = libc::LOCK_EX | if wait { 0 } else { libc::LOCK_NB };
            while unsafe { libc::flock(file.as_raw_fd(), how) } != 0 {
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return None;
                }
            }
        }
        #[cfg(not(unix))]
        let _ = wait;
        Some(Self { _file: file })
    }
}

/// 活字叢書の校訂表が、索引を作った後に変わったか。頁のファイルとは別に変わる。
fn corrections_changed(source: &str) -> bool {
    let stamp = |p: &Path| file_stamp(p).map(|(t, _)| t);
    let table = print_corpus::corpus(source).map(|c| c.root().join(crate::CORRECTIONS_FILE));
    table
        .and_then(|t| stamp(&t))
        .is_some_and(|t| Some(t) > stamp(&index::index_path(source)))
}

/// 索引を作った後、その文献の本文が変わっていないか。
pub fn is_current(index: &Index, doc: u32) -> bool {
    let d = index.doc(doc);
    let (Some((time, size)), Some((built, _))) = (
        file_stamp(&index.doc_path(doc)),
        file_stamp(&index::index_path(&index.source)),
    ) else {
        return false;
    };
    ((time / 1_000_000_000) as u32, size as u32) == (d.mtime, d.size)
        && time <= built
        && !corrections_changed(&index.source)
}

/// 索引より新しいファイルがあるか、増減があるか。
pub fn is_stale(source: &str) -> Option<bool> {
    let root = crate::operations::root(source)?;
    let index = Index::open(source, &root)?;
    let files = source_files(source, &root);
    if files.len() != index.doc_count() {
        return Some(true);
    }
    if corrections_changed(source) {
        return Some(true);
    }
    let known: std::collections::HashMap<&str, (u32, u32)> = (0..index.doc_count() as u32)
        .map(|i| {
            let d = index.doc(i);
            (d.rel_path, (d.mtime, d.size))
        })
        .collect();
    Some(files.par_iter().any(|p| {
        let rel = p.strip_prefix(&root).unwrap_or(p).to_string_lossy();
        let now = file_stamp(p).map(|(t, s)| ((t / 1_000_000_000) as u32, s as u32));
        known.get(rel.as_ref()).copied() != now
    }))
}
