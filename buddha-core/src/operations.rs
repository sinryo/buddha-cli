//! Local cross-corpus operations shared by CLI and MCP. Never builds indexes or writes data.
use crate::{article::Article, path_resolver::*, print_corpus::is_print_source, text_utils::*, *};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub const LOCAL_SOURCES: &[&str] = &[
    "cbeta",
    "tipitaka",
    "gretil",
    "sarit",
    "muktabodha",
    "shinzen",
    "shoku_shinzen",
    "kobo_zenshu",
    "teihon_kobo_zenshu",
    "research",
];

pub fn root(source: &str) -> Option<PathBuf> {
    Some(match source {
        "cbeta" => cbeta_root(),
        "tipitaka" => tipitaka_root(),
        "gretil" => gretil_root(),
        "sarit" => sarit_root(),
        "muktabodha" => muktabodha_root(),
        "research" => research_root(),
        _ => print_corpus::corpus(source)?.tei_root(),
    })
}

pub fn local_path(source: &str, id: &str) -> Option<PathBuf> {
    match source {
        "cbeta" => resolve_cbeta_path_direct(id),
        "tipitaka" => resolve_tipitaka_path_direct(id),
        "gretil" => resolve_gretil_path_direct(id),
        "sarit" => resolve_sarit_path_direct(id),
        "muktabodha" => resolve_muktabodha_path_direct(id),
        "research" => resolve_research_path_direct(id),
        _ => print_corpus::corpus(source).and_then(|c| c.page_path(id)),
    }
    .filter(|p| p.is_file())
}

pub fn source_for_id(id: &str, source: Option<&str>) -> Result<String, String> {
    if let Some(s) = source {
        return Ok(s.to_string());
    }
    if let Some(s) = detect_source(id) {
        return Ok(s.to_string());
    }
    let found: Vec<_> = LOCAL_SOURCES
        .iter()
        .filter(|s| local_path(s, id).is_some())
        .collect();
    if found.len() == 1 {
        Ok(found[0].to_string())
    } else {
        Err("Source is unknown or ambiguous; specify source or resolve the title.".into())
    }
}

fn action(tool: &str, args: Value) -> Value {
    json!({"tool":tool,"args":args})
}

/// 一つのコーパスを引く。索引（`concord`）があればそれを使い、無ければファイルを順に読む。
///
/// 絞り込み（`scope`・`within`）と `relevance`・`date` の並びは、索引があるときだけ使える。
pub fn grep_page(
    source: &str,
    root: &Path,
    r: &concord::report::Request<'_>,
) -> Result<concord::report::Page, String> {
    if let Some(index) = concord::index::Index::open(source, root) {
        concord::keep_fresh(source);
        return concord::report::grep(&index, r);
    }
    if !r.scope.is_empty() || r.within.is_some() {
        return Err(format!(
            "`in` and `within` need the search index. Build it once: buddha index-rebuild --source {source}"
        ));
    }
    let max_matches = r.max_matches;
    if source == "cbeta" {
        let pattern =
            phrase_regex_literal(r.query, XML_PHRASE_GAP).unwrap_or_else(|| r.query.into());
        let order = r
            .sort
            .and_then(|s| s.parse::<GrepOrder>().ok())
            .unwrap_or(GrepOrder::Canon);
        let (results, total) =
            cbeta_grep_ordered_page(root, &pattern, r.offset, r.max_results, max_matches, order);
        return Ok(concord::report::Page {
            results,
            total,
            detail: None,
        });
    }
    let hits = if let Some(c) = print_corpus::corpus(source) {
        print_corpus_grep(c, root, r.query, usize::MAX, max_matches)
    } else {
        let pattern = indic_query_pattern(r.query, r.loose);
        match source {
            "tipitaka" => tipitaka_grep(root, &pattern, usize::MAX, max_matches),
            "gretil" => gretil_grep(root, &pattern, usize::MAX, max_matches),
            "sarit" => sarit_grep(root, &pattern, usize::MAX, max_matches),
            "muktabodha" => muktabodha_grep(root, &pattern, usize::MAX, max_matches),
            "research" => research_grep(root, &pattern, r.collection, usize::MAX, max_matches),
            _ => return Err(format!("Unknown local source: {source}")),
        }
    };
    let (results, total) = paginate_grep_results(hits, r.offset, r.max_results);
    Ok(concord::report::Page {
        results,
        total,
        detail: None,
    })
}

/// 検索結果の1件に、その箇所を読む `fetch` の引数を付ける。
fn with_fetch(source: &str, hit: &GrepResult) -> Value {
    let mut v = serde_json::to_value(hit).unwrap_or_default();
    let mut args = json!({"source":source,"id":hit.file_id,"contextBefore":2,"contextAfter":5});
    let main = hit
        .matches
        .iter()
        .find(|m| m.section.as_deref() != Some("apparatus"));
    if let Some(m) = main.or(hit.matches.first()) {
        if let Some(lb) = m.page_line() {
            args["lb"] = json!(lb);
        } else if let Some(n) = m.line_number {
            args["lineNumber"] = json!(n);
        }
    }
    v["nextAction"] = action("fetch", args);
    v
}

/// 指定どおりの当たりが無いときに見せる、いちばん近い箇所。
pub fn closest(source: &str, root: &Path, r: &concord::report::Request<'_>) -> Option<Value> {
    closest_group(source, root, r).map(|(_, group)| group)
}

fn closest_group(
    source: &str,
    root: &Path,
    r: &concord::report::Request<'_>,
) -> Option<(f32, Value)> {
    let index = concord::index::Index::open(source, root)?;
    let found = concord::report::closest(&index, r)?;
    let score = match found.match_mode {
        "similar" => found.similarity.first().map_or(0.0, |s| *s as f32),
        "near" => 0.9,
        _ => 0.5,
    };
    let results: Vec<Value> = found
        .results
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let mut v = with_fetch(source, h);
            if let Some(s) = found.similarity.get(i) {
                v["similarity"] = json!(s);
            }
            v
        })
        .collect();
    let mut group = json!({
        "source": source,
        "matchMode": found.match_mode,
        "totalFiles": found.total_files,
        "results": results,
    });
    if !found.attested.is_empty() {
        group["attested"] = json!(found.attested);
    }
    Some((score, group))
}

/// 横断検索の指定。
#[derive(Debug, Clone, Default)]
pub struct SearchRequest {
    pub query: String,
    /// `None` は文字の種類で選ぶ。`all` は全部、`cbeta,shinzen` のように並べてもよい。
    pub source: Option<String>,
    pub max_results: usize,
    pub offset: usize,
    pub loose: bool,
    pub max_matches: usize,
    pub sort: Option<String>,
    pub within: Option<usize>,
    pub scope: Vec<String>,
}

impl SearchRequest {
    fn page(&self, offset: usize, max_results: usize) -> concord::report::Request<'_> {
        concord::report::Request {
            query: &self.query,
            loose: self.loose,
            sort: self.sort.as_deref(),
            offset,
            max_results,
            max_matches: self.max_matches,
            within: self.within,
            scope: &self.scope,
            collection: None,
        }
    }
}

/// 引く叢書を決める。指定がなければ、検索語の文字で選ぶ。
fn select_sources(query: &str, source: Option<&str>) -> Result<Vec<&'static str>, String> {
    let named: Vec<String> = source
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase().replace('-', "_"))
        .filter(|s| !s.is_empty() && s != "local")
        .collect();
    if named.iter().any(|s| s == "all") {
        return Ok(LOCAL_SOURCES.to_vec());
    }
    if !named.is_empty() {
        return named
            .iter()
            .map(|n| {
                LOCAL_SOURCES
                    .iter()
                    .copied()
                    .find(|s| s == n)
                    .ok_or_else(|| {
                        format!(
                            "Unknown local source: {n}. Valid: {}.",
                            LOCAL_SOURCES.join(", ")
                        )
                    })
            })
            .collect();
    }
    let han = query.chars().any(|c| {
        matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x3134f)
    });
    let latin = query.chars().any(|c| {
        matches!(c as u32, 0x0041..=0x024f | 0x0900..=0x097f | 0x1e00..=0x1eff) && c.is_alphabetic()
    });
    // 研究資料のうち日本語の論文は J-STAGE にある。
    let papers = han && crate::article::jstage_available();
    Ok(LOCAL_SOURCES
        .iter()
        .copied()
        .filter(|s| {
            (!han && !latin)
                || (han && is_cjk_source(s))
                || (papers && *s == "research")
                || (latin && !is_cjk_source(s))
        })
        .collect())
}

pub fn search_all(
    query: &str,
    explicit_all: bool,
    max_results: usize,
    offset: usize,
    loose: bool,
    max_matches: usize,
) -> Value {
    search(&SearchRequest {
        query: query.to_string(),
        source: explicit_all.then(|| "all".to_string()),
        max_results,
        offset,
        loose,
        max_matches,
        ..SearchRequest::default()
    })
    .unwrap_or_else(|e| json!({"query":query,"corpora":[],"skipped":[],"status":"error","error":e}))
}

const NOT_INSTALLED: &str = "Local corpus is not installed";
const NO_PAPERS: &str = "J-STAGE papers are not installed";

/// 手元の叢書をまとめて引く。
///
/// 当たりのある叢書は必ず1件は出し、残りの枠を順に分ける。どこにも当たりが無ければ、
/// 語の近い所や字句の似た所を `closest` に入れて返す。
pub fn search(q: &SearchRequest) -> Result<Value, String> {
    let selected = select_sources(&q.query, q.source.as_deref())?;
    let explicit = q.source.as_deref().is_some_and(|s| !s.trim().is_empty());
    type Group = (
        &'static str,
        Result<Result<concord::report::Page, String>, &'static str>,
    );
    let groups: Vec<Group> = selected
        .par_iter()
        .map(|source| {
            let path = root(source).unwrap_or_default();
            if !path.is_dir() {
                return (*source, Err(NOT_INSTALLED));
            }
            if *source == "research" && crate::article::jstage_missing(None, &q.scope) {
                return (*source, Err(NO_PAPERS));
            }
            (
                *source,
                Ok(grep_page(source, &path, &q.page(q.offset, q.max_results))),
            )
        })
        .collect();
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    let mut skip = |source: &str, reason: &str| {
        skipped.push(json!({"source":source,"status":"skipped","reason":reason}));
    };
    for (source, page) in groups {
        match page {
            Ok(page) => found.push((source, page?)),
            Err(reason) => skip(source, reason),
        }
    }
    let by_script = matches!(
        q.source.as_deref().map(str::trim),
        None | Some("" | "local")
    );
    if by_script && !selected.contains(&"research") {
        skip("research", NO_PAPERS);
    }
    let shares = share_out(
        &found
            .iter()
            .map(|(_, p)| p.results.len())
            .collect::<Vec<_>>(),
        q.max_results,
    );
    let mut corpora = Vec::new();
    for ((source, page), take) in found.iter().zip(shares) {
        let results: Vec<Value> = page
            .results
            .iter()
            .take(take)
            .map(|h| with_fetch(source, h))
            .collect();
        let mut group =
            json!({"source":source,"status":"ok","totalFilesMatched":page.total,"results":results});
        if let Some(d) = &page.detail {
            let detail = serde_json::to_value(d).unwrap_or_default();
            if let (Some(g), Some(d)) = (group.as_object_mut(), detail.as_object()) {
                g.extend(d.clone());
            }
        }
        if q.offset + take < page.total {
            let mut args = json!({"source":source,"query":q.query,"loose":q.loose,"offset":q.offset + take,"maxResults":q.max_results.clamp(1, 20),"maxMatchesPerFile":q.max_matches});
            if let Some(sort) = &q.sort {
                args["sort"] = json!(sort);
            }
            if let Some(within) = q.within {
                args["within"] = json!(within);
            }
            if !q.scope.is_empty() {
                args["in"] = json!(q.scope);
            }
            group["nextAction"] = action("search", args);
        }
        corpora.push(group);
    }
    let mut out = json!({"query":q.query,"corpora":corpora,"skipped":skipped});
    if q.offset == 0 && found.iter().all(|(_, p)| p.total == 0) {
        let mut near: Vec<(f32, Value)> = selected
            .par_iter()
            .filter_map(|s| closest_group(s, &root(s)?, &q.page(0, q.max_results.clamp(1, 5))))
            .collect();
        near.sort_by(|a, b| b.0.total_cmp(&a.0));
        if !near.is_empty() {
            out["closest"] = json!(near.into_iter().map(|n| n.1).collect::<Vec<_>>());
        }
    }
    // 叢書を名指しした検索には、ほかの叢書の案内を付けない。
    if !explicit || q.source.as_deref() == Some("all") || q.source.as_deref() == Some("local") {
        out["nextActions"] = json!([
            action("search", json!({"source":"sat","query":q.query})),
            action("search", json!({"source":"jozen","query":q.query})),
            action("tibetan_search", json!({"query":q.query}))
        ]);
        out["note"] = json!("Online corpora are searched separately (SAT / Jozen / Tibetan):");
    }
    Ok(out)
}

