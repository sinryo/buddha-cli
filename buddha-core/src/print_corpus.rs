//! 活字叢書コーパス（画像1枚＝TEI 1ファイル）の共通処理。
//!
//! 真言宗全書・続真言宗全書・弘法大師全集（増補三版）・定本弘法大師全集は、どれも
//! `<root>/kunten_tei_xml/volume_XX_page_YYY.xml` の形で置く。`YYY` は画像の通し番号で、
//! 印刷された頁番号ではない。印刷頁と書名は、画像で確かめて作った次の表だけから取る。
//!
//! - `<root>/catalog/works.tsv`  作品の目録（書名・著者・巻・始まりと終わりの画像番号）
//! - `<root>/catalog/pages.tsv`  画像番号ごとの印刷頁・作品・柱の巻次
//!
//! 本文から書名や頁を推定することはしない。表にない頁は「未確定」と示す。

use crate::{path_resolver, text_utils, IndexEntry};
use crate::{
    ShinzenBibliography, ShinzenWorkCatalog, ShinzenWorkEntry, ShinzenWorkRange,
    SHINZEN_WORK_CATALOG_INDEX_VERSION,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Debug, PartialEq, Eq)]
pub struct PrintCorpus {
    /// CLI / MCP の `source` 名。
    pub source: &'static str,
    /// CLI のサブコマンドの接頭辞（`<slug>-fetch` など）。
    pub slug: &'static str,
    /// 引用に出す叢書名。
    pub name: &'static str,
    /// メッセージに出す英字名（既定のフォルダー名と同じ）。
    pub label: &'static str,
    pub page_prefix: &'static str,
    pub work_prefix: &'static str,
    root_env: &'static str,
    /// 番号でない巻名（首巻・総目次など）。なければ「第NN巻」。
    volume_names: &'static [(&'static str, &'static str)],
}

pub static SHINZEN: PrintCorpus = PrintCorpus {
    source: "shinzen",
    slug: "shinzen",
    name: "真言宗全書",
    label: "SHINZEN",
    page_prefix: "SZ",
    work_prefix: "SZW",
    root_env: "BUDDHA_SHINZEN_DIR",
    volume_names: &[],
};

pub static SHOKU_SHINZEN: PrintCorpus = PrintCorpus {
    source: "shoku_shinzen",
    slug: "shoku-shinzen",
    name: "続真言宗全書",
    label: "SHOKU_SHINZEN",
    page_prefix: "SKZ",
    work_prefix: "SKZW",
    root_env: "BUDDHA_SHOKU_SHINZEN_DIR",
    volume_names: &[],
};

pub static KOBO_ZENSHU: PrintCorpus = PrintCorpus {
    source: "kobo_zenshu",
    slug: "kobo-zenshu",
    name: "弘法大師全集（増補三版）",
    label: "KOBO_ZENSHU",
    page_prefix: "KDZ",
    work_prefix: "KDZW",
    root_env: "BUDDHA_KOBO_ZENSHU_DIR",
    volume_names: &[
        ("00", "首巻"),
        ("01", "第一輯"),
        ("02", "第二輯"),
        ("03", "第三輯"),
        ("04", "第四輯"),
        ("05", "第五輯"),
        ("06", "第六輯"),
        ("07", "第七輯"),
        ("08", "総目次"),
    ],
};

pub static TEIHON_KOBO_ZENSHU: PrintCorpus = PrintCorpus {
    source: "teihon_kobo_zenshu",
    slug: "teihon-kobo-zenshu",
    name: "定本弘法大師全集",
    label: "TEIHON_KOBO_ZENSHU",
    page_prefix: "KDT",
    work_prefix: "KDTW",
    root_env: "BUDDHA_TEIHON_KOBO_ZENSHU_DIR",
    volume_names: &[
        ("00", "首巻"),
        ("01", "第一巻"),
        ("02", "第二巻"),
        ("03", "第三巻"),
        ("04", "第四巻"),
        ("05", "第五巻"),
        ("06", "第六巻"),
        ("07", "第七巻"),
        ("08", "第八巻"),
        ("09", "第九巻"),
        ("10", "第十巻"),
        ("11", "文鏡秘府論校勘考"),
        ("12", "総目次"),
    ],
};

/// 叢書の一覧。`source` で引くときは [`corpus`]、ID で引くときは [`corpus_for_id`]。
pub static PRINT_CORPORA: [&PrintCorpus; 4] =
    [&SHINZEN, &SHOKU_SHINZEN, &KOBO_ZENSHU, &TEIHON_KOBO_ZENSHU];

pub fn corpus(source: &str) -> Option<&'static PrintCorpus> {
    PRINT_CORPORA.iter().copied().find(|c| c.source == source)
}

pub fn is_print_source(source: &str) -> bool {
    corpus(source).is_some()
}

/// 頁 ID（`SZ27p0021`）か作品 ID（`SZW0090`）から叢書を決める。大文字小文字は問わない。
pub fn corpus_for_id(id: &str) -> Option<&'static PrintCorpus> {
    PRINT_CORPORA
        .iter()
        .copied()
        .find(|c| c.is_work_id(id) || c.parse_page_id(id).is_some())
}

/// `volume_27_page_021` → `("27", "021")`
pub fn parse_page_stem(stem: &str) -> Option<(String, String)> {
    let (volume, page) = stem.strip_prefix("volume_")?.split_once("_page_")?;
    (is_digits(volume) && is_digits(page)).then(|| (volume.to_string(), page.to_string()))
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// 画像1枚ぶんの確定情報。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageRecord {
    /// 印刷された頁番号。頁付けのない葉では `None`。
    pub printed: Option<String>,
    /// この画像に載る作品。行番号は、その作品が始まる `lb` の番号（頁頭からなら 0）。
    pub works: Vec<(usize, String)>,
    /// 柱に刷られた巻次。
    pub chapter: Option<String>,
}

type PageKey = (String, usize);

/// 目録と頁の対応表をまとめて読んだもの。
#[derive(Debug, Default)]
pub struct CorpusCatalog {
    pub works: Vec<ShinzenWorkEntry>,
    pages: HashMap<PageKey, PageRecord>,
    by_id: HashMap<String, usize>,
}

impl CorpusCatalog {
    pub fn page(&self, volume: &str, page: &str) -> Option<&PageRecord> {
        self.pages
            .get(&(pad_volume(volume), page.parse::<usize>().ok()?))
    }

    /// 作品 ID で引く。統合して廃した旧 ID も、引き継いだ作品へ解決する。
    pub fn work(&self, id: &str) -> Option<&ShinzenWorkEntry> {
        let i = *self.by_id.get(&id.trim().to_ascii_uppercase())?;
        self.works.get(i)
    }

    /// この画像の、指定した行（なければ頁頭）に載る作品。
    pub fn work_at(
        &self,
        volume: &str,
        page: &str,
        line: Option<usize>,
    ) -> Option<&ShinzenWorkEntry> {
        let works = &self.page(volume, page)?.works;
        let line = line.unwrap_or(0);
        let hit = works
            .iter()
            .rev()
            .find(|(start, _)| *start <= line)
            .or_else(|| works.first())?;
        self.work(&hit.1)
    }

    /// `ShinzenWorkCatalog` の形（目録検索と CLI/MCP の応答が使う）。
    pub fn as_work_catalog(&self, corpus: &PrintCorpus) -> ShinzenWorkCatalog {
        ShinzenWorkCatalog {
            index_version: SHINZEN_WORK_CATALOG_INDEX_VERSION.to_string(),
            source: format!("{} catalog/works.tsv", corpus.label),
            entries: self.works.clone(),
            warnings: if self.works.is_empty() {
                vec![format!(
                    "{} has no catalog/works.tsv; work titles and printed pages are unresolved",
                    corpus.label
                )]
            } else {
                Vec::new()
            },
        }
    }
}

fn pad_volume(volume: &str) -> String {
    format!("{:0>2}", volume.trim())
}

fn split_list(field: &str) -> Vec<String> {
    field
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 見出し行つき TSV を、列名で引ける行の列にする。`#` で始まる行は飛ばす。
fn tsv_rows(raw: &str) -> Vec<HashMap<&str, &str>> {
    let mut lines = raw
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let names: Vec<&str> = header.split('\t').collect();
    lines
        .map(|l| names.iter().copied().zip(l.split('\t')).collect())
        .collect()
}

fn field<'a>(row: &HashMap<&str, &'a str>, name: &str) -> &'a str {
    row.get(name).copied().unwrap_or("").trim()
}