/// 文章の出典と類句を、手元の叢書から探す。
///
/// 部分だけを引いている文献も拾い、検索文のどこに当たるかを `queryPart` に示す。
pub fn trace(
    text: &str,
    source: Option<&str>,
    scope: &[String],
    max_results: usize,
    by_date: bool,
) -> Result<Value, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("invalid argument: text is empty".into());
    }
    let wanted = concord::meta::Scope::parse(scope);
    let selected = select_sources(text, source)?;
    let mut missing: Vec<&str> = Vec::new();
    let mut opened = Vec::new();
    for s in &selected {
        let papers_gone = *s == "research" && crate::article::jstage_missing(None, scope);
        let Some(path) = root(s).filter(|p| p.is_dir() && !papers_gone) else {
            continue;
        };
        match concord::index::Index::open(s, &path) {
            Some(i) => opened.push(i),
            None => missing.push(s),
        }
    }
    if opened.is_empty() && missing.is_empty() {
        let what = match selected[..] {
            ["research"] if crate::article::jstage_missing(None, scope) => "J-STAGE".into(),
            _ => selected.join(", "),
        };
        return Err(format!("{what} data unavailable; not installed"));
    }
    if opened.is_empty() {
        return Err("trace needs the search index. Build it once: buddha index-rebuild".into());
    }
    struct Found {
        passage: concord::passage::Passage,
        source: usize,
        year: i32,
    }
    let mut found: Vec<Found> = opened
        .par_iter()
        .enumerate()
        .flat_map_iter(|(source, index)| {
            let wanted = wanted.clone().installed(&index.source);
            let passages = concord::passage::trace(index, text, &wanted, 5000);
            passages.into_iter().map(move |passage| Found {
                year: concord::meta::year(index.author(passage.doc)).unwrap_or(i32::MAX),
                source,
                passage,
            })
        })
        .collect();
    // 一致の度合いは5%刻みで見る。同じくらいなら、古いもの、叢書の順。
    let step = |f: &Found| -(f.passage.similarity * 20.0).round() as i32;
    let age = |f: &Found| (f.year, f.source, f.passage.start);
    found.sort_by_key(|f| {
        let (year, source, start) = age(f);
        if by_date {
            (year, step(f), source, start)
        } else {
            (step(f), year, source, start)
        }
    });
    let row = |f: &Found| {
        let index = &opened[f.source];
        let context = concord::report::context_for(index, text);
        let row = concord::report::passage_row(index, &f.passage, context);
        let mut v = with_fetch(&index.source, &row);
        v["source"] = json!(index.source);
        v["similarity"] = json!(concord::report::round(f.passage.similarity));
        v["queryPart"] = json!(concord::passage::original_part(text, f.passage.covers));
        if let Some((name, _)) = concord::meta::era(index.author(f.passage.doc)) {
            v["era"] = json!(name);
        }
        v
    };
    // 引用した側に埋もれないよう、字句の近い最も古い箇所は、一覧から漏れても別に示す。
    let near = found.iter().enumerate();
    let near = near.filter(|(_, f)| f.year != i32::MAX && f.passage.similarity >= 0.85);
    let oldest = near
        .min_by_key(|(_, f)| age(f))
        .filter(|(i, _)| *i >= max_results)
        .map(|(_, f)| row(f));
    found.truncate(max_results);
    let mut parts: Vec<(String, usize)> = Vec::new();
    if found.is_empty() {
        for index in &opened {
            parts.extend(concord::passage::attested_parts(index, text, 3));
        }
        parts.sort_by_key(|p| std::cmp::Reverse(p.0.chars().count()));
        parts.truncate(5);
    }
    let mut out = json!({
        "text": text,
        "passages": found.par_iter().map(row).collect::<Vec<_>>(),
    });
    if let Some(oldest) = oldest {
        out["oldest"] = oldest;
    }
    if !parts.is_empty() {
        out["attested"] = json!(parts
            .into_iter()
            .map(|(text, count)| json!({"text":text,"count":count}))
            .collect::<Vec<_>>());
    }
    if !missing.is_empty() {
        out["notIndexed"] = json!(missing);
    }
    Ok(out)
}

/// 表示の枠を叢書に分ける。一巡ごとに1件ずつ配るので、件数の多い叢書が独占しない。
fn share_out(available: &[usize], total: usize) -> Vec<usize> {
    let mut out = vec![0; available.len()];
    let mut left = total;
    while left > 0 {
        let before = left;
        for (n, have) in out.iter_mut().zip(available) {
            if left > 0 && *n < *have {
                *n += 1;
                left -= 1;
            }
        }
        if left == before {
            break;
        }
    }
    out
}

/// Run multiple local searches concurrently in a single process over shared memory-mapped indexes.
pub fn batch_search(
    queries: &[String],
    source: Option<&str>,
    max_results: usize,
    max_matches_per_file: usize,
    loose: bool,
) -> Value {
    let single_source = source.and_then(|s| {
        let norm = s.trim().to_ascii_lowercase().replace('-', "_");
        if norm.is_empty() || norm == "all" || norm == "local" || norm.contains(',') {
            None
        } else {
            Some(norm)
        }
    });
    let explicit_all = source.is_some_and(|s| s.eq_ignore_ascii_case("all"));

    let items: Vec<Value> = queries
        .par_iter()
        .map(|query| {
            let request = SearchRequest {
                query: query.clone(),
                source: source.map(str::to_string),
                max_results,
                loose,
                max_matches: max_matches_per_file,
                ..SearchRequest::default()
            };
            let Some(ref src) = single_source else {
                return search(&request).unwrap_or_else(
                    |e| json!({"query":query,"status":"error","error":e,"corpora":[],"skipped":[]}),
                );
            };
            let Some(path) = root(src) else {
                return json!({"query":query,"source":src,"status":"error","error":format!("Unknown local source: {src}")});
            };
            if !path.is_dir() {
                return json!({"query":query,"source":src,"status":"skipped","reason":NOT_INSTALLED,"totalFilesMatched":0,"results":[]});
            }
            match grep_page(src, &path, &request.page(0, max_results)) {
                Ok(page) => {
                    let results: Vec<Value> =
                        page.results.iter().map(|h| with_fetch(src, h)).collect();
                    let mut item = json!({"query":query,"source":src,"status":"ok","totalFilesMatched":page.total,"results":results});
                    if let Some(d) = page.detail {
                        item["matchMode"] = json!(d.match_mode);
                        item["totalMatches"] = json!(d.total_matches);
                    }
                    if page.total == 0 {
                        if let Some((_, near)) = closest_group(src, &path, &request.page(0, max_results.clamp(1, 3))) {
                            item["closest"] = json!([near]);
                        }
                    }
                    item
                }
                Err(e) => json!({"query":query,"source":src,"status":"error","error":e}),
            }
        })
        .collect();

    json!({
        "batchCount": queries.len(),
        "source": single_source.as_deref().or(source.filter(|s| s.contains(','))).unwrap_or(if explicit_all { "all" } else { "local" }),
        "batchResults": items
    })
}

#[derive(Debug, Clone)]
struct OutlineSectionRaw {
    kind: String,
    level: usize,
    title: String,
    byte_off: usize,
    line_number: usize,
    lb: Option<String>,
}

fn count_focus_hits(slice: &str, focus: &str, is_cjk: bool) -> usize {
    if focus.trim().is_empty() || slice.is_empty() {
        return 0;
    }
    if is_cjk {
        if let Some(pat) = phrase_regex_literal(focus, XML_PHRASE_GAP) {
            if let Some(eng) = crate::fast_search::XmlPhraseEngine::from_xml_phrase_pattern(&pat) {
                return eng.search_bytes(slice.as_bytes(), 1000).len();
            }
        }
    }
    let pat = indic_query_pattern(focus, true);
    if let Ok(re) = regex::Regex::new(&pat) {
        return re.find_iter(slice).count();
    }
    let needle = focus.to_lowercase();
    slice.to_lowercase().matches(&needle).count()
}