fn opt(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn parse_pages(raw: &str) -> HashMap<PageKey, PageRecord> {
    tsv_rows(raw)
        .iter()
        .filter_map(|row| {
            let image = field(row, "image").parse::<usize>().ok()?;
            let works = split_list(field(row, "works"))
                .into_iter()
                .map(|w| match w.split_once('@') {
                    Some((id, line)) => (line.parse().unwrap_or(0), id.to_string()),
                    None => (0, w),
                })
                .collect();
            Some((
                (pad_volume(field(row, "volume")), image),
                PageRecord {
                    printed: opt(field(row, "printed")),
                    works,
                    chapter: opt(field(row, "chapter")),
                },
            ))
        })
        .collect()
}

impl PrintCorpus {
    pub fn root(&self) -> PathBuf {
        std::env::var_os(self.root_env)
            .map(PathBuf::from)
            .unwrap_or_else(|| path_resolver::buddha_home().join(self.label))
    }

    pub fn tei_root(&self) -> PathBuf {
        self.root().join("kunten_tei_xml")
    }

    /// 本文が1頁でも入っているか。
    pub fn available(&self) -> bool {
        std::fs::read_dir(self.tei_root()).is_ok_and(|entries| {
            entries.flatten().any(|e| {
                e.path()
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(parse_page_stem)
                    .is_some()
            })
        })
    }

    pub fn missing_message(&self) -> String {
        format!("{} library is unavailable", self.label)
    }

    /// 旧来の単独 tool 名（`shinzen_fetch` など）。
    pub fn tool(&self, verb: &str) -> String {
        format!("{}_{}", self.source, verb)
    }

    pub fn page_id(&self, volume: &str, page: &str) -> String {
        format!("{}{}p{:0>4}", self.page_prefix, volume, page)
    }

    /// `SZ27p0021` → `("27", 21)`。
    pub fn parse_page_id(&self, id: &str) -> Option<(String, usize)> {
        let upper = id.trim().to_ascii_uppercase();
        let (volume, page) = upper.strip_prefix(self.page_prefix)?.split_once('P')?;
        if !is_digits(volume) || !is_digits(page) {
            return None;
        }
        Some((pad_volume(volume), page.parse().ok()?))
    }

    /// `SZW0001`、または廃した `SZW-META-0120` の形か。
    pub fn is_work_id(&self, id: &str) -> bool {
        let upper = id.trim().to_ascii_uppercase();
        upper
            .strip_prefix(self.work_prefix)
            .is_some_and(|rest| is_digits(rest.strip_prefix("-META-").unwrap_or(rest)))
    }

    pub fn page_path(&self, id: &str) -> Option<PathBuf> {
        let (volume, page) = self.parse_page_id(id)?;
        let path = self
            .tei_root()
            .join(format!("volume_{volume}_page_{page:03}.xml"));
        path.is_file().then_some(path)
    }

    pub fn volume_name(&self, volume: &str) -> String {
        let volume = pad_volume(volume);
        self.volume_names
            .iter()
            .find(|(v, _)| *v == volume)
            .map(|(_, name)| name.to_string())
            .unwrap_or_else(|| format!("第{volume}巻"))
    }

    /// 出典の頁。印刷頁が確かでないときは画像番号だと分かる形にし、「NNN頁」とは書かない。
    pub fn page_citation(&self, volume: &str, page: &str, record: Option<&PageRecord>) -> String {
        format!(
            "{} {} {}",
            self.name,
            self.volume_name(volume),
            page_words(page, record)
        )
    }

    /// 検索結果の `section` に出す、巻と頁だけの短い表示。
    pub fn section(&self, volume: &str, page: &str, record: Option<&PageRecord>) -> String {
        format!("{} {}", self.volume_name(volume), page_words(page, record))
    }

    /// 既定の場所の目録。
    pub fn catalog(&self) -> Arc<CorpusCatalog> {
        self.catalog_at(&self.tei_root())
    }

    /// `tei_root` に対応する目録。表が書き換わっていれば読み直す（常駐 process も再起動が要らない）。
    pub fn catalog_at(&self, tei_root: &Path) -> Arc<CorpusCatalog> {
        type Stamp = [Option<(SystemTime, u64)>; 2];
        type Cache = Mutex<HashMap<PathBuf, (Stamp, Arc<CorpusCatalog>)>>;
        static CACHE: OnceLock<Cache> = OnceLock::new();

        let dir = tei_root.parent().unwrap_or(tei_root).join("catalog");
        let (works, pages) = (dir.join("works.tsv"), dir.join("pages.tsv"));
        let stamp = [&works, &pages].map(|p| {
            let m = std::fs::metadata(p).ok()?;
            Some((m.modified().ok()?, m.len()))
        });
        let cache = CACHE.get_or_init(Default::default);
        if let Some((s, c)) = cache.lock().unwrap().get(&dir) {
            if *s == stamp {
                return Arc::clone(c);
            }
        }
        let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        let catalog = Arc::new(self.parse_catalog(&read(&works), &read(&pages)));
        cache
            .lock()
            .unwrap()
            .insert(dir, (stamp, Arc::clone(&catalog)));
        catalog
    }

    pub(crate) fn parse_catalog(&self, works_tsv: &str, pages_tsv: &str) -> CorpusCatalog {
        let pages = parse_pages(pages_tsv);
        let mut works = Vec::new();
        let mut by_id = HashMap::new();
        for row in tsv_rows(works_tsv) {
            let id = field(&row, "id").to_string();
            let title = field(&row, "title").to_string();
            if id.is_empty() || title.is_empty() {
                continue;
            }
            by_id.insert(id.to_ascii_uppercase(), works.len());
            for old in split_list(field(&row, "old_ids")) {
                by_id.insert(old.to_ascii_uppercase(), works.len());
            }
            works.push(self.work_entry(id, title, &row, &pages));
        }
        CorpusCatalog {
            works,
            pages,
            by_id,
        }
    }

    fn work_entry(
        &self,
        id: String,
        title: String,
        row: &HashMap<&str, &str>,
        pages: &HashMap<PageKey, PageRecord>,
    ) -> ShinzenWorkEntry {
        let volume = pad_volume(field(row, "volume"));
        let end_volume = opt(field(row, "end_volume")).map_or(volume.clone(), |v| pad_volume(&v));
        let start = field(row, "start_image").parse::<usize>().ok();
        let end = field(row, "end_image").parse::<usize>().ok().or(start);
        let author = opt(field(row, "author"));
        let volume_name = self.volume_name(&volume);
        let range = match (start, end) {
            (Some(start), Some(end)) => {
                let (start_page, end_page) = (format!("{start:03}"), format!("{end:03}"));
                let first = pages.get(&(volume.clone(), start));
                let last = pages.get(&(end_volume.clone(), end));
                let citation = if (&volume, start) == (&end_volume, end) {
                    self.page_citation(&volume, &start_page, first)
                } else if volume != end_volume {
                    format!(
                        "{}–{}",
                        self.page_citation(&volume, &start_page, first),
                        self.section(&end_volume, &end_page, last)
                    )
                } else {
                    // 扉や白頁は頁付けがないので、範囲は頁付けのある最初と最後の葉で示す。
                    let printed = |mut images: Box<dyn Iterator<Item = usize>>| {
                        images.find_map(|i| {
                            pages
                                .get(&(volume.clone(), i))
                                .and_then(|r| r.printed.clone())
                        })
                    };
                    match (
                        printed(Box::new(start..=end)),
                        printed(Box::new((start..=end).rev())),
                    ) {
                        (Some(a), Some(b)) if a == b => {
                            format!("{} {volume_name} {a}頁", self.name)
                        }
                        (Some(a), Some(b)) => format!("{} {volume_name} {a}–{b}頁", self.name),
                        _ => format!(
                            "{} {volume_name} 画像{start_page}–{end_page}（頁未確定）",
                            self.name
                        ),
                    }
                };
                ShinzenWorkRange {
                    start_id: self.page_id(&volume, &start_page),
                    end_id: Some(self.page_id(&end_volume, &end_page)),
                    start_volume: volume,
                    start_page,
                    end_volume: Some(end_volume),
                    end_page: Some(end_page),
                    start_printed_page: first.and_then(|r| r.printed.clone()),
                    end_printed_page: last.and_then(|r| r.printed.clone()),
                    citation,
                }
            }
            _ => ShinzenWorkRange {
                citation: format!("{} {volume_name}（頁未確定）", self.name),
                start_volume: volume,
                start_page: String::new(),
                start_id: String::new(),
                end_volume: None,
                end_page: None,
                end_id: None,
                start_printed_page: None,
                end_printed_page: None,
            },
        };
        let summary = opt(field(row, "summary")).unwrap_or_else(|| match &author {
            Some(author) => format!("{author}『{title}』。{}。", range.citation),
            None => format!("『{title}』。{}。", range.citation),
        });
        ShinzenWorkEntry {
            confidence: opt(field(row, "confidence")).unwrap_or_else(|| {
                if range.start_id.is_empty() {
                    "metadata-only".into()
                } else {
                    "high".into()
                }
            }),
            id,
            title,
            aliases: split_list(field(row, "aliases")),
            author,
            summary,
            range,
            source: "catalog/works.tsv".to_string(),
            evidence: split_list(field(row, "evidence")),
            warnings: split_list(field(row, "warnings")),
        }
    }

    /// この頁の書誌。`line` を渡すと、頁の途中で作品が替わる場合にその行の作品を選ぶ。
    pub fn bibliography_at(
        &self,
        tei_root: &Path,
        volume: &str,
        page: &str,
        line: Option<usize>,
    ) -> ShinzenBibliography {
        let catalog = self.catalog_at(tei_root);
        let record = catalog.page(volume, page);
        let work = catalog.work_at(volume, page, line);
        let page_citation = self.page_citation(volume, page, record);
        ShinzenBibliography {
            volume: volume.to_string(),
            page: page.to_string(),
            image_number: page.parse().ok(),
            printed_page: record.and_then(|r| r.printed.clone()),
            chapter: record.and_then(|r| r.chapter.clone()),
            citation: self.citation(&page_citation, work),
            page_citation,
            confidence: work.map_or("page-only".to_string(), |w| w.confidence.clone()),
            work_id: work.map(|w| w.id.clone()),
            work_title: work.map(|w| w.title.clone()),
            author: work.and_then(|w| w.author.clone()),
            evidence: Vec::new(),
            warning: work.is_none().then(|| {
                "No confirmed work covers this page (title page, contents, blank leaf, or unresolved)"
                    .to_string()
            }),
        }
    }

    pub fn bibliography(&self, volume: &str, page: &str) -> ShinzenBibliography {
        self.bibliography_at(&self.tei_root(), volume, page, None)
    }

    /// 著者『書名』、叢書 巻 頁。書名が確かでない頁は「書名未確定」と示す。
    pub fn citation(&self, page_citation: &str, work: Option<&ShinzenWorkEntry>) -> String {
        match work {
            Some(w) => format!(
                "{}『{}』、{}",
                w.author.as_deref().unwrap_or(""),
                w.title,
                page_citation
            ),
            None => format!("書名未確定、{page_citation}"),
        }
    }

    /// 全頁の見出し。題名検索と `<slug>-index` が使う。
    pub fn page_entries_at(&self, tei_root: &Path) -> Vec<IndexEntry> {
        let catalog = self.catalog_at(tei_root);
        let Ok(dir) = std::fs::read_dir(tei_root) else {
            return Vec::new();
        };
        let base = std::fs::canonicalize(tei_root).unwrap_or_else(|_| tei_root.to_path_buf());
        let mut entries: Vec<IndexEntry> = dir
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let (volume, page) = parse_page_stem(name.to_str()?.strip_suffix(".xml")?)?;
                let record = catalog.page(&volume, &page);
                let mut meta = std::collections::BTreeMap::from([
                    ("volume".to_string(), volume.clone()),
                    ("page".to_string(), page.clone()),
                ]);
                if let Some(printed) = record.and_then(|r| r.printed.clone()) {
                    meta.insert("printedPage".to_string(), printed);
                }
                Some(IndexEntry {
                    id: self.page_id(&volume, &page),
                    title: self.citation(
                        &self.page_citation(&volume, &page, record),
                        catalog.work_at(&volume, &page, None),
                    ),
                    path: base.join(name).to_string_lossy().into_owned(),
                    meta: Some(meta),
                })
            })
            .collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries
    }

    /// 題名検索。作品の書名・別名・著者に当たればその作品を、続けて巻や頁の見出しに当たる頁を返す。
    pub fn title_search(&self, query: &str, limit: usize) -> Vec<(f32, IndexEntry)> {
        let tei_root = self.tei_root();
        let catalog = self.catalog_at(&tei_root);
        let needle = fold_title(query);
        if needle.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(f32, IndexEntry)> = catalog
            .works
            .iter()
            .filter_map(|w| {
                let score = title_score(w, &needle)?;
                let mut meta = std::collections::BTreeMap::from([
                    ("volume".to_string(), w.range.start_volume.clone()),
                    ("rangeCitation".to_string(), w.range.citation.clone()),
                ]);
                if !w.range.start_id.is_empty() {
                    meta.insert("startPageId".to_string(), w.range.start_id.clone());
                }
                Some((
                    score,
                    IndexEntry {
                        id: w.id.clone(),
                        title: self.citation(&w.range.citation, Some(w)),
                        path: self
                            .page_path(&w.range.start_id)
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        meta: Some(meta),
                    },
                ))
            })
            .collect();
        hits.sort_by(|a, b| b.0.total_cmp(&a.0));
        if hits.len() < limit {
            // 書名は作品の側で当て終えているので、頁は巻・頁の表示か ID だけで当てる。
            let page_needle = fold_page_label(query);
            hits.extend(
                self.page_entries_at(&tei_root)
                    .into_iter()
                    .filter(|e| {
                        e.id.eq_ignore_ascii_case(query.trim())
                            || e.title.rsplit_once('、').is_some_and(|(_, cite)| {
                                fold_page_label(cite).contains(&page_needle)
                            })
                    })
                    .map(|e| (0.6, e))
                    .take(limit - hits.len()),
            );
        }
        hits.truncate(limit);
        hits
    }
}

fn page_words(page: &str, record: Option<&PageRecord>) -> String {
    match record {
        Some(PageRecord {
            printed: Some(printed),
            ..
        }) => format!("{printed}頁"),
        Some(_) => format!("画像{page}（頁付けなし）"),
        None => format!("画像{page}（頁未確定）"),
    }
}

/// 書名を比べるための形。空白・約物を落とし、新旧・異体の字をそろえる。
pub fn fold_title(raw: &str) -> String {
    let compact: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    text_utils::fold_cjk_variants(&compact)
}

fn fold_page_label(raw: &str) -> String {
    fold_title(raw).replace('p', "")
}

/// 作品と検索語の近さ。当たらなければ `None`。`needle` は [`fold_title`] を通したもの。
pub fn title_score(work: &ShinzenWorkEntry, needle: &str) -> Option<f32> {
    let one = |name: &str| {
        let name = fold_title(name);
        if name == needle {
            Some(1.0)
        } else if name.contains(needle) {
            Some(0.7 + 0.25 * needle.chars().count() as f32 / name.chars().count() as f32)
        } else {
            None
        }
    };
    let title = std::iter::once(&work.title)
        .chain(&work.aliases)
        .filter_map(|t| one(t))
        .fold(None, |best: Option<f32>, s| {
            Some(best.map_or(s, |b| b.max(s)))
        });
    title.or_else(|| {
        work.author
            .as_deref()
            .is_some_and(|a| fold_title(a).contains(needle))
            .then_some(0.65)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKS: &str = "\
id\ttitle\tauthor\tvolume\tstart_image\tend_image\taliases\told_ids\tevidence
SZW0171\t水尾灌頂式\t玄靜\t27\t19\t25\t水尾灌頂私記\tSZW-META-0171\t27:021:柱
SZW0090\t三昧耶戒作法般若寺\t觀賢\t27\t25\t30\t\t\t
SZW0200\t未見の書\t\t27\t\t\t\t\t
";
    const PAGES: &str = "\
volume\timage\tprinted\tworks\tchapter
27\t18\t\t\t
27\t19\t\tSZW0171\t
27\t20\t18\tSZW0171\t
27\t21\t19\tSZW0171\t胎三戒行儀
27\t25\t23\tSZW0171|SZW0090@7\t
27\t30\t28\tSZW0090\t
";

    fn catalog() -> CorpusCatalog {
        SHINZEN.parse_catalog(WORKS, PAGES)
    }

    #[test]
    fn citation_uses_the_printed_page_not_the_image_number() {
        let c = catalog();
        let cite = |page: &str| {
            SHINZEN.citation(
                &SHINZEN.page_citation("27", page, c.page("27", page)),
                c.work_at("27", page, None),
            )
        };
        assert_eq!(cite("021"), "玄靜『水尾灌頂式』、真言宗全書 第27巻 19頁");
        assert_eq!(
            cite("019"),
            "玄靜『水尾灌頂式』、真言宗全書 第27巻 画像019（頁付けなし）"
        );
        assert_eq!(
            cite("018"),
            "書名未確定、真言宗全書 第27巻 画像018（頁付けなし）"
        );
        assert_eq!(
            cite("400"),
            "書名未確定、真言宗全書 第27巻 画像400（頁未確定）"
        );
    }

    #[test]
    fn a_page_shared_by_two_works_is_split_by_line() {
        let c = catalog();
        let id = |line| c.work_at("27", "025", line).unwrap().id.clone();
        assert_eq!(id(None), "SZW0171");
        assert_eq!(id(Some(6)), "SZW0171");
        assert_eq!(id(Some(7)), "SZW0090");
    }

    #[test]
    fn ranges_cite_printed_pages_and_keep_image_numbers() {
        let c = catalog();
        let w = c.work("szw0171").unwrap();
        assert_eq!(w.range.citation, "真言宗全書 第27巻 18–23頁");
        assert_eq!(
            (w.range.start_page.as_str(), w.range.start_id.as_str()),
            ("019", "SZ27p0019")
        );
        assert_eq!(w.range.end_printed_page.as_deref(), Some("23"));
        assert_eq!(c.work("SZW-META-0171").unwrap().id, "SZW0171");
        let unknown = c.work("SZW0200").unwrap();
        assert_eq!(unknown.range.citation, "真言宗全書 第27巻（頁未確定）");
        assert_eq!(unknown.confidence, "metadata-only");
    }

    #[test]
    fn ids_name_exactly_one_corpus() {
        for (id, source) in [
            ("SZ27p0021", "shinzen"),
            ("SZW-META-0120", "shinzen"),
            ("SKZ03p0044", "shoku_shinzen"),
            ("SKZW0001", "shoku_shinzen"),
            ("KDZ03p0060", "kobo_zenshu"),
            ("KDZW0001", "kobo_zenshu"),
            ("kdt02p0060", "teihon_kobo_zenshu"),
            ("KDTW0001", "teihon_kobo_zenshu"),
        ] {
            assert_eq!(corpus_for_id(id).map(|c| c.source), Some(source), "{id}");
        }
        for id in ["T0235", "SZ", "SZWx", "KDZ03", "DN1", ""] {
            assert!(corpus_for_id(id).is_none(), "{id}");
        }
    }

    #[test]
    fn volume_names_follow_the_printed_volumes() {
        let p = PageRecord {
            printed: Some("54".into()),
            ..Default::default()
        };
        assert_eq!(
            KOBO_ZENSHU.page_citation("01", "060", Some(&p)),
            "弘法大師全集（増補三版） 第一輯 54頁"
        );
        assert_eq!(
            TEIHON_KOBO_ZENSHU.page_citation("02", "060", Some(&p)),
            "定本弘法大師全集 第二巻 54頁"
        );
    }

    #[test]
    fn title_scores_fold_variants_and_rank_exact_matches_first() {
        let c = catalog();
        let w = c.work("SZW0171").unwrap();
        assert_eq!(title_score(w, &fold_title("水尾灌頂式")), Some(1.0));
        assert!(title_score(w, &fold_title("灌頂")).unwrap() < 1.0);
        assert_eq!(title_score(w, &fold_title("玄静")), Some(0.65));
        assert_eq!(title_score(w, &fold_title("秘鈔")), None);
    }
}