fn extract_cbeta_outline_sections(xml: &str, max_depth: usize) -> Vec<OutlineSectionRaw> {
    // Stop before `<back>` critical-apparatus notes so the sutra outline stays clean.
    let body_end = xml.find("<back").unwrap_or(xml.len());
    let scan_xml = &xml[..body_end];

    static TAG_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = TAG_RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?s)<lb\b[^>]*\bn\s*=\s*["']([^"']+)["'][^>]*/>|<cb:juan\b([^>]*)>|<cb:mulu\b([^>]*)>(.*?)</cb:mulu>|<head\b[^>]*>(.*?)</head>"#,
        )
        .unwrap()
    });
    static LEVEL_RE: OnceLock<regex::Regex> = OnceLock::new();
    let level_re =
        LEVEL_RE.get_or_init(|| regex::Regex::new(r#"\blevel\s*=\s*["'](\d+)["']"#).unwrap());
    static TYPE_RE: OnceLock<regex::Regex> = OnceLock::new();
    let type_re =
        TYPE_RE.get_or_init(|| regex::Regex::new(r#"\btype\s*=\s*["']([^"']+)["']"#).unwrap());
    static FUN_OPEN_RE: OnceLock<regex::Regex> = OnceLock::new();
    let fun_open_re =
        FUN_OPEN_RE.get_or_init(|| regex::Regex::new(r#"\bfun\s*=\s*["']open["']"#).unwrap());
    static N_ATTR_RE: OnceLock<regex::Regex> = OnceLock::new();
    let n_attr_re =
        N_ATTR_RE.get_or_init(|| regex::Regex::new(r#"\bn\s*=\s*["']([^"']+)["']"#).unwrap());

    let mut sections: Vec<OutlineSectionRaw> = Vec::new();
    let mut current_lb: Option<String> = None;
    let mut counted_until = 0usize;
    let mut cur_line = 1usize;

    let advance_line = |pos: usize, counted: &mut usize, line: &mut usize| {
        if pos > *counted {
            *line += memchr::memchr_iter(b'\n', &scan_xml.as_bytes()[*counted..pos]).count();
            *counted = pos;
        }
        *line
    };

    for cap in re.captures_iter(scan_xml) {
        let m0 = cap.get(0).unwrap();
        let pos = m0.start();
        if let Some(lb) = cap.get(1) {
            current_lb = Some(lb.as_str().to_string());
            continue;
        }
        if let Some(juan_attrs) = cap.get(2) {
            if !fun_open_re.is_match(juan_attrs.as_str()) {
                continue;
            }
            let juan_n = n_attr_re
                .captures(juan_attrs.as_str())
                .and_then(|c| c.get(1).map(|m| m.as_str()))
                .unwrap_or("1");
            let ln = advance_line(pos, &mut counted_until, &mut cur_line);
            sections.push(OutlineSectionRaw {
                kind: "juan".to_string(),
                level: 1,
                title: format!("卷{}", juan_n.trim_start_matches('0')),
                byte_off: pos,
                line_number: ln,
                lb: current_lb.clone(),
            });
            continue;
        }
        if let (Some(attrs), Some(inner)) = (cap.get(3), cap.get(4)) {
            let level = level_re
                .captures(attrs.as_str())
                .and_then(|c| c.get(1)?.as_str().parse::<usize>().ok())
                .unwrap_or(1);
            if level > max_depth {
                continue;
            }
            let title = strip_xml_tags(inner.as_str()).trim().to_string();
            if title.is_empty() {
                continue;
            }
            let kind = type_re
                .captures(attrs.as_str())
                .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
                .unwrap_or_else(|| "mulu".to_string());
            let ln = advance_line(pos, &mut counted_until, &mut cur_line);
            sections.push(OutlineSectionRaw {
                kind,
                level,
                title,
                byte_off: pos,
                line_number: ln,
                lb: current_lb.clone(),
            });
            continue;
        }
        if let Some(inner) = cap.get(5) {
            if max_depth < 2 && !sections.is_empty() {
                continue;
            }
            let title = strip_xml_tags(inner.as_str()).trim().to_string();
            if title.is_empty() {
                continue;
            }
            let ln = advance_line(pos, &mut counted_until, &mut cur_line);
            // Skip duplicate <head> immediately following an identical <cb:mulu>
            if sections
                .last()
                .is_some_and(|prev| prev.title == title && ln.saturating_sub(prev.line_number) <= 2)
            {
                continue;
            }
            sections.push(OutlineSectionRaw {
                kind: "head".to_string(),
                level: 2.min(max_depth),
                title,
                byte_off: pos,
                line_number: ln,
                lb: current_lb.clone(),
            });
        }
    }
    // Ensure body text before the first heading (or texts with no headings) is always represented.
    if let Some(body_off) = scan_xml.find("<body") {
        let needs_body = sections.is_empty() || sections[0].byte_off > body_off.saturating_add(512);
        if needs_body {
            let body_ln = memchr::memchr_iter(b'\n', &scan_xml.as_bytes()[..body_off]).count() + 1;
            let first_lb = lb_markers(&scan_xml[body_off..])
                .into_iter()
                .next()
                .map(|(_, lb)| lb);
            sections.insert(
                0,
                OutlineSectionRaw {
                    kind: "body".to_string(),
                    level: 1,
                    title: "本文".to_string(),
                    byte_off: body_off,
                    line_number: body_ln,
                    lb: first_lb,
                },
            );
        }
    }
    sections
}

fn extract_tei_outline_sections(xml: &str, max_depth: usize) -> Vec<OutlineSectionRaw> {
    static HEAD_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = HEAD_RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?s)<div\b[^>]*\btype\s*=\s*["']([^"']+)["'][^>]*\bn\s*=\s*["']([^"']+)["'][^>]*>|<head\b[^>]*>(.*?)</head>"#,
        )
        .unwrap()
    });
    let mut sections: Vec<OutlineSectionRaw> = Vec::new();
    let mut counted_until = 0usize;
    let mut cur_line = 1usize;

    for cap in re.captures_iter(xml) {
        let pos = cap.get(0).unwrap().start();
        if pos > counted_until {
            cur_line += memchr::memchr_iter(b'\n', &xml.as_bytes()[counted_until..pos]).count();
            counted_until = pos;
        }
        if let (Some(dtype), Some(dn)) = (cap.get(1), cap.get(2)) {
            sections.push(OutlineSectionRaw {
                kind: dtype.as_str().to_string(),
                level: 1,
                title: format!("{} {}", dtype.as_str(), dn.as_str()),
                byte_off: pos,
                line_number: cur_line,
                lb: None,
            });
        } else if let Some(inner) = cap.get(3) {
            if max_depth < 2 && !sections.is_empty() {
                continue;
            }
            let title = inner
                .as_str()
                .split('<')
                .map(|part| part.split_once('>').map(|(_, r)| r).unwrap_or(part))
                .collect::<Vec<_>>()
                .join(" ");
            let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
            if title.is_empty() {
                continue;
            }
            sections.push(OutlineSectionRaw {
                kind: "head".to_string(),
                level: 2.min(max_depth),
                title: truncate_chars(&title, 120),
                byte_off: pos,
                line_number: cur_line,
                lb: None,
            });
        }
    }
    sections
}

fn extract_plain_outline_sections(text: &str, max_depth: usize) -> Vec<OutlineSectionRaw> {
    let mut sections = Vec::new();
    let mut byte_off = 0usize;
    for (idx, line) in text.split_inclusive('\n').enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let level = trimmed.chars().take_while(|&c| c == '#').count();
            if level >= 1 && level <= max_depth {
                let title = trimmed[level..].trim();
                if !title.is_empty() {
                    sections.push(OutlineSectionRaw {
                        kind: format!("h{level}"),
                        level,
                        title: truncate_chars(title, 120),
                        byte_off,
                        line_number: idx + 1,
                        lb: None,
                    });
                }
            }
        }
        byte_off += line.len();
    }
    if sections.is_empty() {
        // Chunk plain text every 200 lines as coarse structural anchors
        let mut off = 0usize;
        for (idx, line) in text.split_inclusive('\n').enumerate() {
            if idx % 200 == 0 {
                let preview = truncate_chars(line.trim(), 80);
                sections.push(OutlineSectionRaw {
                    kind: "chunk".to_string(),
                    level: 1,
                    title: if preview.is_empty() {
                        format!("Lines {}", idx + 1)
                    } else {
                        preview
                    },
                    byte_off: off,
                    line_number: idx + 1,
                    lb: None,
                });
            }
            off += line.len();
        }
    }
    sections
}

/// PHOTON hierarchical reader (L0 overview -> L1 structural outline with optional query focus -> L2 fetch actions).
pub fn outline_local(
    id: &str,
    source: Option<&str>,
    depth: usize,
    query_focus: Option<&str>,
) -> Result<Value, String> {
    let depth = depth.clamp(1, 4);
    let resolved_source = source_for_id(id, source)?;
    if !LOCAL_SOURCES.contains(&resolved_source.as_str()) {
        return Err("Only local corpora are supported for outline".into());
    }

    // 作品 ID（SZW… / SKZW… / KDZW… / KDTW…）は、目録の範囲を頁で刻んで見せる。
    if let Some(corpus) = print_corpus::corpus(&resolved_source) {
        let cat = corpus.catalog();
        if let Some(work) = cat.work(id) {
            let range = &work.range;
            let volume = &range.start_volume;
            let start_p: usize = range.start_page.parse().unwrap_or(0);
            let end_p: usize = range
                .end_page
                .as_deref()
                .filter(|_| range.end_volume.as_ref() == Some(volume))
                .and_then(|s| s.parse().ok())
                .unwrap_or(start_p);
            let resolved = !range.start_id.is_empty();
            let page_count = if resolved { end_p - start_p + 1 } else { 0 };
            let step = (page_count / 12).max(1);
            let mut pages: Vec<usize> = Vec::new();
            if resolved {
                pages.extend((start_p..=end_p).step_by(step));
                if pages.last() != Some(&end_p) {
                    pages.push(end_p);
                }
            }
            let sections: Vec<Value> = pages
                .iter()
                .enumerate()
                .map(|(idx, p)| {
                    let page = format!("{p:03}");
                    let pid = corpus.page_id(volume, &page);
                    json!({
                        "index": idx,
                        "kind": "page",
                        "level": 1,
                        "title": corpus.section(volume, &page, cat.page(volume, &page)),
                        "pageId": pid,
                        "nextAction": action("fetch", json!({"source":resolved_source,"id":pid,"contextBefore":2,"contextAfter":10})),
                    })
                })
                .collect();
            return Ok(json!({
                "id": work.id,
                "matchedId": work.id,
                "source": resolved_source,
                "title": work.title,
                "author": work.author,
                "citation": range.citation,
                "pageCount": page_count,
                "depth": depth,
                "sectionCount": sections.len(),
                "sections": sections,
            }));
        }
    }

    let doc = document(id, Some(&resolved_source))?;
    let total_lines = doc.xml.lines().count();
    let total_chars = doc.text.chars().count();
    let title = if doc.source == "cbeta" {
        cbeta_title_from_header(&doc.path).unwrap_or_else(|| doc.id.clone())
    } else {
        doc.citation.clone()
    };

    let raw_sections = match doc.source.as_str() {
        "cbeta" => extract_cbeta_outline_sections(&doc.xml, depth),
        source if is_print_source(source) => {
            let lines = extract_shinzen_lines(&doc.xml);
            lines
                .into_iter()
                .step_by(5)
                .map(|l| OutlineSectionRaw {
                    kind: "line".to_string(),
                    level: 1,
                    title: truncate_chars(&l.text, 80),
                    byte_off: 0,
                    line_number: l.number,
                    lb: None,
                })
                .collect()
        }
        _ if is_plain_text_path(&doc.path) => extract_plain_outline_sections(&doc.xml, depth),
        _ => extract_tei_outline_sections(&doc.xml, depth),
    };

    let next_bound_end = if doc.source == "cbeta" {
        doc.xml.find("<back").unwrap_or(doc.xml.len())
    } else {
        doc.xml.len()
    };
    let is_cjk = is_cjk_source(&doc.source);
    let mut total_query_hits = 0usize;
    let mut sections_json: Vec<Value> = Vec::with_capacity(raw_sections.len());
    for (idx, sec) in raw_sections.iter().enumerate() {
        let next_byte = raw_sections
            .get(idx + 1)
            .map(|n| n.byte_off)
            .unwrap_or(next_bound_end);
        let span_bytes = next_byte.saturating_sub(sec.byte_off);
        let mut fetch_args = json!({
            "source": doc.source,
            "id": doc.id,
            "contextBefore": 2,
            "contextAfter": 10
        });
        if let Some(ref lb) = sec.lb {
            fetch_args["lb"] = json!(lb);
        } else {
            fetch_args["lineNumber"] = json!(sec.line_number);
        }
        let mut entry = json!({
            "index": idx,
            "kind": sec.kind,
            "level": sec.level,
            "title": sec.title,
            "lineNumber": sec.line_number,
            "approxBytes": span_bytes,
            "nextAction": action("fetch", fetch_args),
        });
        if let Some(ref lb) = sec.lb {
            entry["lb"] = json!(lb);
        }
        if let Some(focus) = query_focus.filter(|q| !q.trim().is_empty()) {
            let slice = if sec.byte_off < next_byte && next_byte <= doc.xml.len() {
                &doc.xml[sec.byte_off..next_byte]
            } else {
                ""
            };
            let hits = count_focus_hits(slice, focus, is_cjk);
            total_query_hits += hits;
            entry["queryHits"] = json!(hits);
        }
        sections_json.push(entry);
    }

    let mut out = json!({
        "id": id,
        "matchedId": doc.id,
        "source": doc.source,
        "sourcePath": doc.path,
        "title": title,
        "citation": doc.citation,
        "totalChars": total_chars,
        "totalLines": total_lines,
        "depth": depth,
        "sectionCount": sections_json.len(),
        "sections": sections_json,
    });
    if let Some(focus) = query_focus.filter(|q| !q.trim().is_empty()) {
        let mut top: Vec<Value> = out["sections"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["queryHits"].as_u64().unwrap_or(0) > 0)
            .cloned()
            .collect();
        top.sort_by(|a, b| {
            b["queryHits"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["queryHits"].as_u64().unwrap_or(0))
                .then_with(|| {
                    a["index"]
                        .as_u64()
                        .unwrap_or(0)
                        .cmp(&b["index"].as_u64().unwrap_or(0))
                })
        });
        top.truncate(5);
        out["queryFocus"] = json!(focus);
        out["totalQueryHits"] = json!(total_query_hits);
        out["topMatchingSections"] = json!(top);
    }
    Ok(out)
}

/// 漢字の句検索をする手元の叢書か。
pub fn is_cjk_source(source: &str) -> bool {
    source == "cbeta" || is_print_source(source)
}

fn is_plain_text_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("txt") || e.eq_ignore_ascii_case("md"))
}

#[derive(Clone)]
struct Document {
    source: String,
    id: String,
    path: PathBuf,
    xml: String,
    text: String,
    citation: String,
    biblio: Option<ShinzenBibliography>,
    include_notes: bool,
    chars: OnceLock<Vec<TextChar>>,
    /// `<lb>` ごと、行の頭ごとの、それより前の字数。
    lb_counts: OnceLock<Vec<Option<usize>>>,
    line_counts: OnceLock<Vec<Option<usize>>>,
}

impl Document {
    /// 表示の本文の、照合に使う字。
    fn chars(&self) -> &[TextChar] {
        self.chars.get_or_init(|| chars(&self.text))
    }

    /// 本文の `at` バイト目より前にある字数。
    fn chars_before(&self, at: usize) -> usize {
        self.chars().partition_point(|c| (c.0 as usize) < at)
    }
}

/// 続けて読まれる大きな本文を、動き続ける process の中で取っておく。
fn recent_document(
    key: (PathBuf, std::time::SystemTime, bool),
    read: impl FnOnce() -> Result<Document, String>,
) -> Result<Arc<Document>, String> {
    type Key = (PathBuf, std::time::SystemTime, bool);
    static RECENT: Mutex<VecDeque<(Key, Arc<Document>)>> = Mutex::new(VecDeque::new());
    const SMALL: usize = 200 << 10;
    const TOTAL: usize = 16 << 20;
    if let Some(hit) = RECENT.lock().unwrap().iter().find(|e| e.0 == key) {
        return Ok(hit.1.clone());
    }
    let doc = Arc::new(read()?);
    if concord::is_resident() && (SMALL..TOTAL).contains(&doc.xml.len()) {
        let mut recent = RECENT.lock().unwrap();
        recent.retain(|e| e.0 .0 != key.0 || e.0 .2 != key.2);
        recent.push_front((key, doc.clone()));
        while recent.iter().map(|e| e.1.xml.len()).sum::<usize>() > TOTAL {
            recent.pop_back();
        }
    }
    Ok(doc)
}

fn document(id: &str, source: Option<&str>) -> Result<Document, String> {
    document_with_options(id, source, false).map(Arc::unwrap_or_clone)
}
fn document_with_options(
    id: &str,
    source: Option<&str>,
    include_notes: bool,
) -> Result<Arc<Document>, String> {
    let source = source_for_id(id, source)?;
    if !LOCAL_SOURCES.contains(&source.as_str()) {
        return Err("Only local corpora are supported".into());
    }
    let mut page_id = id.to_string();
    let corpus = print_corpus::corpus(&source);
    if let Some(corpus) = corpus {
        if let Some(entry) = corpus.catalog().work(id) {
            page_id = shinzen_work_start_fetch_id(entry)
                .ok_or("Work has no resolved page range")?
                .into();
        } else if let Some((volume, page)) = corpus.parse_page_id(id) {
            page_id = corpus.page_id(&volume, &page.to_string());
        }
    }
    let path =
        local_path(&source, &page_id).ok_or_else(|| format!("{source} text not found: {id}"))?;
    let read = || read_document(id, source, page_id, path.clone(), include_notes);
    match std::fs::metadata(&path).and_then(|m| m.modified()) {
        Ok(at) if corpus.is_none() => recent_document((path.clone(), at, include_notes), read)
            .map(|doc| named_document(doc, id)),
        _ => read().map(Arc::new),
    }
}

/// 取っておいた本文は、別の書き方の ID で開いたものかもしれない。
fn named_document(doc: Arc<Document>, id: &str) -> Arc<Document> {
    if doc.id == id {
        return doc;
    }
    let mut doc = Arc::unwrap_or_clone(doc);
    if doc.citation == doc.id {
        doc.citation = id.to_string();
    }
    doc.id = id.to_string();
    Arc::new(doc)
}

fn read_document(
    id: &str,
    source: String,
    page_id: String,
    path: PathBuf,
    include_notes: bool,
) -> Result<Document, String> {
    let corpus = print_corpus::corpus(&source);
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let xml = decode_xml_bytes(&bytes);
    let text = body_text_opts(
        &source,
        &page_id,
        &xml,
        is_plain_text_path(&path),
        include_notes,
    );
    let biblio = corpus.and_then(|corpus| {
        let (volume, page) = parse_shinzen_volume_page(&path)?;
        Some(match corpus.catalog().work(id) {
            // 作品 ID で開いたときは、頁の途中から始まる作品でもその作品名で引く。
            Some(work) => {
                let mut b = corpus.bibliography(&volume, &page);
                b.citation = corpus.citation(&b.page_citation, Some(work));
                b.work_id = Some(work.id.clone());
                b.work_title = Some(work.title.clone());
                b.author = work.author.clone();
                b
            }
            None => corpus.bibliography(&volume, &page),
        })
    });
    let citation = match (&biblio, Article::parse(&xml)) {
        (Some(b), _) => b.citation.clone(),
        (None, Some(article)) if source == "research" => article.citation(None),
        _ => page_id.clone(),
    };
    Ok(Document {
        source,
        id: page_id,
        path,
        xml,
        text,
        citation,
        biblio,
        include_notes,
        chars: OnceLock::new(),
        lb_counts: OnceLock::new(),
        line_counts: OnceLock::new(),
    })
}

/// ID-local locators do not apply to neighbouring batch entries.
pub fn split_locator(input: &str) -> Result<(String, Option<String>, Option<usize>), String> {
    if let Some((id, lb)) = input.rsplit_once('@') {
        if !id.is_empty() && !lb.is_empty() {
            return Ok((id.into(), Some(lb.into()), None));
        }
    }
    if let Some((id, n)) = input.rsplit_once(':') {
        if let Ok(n) = n.parse() {
            return Ok((id.into(), None, Some(n)));
        }
    }
    Ok((input.into(), None, None))
}

fn extract(doc: &Document, raw: &str) -> String {
    match doc.source.as_str() {
        "cbeta" => extract_cbeta_plain_from_snippet(raw, &cbeta_gaiji_map_fast(&doc.xml), false),
        source if is_print_source(source) => extract_shinzen_text(raw),
        _ if is_plain_text_path(&doc.path) => raw.to_string(),
        _ => extract_text_opts(raw, false),
    }
}

#[derive(Clone, Debug)]
pub struct FetchOptions {
    pub lb: Option<String>,
    pub line_number: Option<usize>,
    pub context_before: usize,
    pub context_after: usize,
    pub start_char: usize,
}
impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            lb: None,
            line_number: None,
            context_before: 2,
            context_after: 5,
            start_char: 0,
        }
    }
}

pub fn fetch_local(id: &str, source: Option<&str>, max_chars: usize) -> Result<Value, String> {
    fetch_local_with_options(id, source, max_chars, &FetchOptions::default())
}

pub fn fetch_local_with_options(
    id: &str,
    source: Option<&str>,
    max_chars: usize,
    options: &FetchOptions,
) -> Result<Value, String> {
    let (id, lb, line) = split_locator(id)?;
    let (lb, line) = if lb.is_some() || line.is_some() {
        (lb, line)
    } else {
        (options.lb.clone(), options.line_number)
    };
    let mut doc = document(&id, source)?;
    let line = if let Some(lb) = &lb {
        let position = lb_markers(&doc.xml)
            .into_iter()
            .find(|(_, n)| n == lb)
            .ok_or("lb not found")?
            .0;
        Some(doc.xml[..position].bytes().filter(|c| *c == b'\n').count() + 1)
    } else {
        line
    };
    if let (Some(corpus), Some(n)) = (print_corpus::corpus(&doc.source), line) {
        if let Some(b) = doc.biblio.as_mut() {
            *b = corpus.bibliography_at(&corpus.tei_root(), &b.volume, &b.page, Some(n));
            doc.citation = b.citation.clone();
        }
    }
    let mut context_raw = None;
    let text = if let Some(n) = line {
        if is_print_source(&doc.source) {
            if !extract_shinzen_lines(&doc.xml)
                .iter()
                .any(|l| l.number == n)
            {
                let lines = extract_shinzen_lines(&doc.xml);
                let min = lines.iter().map(|l| l.number).min().unwrap_or(0);
                let max = lines.iter().map(|l| l.number).max().unwrap_or(0);
                return Err(format!(
                    "invalid argument: line {n} out of range (valid range {min}-{max})"
                ));
            }
            let lines = extract_shinzen_lines(&doc.xml);
            lines
                .iter()
                .zip(corrected_lines(&doc.source, &doc.id, &lines))
                .filter(|(l, _)| {
                    l.number >= n.saturating_sub(options.context_before)
                        && l.number <= n.saturating_add(options.context_after)
                })
                .map(|(l, t)| format!("[{}] {}", l.number, t))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            if n == 0 || n > doc.xml.lines().count() {
                return Err(format!(
                    "invalid argument: line {n} out of range (valid range 1-{})",
                    doc.xml.lines().count()
                ));
            }
            let raw = extract_text_around_line_asymmetric(
                &doc.xml,
                n,
                options.context_before,
                options.context_after,
            );
            let text = extract(&doc, &raw);
            context_raw = Some(raw);
            text
        }
    } else {
        doc.text.clone()
    };
    let total = text.chars().count();
    let start = options.start_char.min(total);
    let body: String = text.chars().skip(start).take(max_chars).collect();
    let end = start + body.chars().count();
    let mut range = None;
    let mut cite = doc.citation.clone();
    if doc.source == "cbeta" {
        if let Some(raw) = context_raw {
            range = cbeta_range_for_slice(&raw, &text, start, end, |prefix| extract(&doc, prefix));
            if let Some((first, last)) = &range {
                cite = cbeta_citation(&stem_from(&doc.path), first, Some(last)).unwrap_or(cite);
            }
        }
    }
    if let Some(article) = Article::parse(&doc.xml).filter(|_| doc.source == "research") {
        // 返した文字の範囲が、ファイルの何行目から何行目に当たるか。
        let before = |n: usize| text.chars().take(n).filter(|c| *c == '\n').count();
        let first = line.map_or(1, |n| n.saturating_sub(options.context_before).max(1));
        let page = article.printed(first + before(start), first + before(end));
        cite = article.citation(page.as_deref());
    }
    let mut result = json!({"id":id,"status":"ok","source":doc.source,"text":body,"citation":cite,"preferredCitation":cite,"matchedId":doc.id,"sourcePath":doc.path,"totalLength":total,"returnedStart":start,"returnedEnd":end,"truncated":end<total});
    if let (Some(corpus), Some(b)) = (print_corpus::corpus(&doc.source), &doc.biblio) {
        let raw_img = extract_shinzen_graphic_url(&doc.xml);
        let (img_path, img_avail) =
            resolve_page_image(corpus, raw_img.as_deref(), &b.volume, &b.page);
        if let Some(img) = img_path {
            result["imagePath"] = json!(img);
        }
        result["imageAvailable"] = json!(img_avail);
        result["volume"] = json!(b.volume);
        result["imageNumber"] = json!(b.image_number);
        result["printedPage"] = json!(b.printed_page);
        result["workId"] = json!(b.work_id);
        result["workTitle"] = json!(b.work_title);
        result["author"] = json!(b.author);
        result["chapter"] = json!(b.chapter);
    }
    if let Some((start, end)) = range {
        result["lbStart"] = json!(start);
        result["lbEnd"] = json!(end);
    }
    if end < total {
        result["nextStartChar"] = json!(end);
        let mut args = json!({"id":id,"source":doc.source,"startChar":end,"maxChars":max_chars});
        if let Some(lb) = lb {
            args["lb"] = json!(lb);
        } else if let Some(line) = line {
            args["lineNumber"] = json!(line);
        }
        args["contextBefore"] = json!(options.context_before);
        args["contextAfter"] = json!(options.context_after);
        result["nextAction"] = action("fetch", args);
    }
    Ok(result)
}

pub fn fetch_many(ids: &[String], source: Option<&str>, max_chars: usize) -> Result<Value, String> {
    fetch_many_with_options(ids, source, max_chars, &FetchOptions::default())
}
pub fn fetch_many_with_options(
    ids: &[String],
    source: Option<&str>,
    max_chars: usize,
    options: &FetchOptions,
) -> Result<Value, String> {
    if ids.is_empty() || ids.len() > 10 {
        return Err("ids must contain 1 to 10 IDs".into());
    }
    Ok(
        json!({"results":ids.iter().map(|id|fetch_local_with_options(id,source,max_chars,options).unwrap_or_else(|e|json!({"id":id,"status":"error","error":e}))).collect::<Vec<_>>()}),
    )
}

/// Map the returned character slice to the actual CBETA markers in the extracted snippet.
/// Ignore layout whitespace when comparing prefix lengths, since extractors trim snippets.
pub fn cbeta_range_for_slice(
    raw: &str,
    text: &str,
    start: usize,
    end: usize,
    extract: impl Fn(&str) -> String,
) -> Option<(String, String)> {
    let meaningful = |s: &str| s.chars().filter(|c| !c.is_whitespace()).count();
    let prefix: String = text.chars().take(start).collect();
    let returned: String = text
        .chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    let from = meaningful(&prefix);
    let count = meaningful(&returned);
    if count == 0 {
        return None;
    }
    let positions: Vec<_> = lb_markers(raw)
        .into_iter()
        .map(|(p, lb)| (meaningful(&extract(&raw[..p])), lb))
        .collect();
    let at = |n| {
        positions
            .iter()
            .rev()
            .find(|(p, _)| *p <= n)
            .map(|(_, lb)| lb.clone())
    };
    Some((at(from)?, at(from + count - 1)?))
}

// Keep original byte positions while folding exactly the same character groups as phrase search.
/// 本文での位置（バイト）、字、照合用に畳んだ字。
type TextChar = (u32, char, char);

fn chars(text: &str) -> Vec<TextChar> {
    let mut out = Vec::new();
    let mut iter = text.char_indices().peekable();
    while let Some((offset, ch)) = iter.next() {
        let offset = offset as u32;
        // 漢字・仮名・英数字は一字で決まり、合成も分解も要らない。
        let alone =
            matches!(ch as u32, 0..=0x7f | 0x3000..=0x9fff | 0xfdd0..=0xfdef | 0x20000..=0x2f7ff);
        if alone
            && !iter
                .peek()
                .is_some_and(|(_, c)| unicode_normalization::char::is_combining_mark(*c))
        {
            if ch.is_alphanumeric() {
                let folded = crate::text_utils::cjk_canonical_char(ch);
                out.push((offset, ch, folded.to_lowercase().next().unwrap_or(folded)));
            }
            continue;
        }
        let mut cluster = ch.to_string();
        while iter
            .peek()
            .is_some_and(|(_, ch)| unicode_normalization::char::is_combining_mark(*ch))
        {
            cluster.push(iter.next().unwrap().1);
        }
        for ch in cluster.nfc().filter(|c| c.is_alphanumeric()) {
            let folded = fold_cjk_variants(&ch.to_string())
                .chars()
                .next()
                .unwrap_or(ch)
                .to_lowercase()
                .next()
                .unwrap_or(ch);
            out.push((offset, ch, if folded == 'ṁ' { 'ṃ' } else { folded }));
        }
    }
    out
}

/// 画像で確かめた校訂（corrections.json）を当てた行。
pub fn corrected_lines(source: &str, page_id: &str, lines: &[ShinzenLine]) -> Vec<String> {
    let corrections = print_corpus::corpus(source)
        .map(|c| load_page_corrections(&c.root()))
        .unwrap_or_default();
    apply_page_corrections(lines, page_id, &corrections)
}

fn body_text(source: &str, id: &str, xml: &str, plain_file: bool) -> String {
    body_text_opts(source, id, xml, plain_file, false)
}

fn body_text_opts(
    source: &str,
    id: &str,
    xml: &str,
    plain_file: bool,
    include_notes: bool,
) -> String {
    match source {
        "cbeta" => {
            if include_notes {
                extract_cbeta_plain_from_xml_paren_notes(xml)
            } else {
                extract_cbeta_plain_from_xml(xml, false)
            }
        }
        source if is_print_source(source) => {
            corrected_lines(source, id, &extract_shinzen_lines(xml)).join("\n")
        }
        _ if plain_file => xml.to_string(),
        _ => extract_text_opts(xml, include_notes),
    }
}

fn prefix_count(doc: &Document, raw_end: usize) -> usize {
    chars(&body_text_opts(
        &doc.source,
        &doc.id,
        &doc.xml[..raw_end],
        is_plain_text_path(&doc.path),
        doc.include_notes,
    ))
    .len()
}

/// 元のファイルの各位置までの字数（`prefix_count`）を、まとめて求めたもの。
struct PrefixCounts<'a> {
    doc: &'a Document,
    at: &'a [usize],
    known: &'a [Option<usize>],
}

impl<'a> PrefixCounts<'a> {
    fn at_lb(doc: &'a Document, at: &'a [usize]) -> Self {
        let known = doc.lb_counts.get_or_init(|| Self::count(doc, at));
        Self { doc, at, known }
    }

    fn at_lines(doc: &'a Document, at: &'a [usize]) -> Self {
        let known = doc.line_counts.get_or_init(|| Self::count(doc, at));
        Self { doc, at, known }
    }

    fn count(doc: &Document, at: &[usize]) -> Vec<Option<usize>> {
        // 活字叢書の頁は小さく、校訂が目印をまたいで当たることもあるので、一つずつ数える。
        if is_print_source(&doc.source) {
            vec![None; at.len()]
        } else {
            let plain = is_plain_text_path(&doc.path);
            crate::line_counts::before(
                &doc.xml,
                at,
                plain,
                |x| body_text_opts(&doc.source, &doc.id, x, plain, doc.include_notes),
                |s| chars(s).len(),
            )
        }
    }

    /// `count` 字目を含む、最後の位置の番号。
    fn last_within(&self, count: usize) -> Option<usize> {
        let mut index = 0..self.at.len();
        // 位置の列に対する二分探索。
        while !index.is_empty() {
            let mid = index.start + index.len() / 2;
            let n = self.known[mid].unwrap_or_else(|| prefix_count(self.doc, self.at[mid]));
            if n <= count {
                index.start = mid + 1;
            } else {
                index.end = mid;
            }
        }
        index.start.checked_sub(1)
    }
}

/// Match the display text while ignoring annotated reading aids, as phrase search does.
/// 割注・傍注（`<note>`）は `include_notes` のときだけ照合の対象にする。
fn verification_chars(doc: &Document, include_notes: bool) -> Cow<'_, [TextChar]> {
    // 本文に現れない非文字で、読み飛ばす範囲を挟む。
    const OPEN: char = '\u{FDD0}';
    const CLOSE: char = '\u{FDD1}';
    let original = doc.chars();
    if !is_print_source(&doc.source) {
        return original.into();
    }
    static SKIP_RES: OnceLock<[regex::Regex; 2]> = OnceLock::new();
    // 割注の中の別のタグで閉じたと見なさないよう、要素ごとに同じ名前の終了タグまでを取る。
    let [skip_notes, keep_notes] = SKIP_RES.get_or_init(|| {
        let build = |names: &[&str]| {
            let elements: Vec<_> = names
                .iter()
                .map(|n| format!(r"<{n}(?:\s(?:[^>]*[^>/])?)?>.*?</{n}\s*>"))
                .collect();
            regex::Regex::new(&format!("(?s){}", elements.join("|"))).unwrap()
        };
        [
            build(&["note", "rdg", "sic", "add", "metamark"]),
            build(&["rdg", "sic", "add", "metamark"]),
        ]
    });
    let skip = if include_notes {
        keep_notes
    } else {
        skip_notes
    };
    let marked = skip.replace_all(&doc.xml, |c: &regex::Captures| {
        format!("{OPEN}{}{CLOSE}", &c[0])
    });
    let marked = body_text(&doc.source, &doc.id, &marked, false);
    let mut skipped = Vec::with_capacity(original.len());
    let mut depth = 0usize;
    for part in marked.split_inclusive([OPEN, CLOSE]) {
        skipped.extend(chars(part).into_iter().map(|(_, ch, _)| (ch, depth > 0)));
        match part.chars().next_back() {
            Some(OPEN) => depth += 1,
            Some(CLOSE) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if skipped.len() == original.len() && skipped.iter().zip(original).all(|(s, o)| s.0 == o.1) {
        return original
            .iter()
            .zip(skipped)
            .filter_map(|(o, (_, skip))| (!skip).then_some(*o))
            .collect();
    }
    // 校訂（corrections.json）が範囲をまたいで当たり、印の位置で対応が取れない頁。
    let filtered = body_text(&doc.source, &doc.id, &skip.replace_all(&doc.xml, ""), false);
    let mut cursor = 0;
    let mut out = Vec::new();
    for (_, ch, folded) in chars(&filtered) {
        while cursor < original.len() && original[cursor].1 != ch {
            cursor += 1;
        }
        if cursor == original.len() {
            return original.into();
        }
        out.push((original[cursor].0, ch, folded));
        cursor += 1;
    }
    out.into()
}

/// `verification_chars` の列の中での一致（長さ、本文側の終わり、引用側の終わり）。
type QuoteMatch = (usize, usize, usize);

/// 引用の全文一致、なければ最長の部分一致を選ぶ。
/// 指定の範囲で始まるもの、字の違いが少ないもの、前にあるものの順で採る。
fn best_match(
    doc: &Document,
    t: &[TextChar],
    q: &[TextChar],
    requested: Option<(usize, usize)>,
) -> (QuoteMatch, MatchRank) {
    // 最長共通部分列。引用に出る字だけを追い、直前の字で続いていた長さ（引用側の位置, 長さ）を持つ。
    let mut places: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, qc) in q.iter().enumerate() {
        places.entry(qc.2).or_default().push(j);
    }
    let mut prev: Vec<(usize, usize)> = Vec::new();
    let mut cur: Vec<(usize, usize)> = Vec::new();
    let mut best = (0, 0, 0);
    let mut full_matches = Vec::new();
    for (i, tc) in t.iter().enumerate() {
        cur.clear();
        if let Some(at) = places.get(&tc.2) {
            let mut before = prev.iter().peekable();
            for &j in at {
                while before.next_if(|p| p.0 + 1 < j).is_some() {}
                let run = before
                    .peek()
                    .filter(|p| p.0 + 1 == j)
                    .map_or(1, |p| p.1 + 1);
                cur.push((j, run));
                if run == q.len() {
                    full_matches.push((q.len(), i + 1, j + 1));
                }
                if run > best.0 {
                    best = (run, i + 1, j + 1);
                }
            }
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let rank = |m: &QuoteMatch| {
        let (len, end, qend) = *m;
        let start = t.get(end - len).map_or(0, |c| c.0 as usize);
        let outside = len == q.len()
            && requested.is_some_and(|(from, to)| {
                let n = doc.chars_before(start);
                n < from || n >= to
            });
        let differences = (0..len)
            .filter(|k| t[end - len + k].1 != q[qend - len + k].1)
            .count();
        (Reverse(len), outside, differences, start)
    };
    full_matches
        .iter()
        .map(|m| (*m, rank(m)))
        .min_by_key(|(_, r)| *r)
        .unwrap_or_else(|| (best, rank(&best)))
}

/// 小さいほど良い一致。長さ（逆順）、指定の範囲の外か、字の違いの数、本文での位置。
type MatchRank = (Reverse<usize>, bool, usize, usize);

pub fn verify(
    id: &str,
    quote: &str,
    lb: Option<&str>,
    line: Option<usize>,
    source: Option<&str>,
) -> Result<Value, String> {
    verify_with_options(id, quote, lb, line, source, false)
}

pub fn verify_with_options(
    id: &str,
    quote: &str,
    lb: Option<&str>,
    line: Option<usize>,
    source: Option<&str>,
    include_notes: bool,
) -> Result<Value, String> {
    let mut result = verify_in(id, quote, lb, line, source, include_notes)?;
    let outside = in_another_work(id, &result);
    if outside {
        result["locationMismatch"] = json!(true);
    }
    if !outside && matches!(result["status"].as_str(), Some("exact" | "variant")) {
        return Ok(result);
    }
    let source = result["source"].as_str().unwrap_or("").to_string();
    let own = local_path(&source, result["id"].as_str().unwrap_or(id))
        .map(|p| match source.as_str() {
            "research" => research_id_for_path(&research_root(), &p),
            _ => stem_from(&p),
        })
        .unwrap_or_default();
    let Some(index) = concord::open(&source) else {
        return Ok(result);
    };
    let mut own = match is_print_source(&source) {
        true => result["id"].as_str().unwrap_or(id).to_string(),
        false => own,
    };
    if let Some(part) = other_part(&index, id, &own, quote) {
        result = verify_in(&part, quote, lb, line, Some(&source), include_notes)?;
        if matches!(result["status"].as_str(), Some("exact" | "variant")) {
            return Ok(result);
        }
        own = part;
    } else if outside {
        return Ok(result);
    }
    if point_to_source(&index, &own, quote, &mut result) {
        mark_mismatch(&mut result, &source, lb, line);
    }
    Ok(result)
}

/// 作品 ID を指定したのに、同じ頁に載る別の作品の行で一致したか。
fn in_another_work(given: &str, result: &Value) -> bool {
    let source = result["source"].as_str().unwrap_or("");
    let Some(corpus) = print_corpus::corpus(source) else {
        return false;
    };
    let catalog = corpus.catalog();
    let page = corpus.parse_page_id(result["id"].as_str().unwrap_or(""));
    let line = result["location"]["lineNumber"].as_u64();
    let (Some(wanted), Some((volume, page)), Some(line)) = (catalog.work(given), page, line) else {
        return false;
    };
    let found = catalog.work_at(&volume, &page.to_string(), Some(line as usize));
    found.is_some_and(|w| w.id != wanted.id)
}

/// 何冊にも分かれた経典（`T0220`）や、作品 ID（`KDTW0020`）で、引用のある冊・頁。
fn other_part(
    index: &concord::index::Index,
    given: &str,
    own: &str,
    quote: &str,
) -> Option<String> {
    let whole = match print_corpus::corpus(&index.source) {
        Some(corpus) => corpus.catalog().work(given)?.id.clone(),
        None => {
            let lettered = |s: &str| {
                s.chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_lowercase())
            };
            if index.source != "cbeta" || !lettered(own) || lettered(given) {
                return None;
            }
            let number = own.trim_end_matches(|c: char| c.is_ascii_lowercase());
            let canon: String = number
                .chars()
                .take_while(char::is_ascii_alphabetic)
                .collect();
            format!("{canon}{}", number.rsplit_once('n')?.1)
        }
    };
    let scope = concord::meta::Scope::parse(&[whole]);
    let doc = concord::passage::exact_in(index, quote, &scope, 1)
        .next()
        .or_else(|| concord::passage::similar(index, quote, &scope, 1, 0.6).pop())?
        .doc;
    let id = index.doc(doc).id.to_string();
    (id != own).then_some(id)
}

/// 引用が指定の本文に無いとき、その本文でいちばん近い箇所と、同じ文・よく似た文のある文献を添える。
/// 索引の本文では全文が一致していて、結果を改めたら `true`。
fn point_to_source(
    index: &concord::index::Index,
    own: &str,
    quote: &str,
    result: &mut Value,
) -> bool {
    use concord::passage::{exact, similar};
    let doc_at = |at: u32| index.span(index.span_index(at as usize)).doc;
    let is_own = |doc: u32| index.doc(doc).id.eq_ignore_ascii_case(own);
    // 索引を作った後に直された本文は、索引の字句で判定しない。
    let is_current = |p: &concord::passage::Passage| {
        [p.doc, doc_at(p.end - 1)]
            .iter()
            .all(|d| concord::is_current(index, *d))
    };
    let same = exact(index, quote, 2_000);
    let in_text = same
        .iter()
        .find(|p| is_own(p.doc) || is_own(doc_at(p.end - 1)))
        .filter(|p| is_current(p));
    if in_text.is_some_and(|p| accept(index, own, quote, p, result)) {
        return true;
    }
    let row = |p: &concord::passage::Passage| {
        let hit = concord::report::passage_row(index, p, 24);
        let with_action = with_fetch(&index.source, &hit);
        let mut v = json!({
            "id": hit.file_id,
            "title": hit.title,
            "similarity": concord::report::round(p.similarity),
            "nextAction": with_action["nextAction"],
        });
        if let Some(m) = hit.matches.first() {
            v["text"] = json!(m.highlight);
            v["context"] = json!(m.context);
            for (key, value) in [
                ("lb", json!(m.lb)),
                ("lineNumber", json!(m.line_number)),
                ("matchedIn", json!(m.matched_in)),
            ] {
                if !value.is_null() {
                    v[key] = value;
                }
            }
        }
        v
    };
    let here = concord::meta::Scope::parse(&[own.to_string()]);
    if let Some(p) = in_text
        .cloned()
        .or_else(|| similar(index, quote, &here, 1, 0.6).pop())
        .filter(is_current)
    {
        result["closestInText"] = row(&p);
    }
    let mut seen = std::collections::HashSet::new();
    let others: Vec<Value> = same
        .into_iter()
        .chain(similar(index, quote, &Default::default(), 4, 0.75))
        .filter(|p| !is_own(p.doc) && seen.insert(p.doc))
        .take(3)
        .map(|p| row(&p))
        .collect();
    if !others.is_empty() {
        result["elsewhere"] = json!(others);
    }
    false
}

/// 次の頁へ続く引用や、字体の違いが多い引用は、索引の本文でなら全文が一致する。
/// 本文（割注・異読でない）との一致なら、照合の結果をそれに改める。
fn accept(
    index: &concord::index::Index,
    own: &str,
    quote: &str,
    p: &concord::passage::Passage,
    result: &mut Value,
) -> bool {
    let hit = concord::report::passage_row(index, p, 0);
    let Some(m) = hit.matches.first().filter(|m| m.matched_in.is_none()) else {
        return false;
    };
    let (text, wanted) = (chars(&m.highlight), chars(quote));
    // 割注を挟む箇所などは一字ずつ対応しないので、違いは挙げない。
    let differences: Vec<Value> = if text.len() == wanted.len() {
        text.iter()
            .zip(&wanted)
            .filter(|(t, q)| t.1 != q.1)
            .map(|(t, q)| json!({"quote":q.1.to_string(),"text":t.1.to_string()}))
            .collect()
    } else {
        Vec::new()
    };
    let exact = text.len() == wanted.len() && differences.is_empty();
    let mut out = json!({
        "id": result["id"],
        "source": result["source"],
        "quote": quote,
        "status": if exact { "exact" } else { "variant" },
        "differences": differences,
        "text": m.highlight,
        "matchedQuote": wanted.iter().map(|c| c.1).collect::<String>(),
    });
    if !result["includeNotes"].is_null() {
        out["includeNotes"] = json!(true);
    }
    let citation = if let Some(lb) = &m.lb {
        let end = m.lb_end.as_ref().unwrap_or(lb);
        out["location"] = json!({"lbStart":lb,"lbEnd":end,"lineNumber":m.line_number});
        cbeta_citation(own, lb, Some(end))
    } else {
        out["location"] = json!({"lineNumber":m.line_number});
        if let Some(page) = &m.printed_page {
            out["location"]["printedPage"] = json!(page);
        }
        // 論文の題名の欄は、頁までの出典になっている。
        let article = m.printed_page.as_ref().map(|_| hit.title.clone());
        hit.biblio.as_ref().map(|b| b.citation.clone()).or(article)
    };
    let citation = citation.unwrap_or_else(|| own.to_string());
    out["citation"] = json!(citation);
    out["preferredCitation"] = json!(citation);
    let first = &index.doc(p.doc).id;
    let last = &index
        .doc(index.span(index.span_index(p.end as usize - 1)).doc)
        .id;
    if first != last {
        out["spansPages"] = json!([first, last]);
    }
    *result = out;
    true
}

/// 指定された行と、見つかった行が違うことを知らせる。
fn mark_mismatch(result: &mut Value, source: &str, lb: Option<&str>, line: Option<usize>) {
    let loc = &result["location"];
    let lb_mismatch = |wanted: &str| {
        if is_print_source(source) {
            loc["lineNumber"].as_u64() != wanted.parse().ok()
        } else {
            loc["lbStart"].as_str() != Some(wanted)
        }
    };
    if lb.is_some_and(lb_mismatch)
        || line.is_some_and(|n| loc["lineNumber"].as_u64() != Some(n as u64))
    {
        result["locationMismatch"] = json!(true);
    }
}

fn verify_in(
    id: &str,
    quote: &str,
    lb: Option<&str>,
    line: Option<usize>,
    source: Option<&str>,
    include_notes: bool,
) -> Result<Value, String> {
    let doc = document_with_options(id, source, include_notes)?;
    let q = chars(quote);
    if q.is_empty() {
        return Err("quote must contain searchable characters".into());
    }
    let markers = lb_markers(&doc.xml);
    let requested = if let Some(wanted) = lb {
        markers.iter().position(|(_, s)| s == wanted).map(|i| {
            (
                prefix_count(&doc, markers[i].0),
                markers
                    .get(i + 1)
                    .map(|(p, _)| prefix_count(&doc, *p))
                    .unwrap_or(usize::MAX),
            )
        })
    } else if let Some(n) = line {
        if is_print_source(&doc.source) {
            markers
                .iter()
                .position(|(_, s)| s.parse::<usize>().ok() == Some(n))
                .map(|i| {
                    (
                        prefix_count(&doc, markers[i].0),
                        markers
                            .get(i + 1)
                            .map(|(p, _)| prefix_count(&doc, *p))
                            .unwrap_or(usize::MAX),
                    )
                })
        } else {
            let start = doc
                .xml
                .split_inclusive('\n')
                .take(n.saturating_sub(1))
                .map(str::len)
                .sum::<usize>();
            let end = doc
                .xml
                .split_inclusive('\n')
                .take(n)
                .map(str::len)
                .sum::<usize>();
            Some((prefix_count(&doc, start), prefix_count(&doc, end)))
        }
    } else {
        None
    };
    let mut t = verification_chars(&doc, include_notes);
    let (mut best, rank) = best_match(&doc, &t, &q, requested);
    if include_notes && is_print_source(&doc.source) {
        // 割注を挟んで続く本文の句は、割注を飛び越えた列でしか一致しない。良いほうを採る。
        let without_notes = verification_chars(&doc, false);
        let (candidate, candidate_rank) = best_match(&doc, &without_notes, &q, requested);
        if candidate_rank < rank {
            t = without_notes;
            best = candidate;
        }
    }
    let (len, end, qend) = best;
    let full = len == q.len();
    let partial = !full && len >= 2 && len * 2 >= q.len();
    let mut result = json!({"id":doc.id,"source":doc.source,"status":"not_found","quote":quote});
    if include_notes {
        result["includeNotes"] = json!(true);
    }
    if !full && !partial {
        let mut actions = Vec::new();
        if !include_notes && doc.xml.contains("<note") {
            let mut vargs = json!({"id":doc.id,"quote":quote,"includeNotes":true});
            if let Some(lb) = lb {
                vargs["lb"] = json!(lb);
            } else if let Some(n) = line {
                vargs["lineNumber"] = json!(n);
            }
            actions.push(action("verify", vargs));
        }
        actions.push(action("search", json!({"source":doc.source,"query":quote})));
        actions.push(action("search", json!({"source":"all","query":quote})));
        result["nextActions"] = json!(actions);
        return Ok(result);
    }
    let start = end - len;
    let qs = qend - len;
    let a = t[start].0 as usize;
    let mut b = if end < t.len() {
        t[end].0 as usize
    } else {
        doc.text.len()
    };
    if is_print_source(&doc.source) {
        // 句の直後にある割注（表示は〔 〕）や、次の行の頭の送り仮名まで取り込まない。
        let last = t[end - 1].0 as usize;
        if let Some(stop) = doc.text[last..b].find(['〔', '\n']) {
            b = last + stop;
        }
    }
    let passage = doc.text[a..b].trim_end_matches(|c: char| {
        !c.is_alphanumeric() && !unicode_normalization::char::is_combining_mark(c)
    });
    let differences: Vec<_> = (0..len)
        .filter(|k| t[start + k].1 != q[qs + k].1)
        .map(|k| json!({"quote":q[qs+k].1.to_string(),"text":t[start+k].1.to_string()}))
        .collect();
    result["status"] = json!(if partial {
        "partial"
    } else if differences.is_empty() {
        "exact"
    } else {
        "variant"
    });
    result["differences"] = json!(differences);
    result["text"] = json!(passage);
    result["matchedQuote"] = json!(q[qs..qend].iter().map(|x| x.1).collect::<String>());
    if partial {
        result["quoteBefore"] = json!(q[..qs].iter().map(|x| x.1).collect::<String>());
        result["quoteAfter"] = json!(q[qend..].iter().map(|x| x.1).collect::<String>());
        result["contextBefore"] = json!(doc.text[..a]
            .chars()
            .rev()
            .take(30)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>());
        result["contextAfter"] = json!(doc.text[b..].chars().take(30).collect::<String>());
    }
    let start_count = doc.chars_before(a);
    let end_count = doc.chars_before(b).saturating_sub(1);
    let starts: Vec<usize> = markers.iter().map(|m| m.0).collect();
    let lines = PrefixCounts::at_lb(&doc, &starts);
    let at = |count| Some(markers[lines.last_within(count)?].clone());
    let first = at(start_count);
    let last = at(end_count);
    let mut citation = doc.citation.clone();
    let raw_line = |p: usize| doc.xml[..p].bytes().filter(|c| *c == b'\n').count() + 1;
    if doc.source == "cbeta" && first.is_some() {
        let (p, from) = first.unwrap();
        let (end, to) = last.unwrap_or((p, from.clone()));
        result["location"] =
            json!({"lbStart":from,"lbEnd":to,"lineNumber":raw_line(p),"lineEnd":raw_line(end)});
        citation = cbeta_citation(&stem_from(&doc.path), &from, Some(&to)).unwrap_or(citation);
    } else if is_print_source(&doc.source) {
        let line_of =
            |m: &Option<(usize, String)>| m.as_ref().and_then(|(_, s)| s.parse::<usize>().ok());
        let (line, line_end) = (line_of(&first), line_of(&last));
        if let (Some(corpus), Some(b)) = (print_corpus::corpus(&doc.source), &doc.biblio) {
            let b = corpus.bibliography_at(&corpus.tei_root(), &b.volume, &b.page, line);
            result["location"] = json!({"volume":b.volume,"page":b.page,"imageNumber":b.image_number,"printedPage":b.printed_page,"lineNumber":line,"lineEnd":line_end});
            citation = b.citation;
        }
    } else {
        let starts = std::iter::once(0)
            .chain(doc.xml.match_indices('\n').map(|(p, _)| p + 1))
            .collect::<Vec<_>>();
        let lines = PrefixCounts::at_lines(&doc, &starts);
        let at = |count| lines.last_within(count).map_or(1, |i| i + 1);
        let (from, to) = (at(start_count), at(end_count));
        result["location"] = json!({"lineNumber":from,"lineEnd":to});
        if let Some(article) = Article::parse(&doc.xml) {
            let page = article.printed(from, to);
            citation = article.citation(page.as_deref());
            result["location"]["printedPage"] = json!(page);
        }
    }
    mark_mismatch(&mut result, &doc.source, lb, line);
    result["citation"] = json!(citation);
    result["preferredCitation"] = json!(citation);
    Ok(result)
}

fn preview(raw: &str, cjk: bool) -> String {
    if cjk {
        return truncate_chars(&strip_xml_tags(raw), 160);
    }
    let mut text = String::new();
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 160)
}

/// 検索結果の1件を、位置と前後の文、読むための命令で示す。
fn render_hit(h: &Value, source: &str) -> String {
    let mut out = format!(
        "{}  {}\n",
        h["file_id"].as_str().unwrap_or(""),
        h["title"].as_str().unwrap_or("")
    );
    for m in h["matches"].as_array().into_iter().flatten() {
        let lb = m["lb"].as_str().map(|lb| {
            m["lb_end"]
                .as_str()
                .filter(|end| *end != lb)
                .map_or_else(|| lb.to_string(), |end| format!("{lb}-{end}"))
        });
        let line = m["line_number"].as_u64().map(|n| format!("L{n}"));
        let page = m["printedPage"].as_str().map(|p| format!("p.{p}"));
        let kind = m["matchedIn"].as_str().map(|k| format!("[{k}]"));
        let at: Vec<String> = [lb, line, page, kind].into_iter().flatten().collect();
        out.push_str(&format!(
            "  {} | {}\n",
            at.join(" "),
            preview(m["context"].as_str().unwrap_or(""), is_cjk_source(source))
        ));
    }
    out.push_str(&format!("  fetch: {}\n", render_action(&h["nextAction"])));
    out
}

fn render_action(action: &Value) -> String {
    action["command"]
        .as_str()
        .map_or_else(|| action.to_string(), str::to_owned)
}

/// 件数の内訳と、引き方についての注記。
pub fn render_detail(g: &Value) -> String {
    let mut out = String::new();
    for (key, label) in [("divisions", "by division"), ("eras", "by era")] {
        let list: Vec<String> = g[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| format!("{} {}", f["name"].as_str().unwrap_or(""), f["files"]))
            .collect();
        if !list.is_empty() {
            out.push_str(&format!("{label}: {}\n", list.join(", ")));
        }
    }
    if g["ignoredDiacritics"] == true {
        out.push_str("note: no exact spelling found; diacritics were ignored\n");
    }
    out
}

/// `closest` の中身。
pub fn render_closest(groups: &Value) -> String {
    let mut out = String::new();
    for g in groups.as_array().into_iter().flatten() {
        let source = g["source"].as_str().unwrap_or("");
        let how = match g["matchMode"].as_str() {
            Some("near") => "words close together",
            Some("same-text") => "words in the same text",
            _ => "similar wording",
        };
        let hits = g["results"].as_array().map_or(&[][..], Vec::as_slice);
        if !hits.is_empty() {
            out.push_str(&format!("# closest in {source} ({how})\n"));
        }
        for h in hits {
            if let Some(s) = h["similarity"].as_f64() {
                out.push_str(&format!("{:.0}% ", s * 100.0));
            }
            out.push_str(&render_hit(h, source));
        }
        out.push_str(&render_attested(&g["attested"], source));
    }
    out
}

fn render_attested(parts: &Value, source: &str) -> String {
    let list: Vec<String> = parts
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| format!("{} ({})", a["text"].as_str().unwrap_or(""), a["count"]))
        .collect();
    if list.is_empty() {
        String::new()
    } else {
        format!("# attested parts in {source}: {}\n", list.join(", "))
    }
}

pub fn render(value: &Value) -> String {
    if let Some(passages) = value["passages"].as_array() {
        let mut out = String::new();
        if passages.is_empty() {
            out.push_str("No source or parallel passage found.\n");
        }
        let oldest = value.get("oldest");
        for (p, is_oldest) in passages
            .iter()
            .map(|p| (p, false))
            .chain(oldest.map(|p| (p, true)))
        {
            if is_oldest {
                out.push_str("Oldest close match:\n");
            }
            let source = p["source"].as_str().unwrap_or("");
            out.push_str(&format!(
                "{:.0}%  {}\n",
                p["similarity"].as_f64().unwrap_or(0.0) * 100.0,
                [Some(source), p["era"].as_str()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("  "),
            ));
            out.push_str(&render_hit(p, source));
            out.push_str(&format!(
                "  covers: {}\n\n",
                p["queryPart"].as_str().unwrap_or("")
            ));
        }
        out.push_str(&render_attested(&value["attested"], "local corpora"));
        return out;
    }
    if let Some(batch) = value["batchResults"].as_array() {
        let mut out = format!(
            "# batch-search ({} queries, source: {})\n",
            batch.len(),
            value["source"].as_str().unwrap_or("local")
        );
        for (i, item) in batch.iter().enumerate() {
            let q = item["query"].as_str().unwrap_or("");
            if item.get("corpora").is_some() {
                out.push_str(&format!("\n## [{}] {}\n{}", i + 1, q, render(item)));
            } else {
                let total = item["totalFilesMatched"].as_u64().unwrap_or(0);
                out.push_str(&format!(
                    "\n## [{}] {}  ({} matching files)\n",
                    i + 1,
                    q,
                    total
                ));
                if let Some(error) = item["error"].as_str() {
                    out.push_str(&format!("error: {error}\n"));
                }
                let source = item["source"].as_str().unwrap_or("");
                for h in item["results"].as_array().into_iter().flatten() {
                    out.push_str(&render_hit(h, source));
                }
                out.push_str(&render_closest(&item["closest"]));
            }
        }
        return out;
    }
    if let Some(sections) = value["sections"].as_array() {
        let mut out = format!(
            "# outline {}  {}  ({} sections, {} chars, {} lines)\n",
            value["matchedId"].as_str().unwrap_or(""),
            value["title"].as_str().unwrap_or(""),
            sections.len(),
            value["totalChars"].as_u64().unwrap_or(0),
            value["totalLines"].as_u64().unwrap_or(0),
        );
        if let Some(focus) = value["queryFocus"].as_str() {
            out.push_str(&format!(
                "# focus: '{}' ({} hits across sections)\n",
                focus,
                value["totalQueryHits"].as_u64().unwrap_or(0)
            ));
        }
        for s in sections {
            let level = s["level"].as_u64().unwrap_or(1) as usize;
            let indent = "  ".repeat(level.saturating_sub(1));
            let loc = s["lb"]
                .as_str()
                .map(|lb| format!("lb {lb}"))
                .or_else(|| s["pageId"].as_str().map(str::to_owned))
                .or_else(|| s["lineNumber"].as_u64().map(|n| format!("L{n}")))
                .unwrap_or_default();
            let hits_tag = s["queryHits"]
                .as_u64()
                .filter(|&h| h > 0)
                .map(|h| format!("  [{h} hits]"))
                .unwrap_or_default();
            out.push_str(&format!(
                "{indent}- [{}] ({}) {}{}\n",
                s["kind"].as_str().unwrap_or("sec"),
                loc,
                s["title"].as_str().unwrap_or(""),
                hits_tag
            ));
            if let Some(cmd) = s["nextAction"]["command"].as_str() {
                if s["queryHits"].as_u64().is_none_or(|h| h > 0) {
                    out.push_str(&format!("{indent}    fetch: {cmd}\n"));
                }
            }
        }
        return out;
    }
    if let Some(groups) = value["corpora"].as_array() {
        let mut out = String::new();
        for g in groups {
            out.push_str(&format!(
                "# {}: {} matching files\n",
                g["source"].as_str().unwrap_or(""),
                g["totalFilesMatched"]
            ));
            out.push_str(&render_detail(g));
            let source = g["source"].as_str().unwrap_or("");
            for h in g["results"].as_array().into_iter().flatten() {
                out.push_str(&render_hit(h, source));
            }
            if !g["nextAction"].is_null() {
                out.push_str(&format!("continue: {}\n", render_action(&g["nextAction"])));
            }
        }
        out.push_str(&render_closest(&value["closest"]));
        for g in value["skipped"].as_array().into_iter().flatten() {
            out.push_str(&format!("skipped {}: {}\n", g["source"], g["reason"]));
        }
        if value["nextActions"].is_array() {
            out.push_str("Online corpora are searched separately (SAT / Jozen / Tibetan):\n");
        }
        for action in value["nextActions"].as_array().into_iter().flatten() {
            out.push_str(&format!(
                "  {}\n",
                action["command"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| action.to_string())
            ));
        }
        return out;
    }
    if let Some(items) = value["results"].as_array() {
        return items
            .iter()
            .map(|v| {
                let img_line = if v["imageAvailable"].as_bool() == Some(true) {
                    v["imagePath"]
                        .as_str()
                        .map(|p| format!("# image: {p}\n"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                format!(
                    "# {}  {}\n{}{}\n{}",
                    v["id"].as_str().unwrap_or(""),
                    v["preferredCitation"].as_str().unwrap_or(""),
                    img_line,
                    v["text"].as_str().or(v["error"].as_str()).unwrap_or(""),
                    v.get("nextAction")
                        .map(|a| format!(
                            "continue: {}\n",
                            a["command"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| a.to_string())
                        ))
                        .unwrap_or_default()
                )
            })
            .collect();
    }
    serde_json::to_string_pretty(value).unwrap()
}

pub fn response(id: Value, value: Result<Value, String>) -> Value {
    match value {
        Ok(mut value) => {
            let tool = if value.get("quote").is_some() {
                "verify"
            } else if value.get("batchResults").is_some() {
                "batch_search"
            } else if value.get("sections").is_some() {
                "outline"
            } else if value.get("corpora").is_some() {
                "search"
            } else {
                "fetch"
            };
            value["tool"] = json!(tool);
            if value.get("status").is_none() {
                value["status"] = json!("ok");
            }
            let text = render(&value);
            let mut structured = value.clone();
            if structured.get("text").is_none() {
                structured["text"] = json!(text);
            }
            json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"_meta":value,"structuredContent":structured}})
        }
        Err(e) => {
            json!({"jsonrpc":"2.0","id":id,"result":{"isError":true,"content":[{"type":"text","text":e}],"_meta":{"error":e},"structuredContent":{"status":"error","error":e}}})
        }
    }
}

/// `resolve` の候補のうち、活字叢書の作品 ID・頁 ID と一致するもの。
pub fn resolve_print_ids(
    query: &str,
    sources: &[String],
    prefer_source: Option<&str>,
) -> Vec<(f32, Value)> {
    let q: String = query.split_whitespace().collect();
    let Some(corpus) = print_corpus::corpus_for_id(&q) else {
        return Vec::new();
    };
    if !sources.iter().any(|s| s == corpus.source) {
        return Vec::new();
    }
    let mut cand = if corpus.is_work_id(&q) {
        match corpus.catalog().work(&q) {
            Some(work) => work_candidate(corpus, work, 1.0, "work-catalog"),
            None => return Vec::new(),
        }
    } else {
        let Some((volume, page)) = corpus.parse_page_id(&q) else {
            return Vec::new();
        };
        let page = format!("{page:03}");
        let id = corpus.page_id(&volume, &page);
        json!({
            "source": corpus.source,
            "id": id,
            "title": corpus.bibliography(&volume, &page).citation,
            "score": 1.0,
            "fetch": {"tool": corpus.tool("fetch"), "args": {"id": id}},
        })
    };
    cand["resolvedBy"] = json!("direct-id");
    vec![(1.20 + prefer_bias(corpus.source, prefer_source), cand)]
}

/// `resolve` の候補のうち、活字叢書の書名・著者、または巻・頁の表示に当たるもの。
pub fn resolve_print_titles(
    query: &str,
    sources: &[String],
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, Value)> {
    let mut out = Vec::new();
    for corpus in print_corpus::PRINT_CORPORA {
        if !sources.iter().any(|s| s == corpus.source) {
            continue;
        }
        let bias = prefer_bias(corpus.source, prefer_source);
        let catalog = corpus.catalog();
        for (score, hit) in corpus.title_search(query, limit_per_source) {
            if score < min_score {
                continue;
            }
            out.push(match catalog.work(&hit.id) {
                // 作品は頁の見出しより先に出す。
                Some(work) => (
                    score + 0.05 + bias,
                    work_candidate(corpus, work, score, "work-catalog"),
                ),
                None => (
                    score + bias,
                    json!({
                        "source": corpus.source,
                        "id": hit.id,
                        "title": hit.title,
                        "score": score,
                        "path": hit.path,
                        "fetch": {"tool": corpus.tool("fetch"), "args": {"id": hit.id}},
                        "resolvedBy": "title-index"
                    }),
                ),
            });
        }
    }
    out
}

fn prefer_bias(source: &str, prefer_source: Option<&str>) -> f32 {
    if prefer_source == Some(source) {
        0.02
    } else {
        0.0
    }
}

fn work_candidate(
    corpus: &print_corpus::PrintCorpus,
    work: &ShinzenWorkEntry,
    score: f32,
    resolved_by: &str,
) -> Value {
    let mut v = json!({
        "source": corpus.source,
        "id": work.id,
        "title": work.title,
        "author": work.author,
        "score": score,
        "rangeCitation": work.range.citation,
        "confidence": work.confidence,
        "resolvedBy": resolved_by
    });
    if shinzen_work_start_fetch_id(work).is_some() {
        v["fetch"] =
            json!({"tool": corpus.tool("fetch"), "args": {"id": work.id, "maxChars": 2000}});
    } else {
        v["note"] = json!("page range unresolved; work is citable but has no fetchable pages");
        v["next"] = json!({"tool": corpus.tool("search"), "args": {"query": work.title}});
    }
    v
}

/// Drop fetch advice for syntactically recognized but absent direct IDs.
pub fn check_direct_candidate(candidate: &mut Value) {
    if candidate["resolvedBy"] != "direct-id" {
        return;
    }
    let source = candidate["source"].as_str().unwrap_or("");
    let id = candidate["id"].as_str().unwrap_or("");
    if !LOCAL_SOURCES.contains(&source) {
        return;
    }
    let available = match print_corpus::corpus(source) {
        Some(corpus) if corpus.is_work_id(id) => corpus
            .catalog()
            .work(id)
            .and_then(shinzen_work_start_fetch_id)
            .is_some_and(|id| corpus.page_path(id).is_some()),
        _ => local_path(source, id).is_some(),
    };
    if !available {
        let next = action("title_search", json!({"source":source,"query":id}));
        candidate.as_object_mut().unwrap().remove("fetch");
        candidate["resolvedBy"] = json!("unavailable-id");
        candidate["score"] = json!(0);
        candidate["note"] =
            json!("ID is not installed locally; search by title or install the corpus.");
        candidate["next"] = next;
    }
}

pub fn cbeta_recovery(id: &str) -> Value {
    static NUM_RE: OnceLock<regex::Regex> = OnceLock::new();
    let number = NUM_RE.get_or_init(|| regex::Regex::new(r"(?i)^([A-Z]+)(?:\d+n)?(\d+)").unwrap());
    let mut candidates = Vec::new();
    if let Some(cap) = number.captures(id) {
        let canon = &cap[1];
        let n = cap[2].parse::<u32>().ok();
        for path in collect_xml_paths(&cbeta_root(), |_, name| name.ends_with(".xml")) {
            let stem = stem_from(&path);
            if let Some(other) = number.captures(&stem) {
                if other[1].eq_ignore_ascii_case(canon) && other[2].parse::<u32>().ok() == n {
                    candidates.push(stem);
                }
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    candidates.truncate(10);
    json!({"candidates":candidates,"nextActions":[action("resolve",json!({"query":id})),action("cbeta_title_search",json!({"query":id}))]})
}

fn decode_xml_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 3 && bytes[..3] == [0xEF, 0xBB, 0xBF] {
        return String::from_utf8_lossy(&bytes[3..]).to_string();
    }
    if bytes.len() >= 2 && bytes[..2] == [0xFE, 0xFF] {
        let (cow, _, _) = encoding_rs::UTF_16BE.decode(bytes);
        return cow.into_owned();
    }
    if bytes.len() >= 2 && bytes[..2] == [0xFF, 0xFE] {
        let (cow, _, _) = encoding_rs::UTF_16LE.decode(bytes);
        return cow.into_owned();
    }
    // UTF-32 BOM cases omitted; extremely rare for XML and not directly supported here.
    let sniff_len = std::cmp::min(512, bytes.len());
    let head = &bytes[..sniff_len];
    if let Some(enc) = sniff_xml_encoding(head) {
        if let Some(encod) = encoding_rs::Encoding::for_label(enc.as_bytes()) {
            let (cow, _, _) = encod.decode(bytes);
            return cow.into_owned();
        }
    }
    match String::from_utf8(bytes.to_vec()) {
        Ok(s) => s,
        Err(_) => {
            let (cow, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
            cow.into_owned()
        }
    }
}

fn sniff_xml_encoding(head: &[u8]) -> Option<String> {
    let lower: Vec<u8> = head.iter().map(|b| b.to_ascii_lowercase()).collect();
    if let Some(pos) = lower.windows(8).position(|w| w == b"encoding") {
        let rest = &lower[pos + 8..];
        let rest_orig = &head[pos + 8..];
        let mut i = 0usize;
        while i < rest.len() && (rest[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if i < rest.len() && rest[i] == b'=' {
            i += 1;
        }
        while i < rest.len() && (rest[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        if i < rest.len() && (rest[i] == b'"' || rest[i] == b'\'') {
            let quote = rest[i];
            i += 1;
            let mut j = i;
            while j < rest.len() && rest[j] != quote {
                j += 1;
            }
            if j <= rest_orig.len() {
                let val = &rest_orig[i..j];
                return Some(String::from_utf8_lossy(val).trim().to_string());
            }
        }
    }
    None
}

//

//

//

//

//

//

//

//

//

//

//

//

/// Apply one ranking and identity policy to both resolve frontends.
pub fn rank_resolve_candidates(candidates: &mut Vec<(f32, Value)>, query: &str) {
    let nq = normalized(query);
    for (score, candidate) in candidates.iter_mut() {
        let resolved = candidate["resolvedBy"].as_str().unwrap_or("");
        let title = candidate["title"].as_str().unwrap_or("");
        let nt = normalized(title);
        let tier = if resolved == "unavailable-id" {
            0
        } else if resolved == "direct-id" {
            4
        } else if matches!(resolved, "common-name" | "alias" | "crosswalk") {
            3
        } else if !nq.is_empty() && nt == nq {
            2
        } else if !nq.is_empty() && nt.contains(&nq) {
            1
        } else {
            0
        };
        // Preserve the original score's order within each tier while allocating
        // disjoint intervals to the tiers and keeping the displayed value <= 1.
        let raw = if score.is_finite() {
            score.max(0.0)
        } else {
            0.0
        };
        *score = (tier as f32 + raw / (1.0 + raw)) / 5.0;
        candidate["score"] = json!(*score);
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut seen = std::collections::HashSet::new();
    candidates.retain_mut(|(_, candidate)| {
        let source = candidate["source"].as_str().unwrap_or("").to_string();
        let id = candidate["id"].as_str().unwrap_or("").to_string();
        if source.is_empty() || id.is_empty() {
            return false;
        }
        let path = if source == "cbeta" {
            resolve_cbeta_path_direct(&id).filter(|p| p.is_file())
        } else {
            None
        };
        if let Some(path) = &path {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                candidate["id"] = json!(stem);
                if candidate.pointer("/fetch/args/id").is_some() {
                    candidate["fetch"]["args"]["id"] = json!(stem);
                }
            }
        }
        let key = path.map(|p| p.to_string_lossy().into_owned()).unwrap_or(id);
        seen.insert((source, key))
    });
}

/// Render already-parsed online hits without requiring clients to inspect metadata.
pub fn online_search_text(
    source: &str,
    hits: &[Value],
    total: usize,
    offset: usize,
    page: usize,
) -> String {
    let mut out = format!("{total} results\n");
    static TAGS_RE: OnceLock<regex::Regex> = OnceLock::new();
    let tags = TAGS_RE.get_or_init(|| regex::Regex::new(r"<[^>]*>").unwrap());
    for (i, hit) in hits.iter().enumerate() {
        let field = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| hit.get(*key).and_then(Value::as_str))
                .unwrap_or("")
        };
        let id = if source == "sat" {
            field(&["startid", "useid"])
        } else {
            field(&["lineno"])
        };
        let title = field(&["fascnm", "title"]);
        let volume = field(&["fascnum", "author"]);
        let raw = field(&["snippet", "body"]);
        let plain = tags.replace_all(raw, "");
        let excerpt: String = plain.chars().take(100).collect();
        out.push_str(&format!(
            "{}. {}: {}  {} {}\n   {}\n",
            offset + i + 1,
            if source == "sat" { "useid" } else { "lineno" },
            id,
            title,
            volume,
            excerpt
        ));
    }
    if source == "sat" {
        out.push_str(&format!("Continue: offs={}\n", offset + hits.len()));
    } else {
        out.push_str(&format!("Continue: page={}\n", page + 1));
    }
    out
}

#[cfg(test)]
mod response_regressions {
    use super::*;

    #[test]
    fn online_hits_include_identifiers_excerpt_and_pagination() {
        let sat = online_search_text(
            "sat",
            &[
                json!({"startid":"2190_,56,0179c06","fascnm":"法華經開題","body":"<em>六大</em>無礙"}),
            ],
            109,
            0,
            1,
        );
        assert!(
            sat.contains("2190_,56,0179c06") && sat.contains("六大無礙") && sat.contains("offs=1")
        );
        assert!(!sat.contains("<em>"));
        let jozen = online_search_text(
            "jozen",
            &[json!({"lineno":"123", "title":"題", "snippet":"<b>念仏</b>"})],
            10,
            0,
            1,
        );
        assert!(jozen.contains("123") && jozen.contains("念仏") && jozen.contains("page=2"));
    }

    #[test]
    fn common_names_rank_above_commentaries() {
        for (query, expected) in [
            ("法華経", "T09n0262"),
            ("理趣経", "T08n0243"),
            ("大日経", "T18n0848"),
        ] {
            let common = crate::common_titles::common_title_matches(query)[0];
            let mut values = vec![
                (
                    1.02,
                    json!({"source":"cbeta","id":"commentary","title":format!("{query}註"),"resolvedBy":"title-index"}),
                ),
                (
                    1.15,
                    json!({"source":"cbeta","id":common.id,"title":common.title,"resolvedBy":"common-name"}),
                ),
            ];
            rank_resolve_candidates(&mut values, query);
            assert_eq!(values[0].1["id"], expected, "{query}");
            assert!(
                values[0].1["score"].as_f64().unwrap() >= values[1].1["score"].as_f64().unwrap()
            );
        }
    }

    #[test]
    fn resolve_tiers_and_original_scores_are_consistent() {
        let mut values = vec![
            (
                0.1,
                json!({"source":"x","id":"direct","resolvedBy":"direct-id"}),
            ),
            (
                0.1,
                json!({"source":"x","id":"alias","title":"別題","resolvedBy":"alias"}),
            ),
            (1.8, json!({"source":"x","id":"exact","title":"法華經"})),
            (
                1.7,
                json!({"source":"x","id":"contains","title":"正法華經"}),
            ),
            (1.9, json!({"source":"x","id":"other","title":"種種雜呪經"})),
            (
                1.6,
                json!({"source":"x","id":"contains2","title":"法華經疏"}),
            ),
        ];
        rank_resolve_candidates(&mut values, "法華経");
        let ids: Vec<_> = values.iter().map(|x| x.1["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            ["direct", "alias", "exact", "contains", "contains2", "other"]
        );
        let scores: Vec<_> = values
            .iter()
            .map(|x| x.1["score"].as_f64().unwrap())
            .collect();
        assert!(scores.windows(2).all(|x| x[0] >= x[1]));
        assert!(scores.iter().all(|&score| (0.0..=1.0).contains(&score)));
    }

    #[test]
    fn resolve_prioritizes_title_match_and_displays_sorted_scores() {
        let mut values = vec![
            (
                1.02,
                json!({"source":"cbeta","id":"x","title":"種種雜呪經","score":1.02}),
            ),
            (
                0.8,
                json!({"source":"cbeta","id":"y","title":"正法華經","score":0.8}),
            ),
        ];
        rank_resolve_candidates(&mut values, "法華経");
        assert_eq!(values[0].1["id"], "y");
        assert!(values[0].1["score"].as_f64().unwrap() >= values[1].1["score"].as_f64().unwrap());
        assert!(values[0].1["score"].as_f64().unwrap() <= 1.0);
    }

    #[test]
    fn cbeta_and_plain_outline_extract_sections_and_query_focus() {
        let xml = concat!(
            "<TEI><teiHeader><title level=\"m\">金剛般若波羅蜜經</title></teiHeader><text><body>\n",
            "<lb n=\"0748c15\"/><cb:juan fun=\"open\" n=\"001\"/>\n",
            "<lb n=\"0748c16\"/><cb:mulu level=\"1\" type=\"分\">法會因由分第一</cb:mulu><head>法會因由分第一</head>\n",
            "<lb n=\"0748c17\"/>如是我聞。\n",
            "<lb n=\"0749c20\"/><cb:mulu level=\"1\" type=\"分\">莊嚴淨土分第十</cb:mulu>\n",
            "<lb n=\"0749c22\"/>應無所住而生其心。\n",
            "</body></text></TEI>\n",
        );
        let secs = extract_cbeta_outline_sections(xml, 2);
        assert_eq!(secs.len(), 3); // juan + 2 mulu (duplicate <head> deduplicated!)
        assert_eq!(secs[1].title, "法會因由分第一");
        assert_eq!(secs[1].lb.as_deref(), Some("0748c16"));
        assert_eq!(secs[2].title, "莊嚴淨土分第十");
        let hits_sec1 =
            count_focus_hits(&xml[secs[1].byte_off..secs[2].byte_off], "応無所住", true);
        let hits_sec2 = count_focus_hits(&xml[secs[2].byte_off..], "応無所住", true);
        assert_eq!(hits_sec1, 0);
        assert_eq!(hits_sec2, 1);

        let md = "# Intro\nHello\n## Yoga\ncittavrttinirodha\n### Deep\nmore\n";
        let md_secs = extract_plain_outline_sections(md, 2);
        assert_eq!(md_secs.len(), 2);
        assert_eq!(md_secs[0].title, "Intro");
        assert_eq!(md_secs[1].title, "Yoga");
    }
}

/// Runnable context fetch shared by cross-corpus and corpus-specific CLI search output.
pub fn search_fetch_command(
    command: &str,
    id: &str,
    lb: Option<&str>,
    line: Option<usize>,
    before: usize,
    after: usize,
) -> String {
    let quote = |s: &str| {
        if s.chars()
            .all(|c| c.is_alphanumeric() || "_./:@-".contains(c))
        {
            s.to_string()
        } else {
            format!("'{}'", s.replace('\'', "'\\''"))
        }
    };
    let mut out = format!("buddha {} --id {}", command, quote(id));
    if let Some(lb) = lb {
        out.push_str(&format!(" --lb {}", quote(lb)));
    } else if let Some(line) = line {
        out.push_str(&format!(" --line-number {line}"));
    }
    out.push_str(&format!(
        " --context-before {before} --context-after {after} --text"
    ));
    out
}
