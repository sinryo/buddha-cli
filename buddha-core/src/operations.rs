//! Local cross-corpus operations shared by CLI and MCP. Never builds indexes or writes data.
use crate::{path_resolver::*, text_utils::*, *};
use serde_json::{json, Value};

pub const LOCAL_SOURCES: &[&str] = &[
    "cbeta",
    "tipitaka",
    "gretil",
    "sarit",
    "muktabodha",
    "shinzen",
    "shoku_shinzen",
    "research",
];

pub fn root(source: &str) -> Option<PathBuf> {
    Some(match source {
        "cbeta" => cbeta_root(),
        "tipitaka" => tipitaka_root(),
        "gretil" => gretil_root(),
        "sarit" => sarit_root(),
        "muktabodha" => muktabodha_root(),
        "shinzen" => shinzen_kunten_tei_root(),
        "shoku_shinzen" => shoku_shinzen_kunten_tei_root(),
        "research" => research_root(),
        _ => return None,
    })
}

pub fn local_path(source: &str, id: &str) -> Option<PathBuf> {
    match source {
        "cbeta" => resolve_cbeta_path_direct(id),
        "tipitaka" => resolve_tipitaka_path_direct(id),
        "gretil" => resolve_gretil_path_direct(id),
        "sarit" => resolve_sarit_path_direct(id),
        "muktabodha" => resolve_muktabodha_path_direct(id),
        "shinzen" => resolve_shinzen_path_direct(id),
        "shoku_shinzen" => resolve_shoku_shinzen_path_direct(id),
        "research" => resolve_research_path_direct(id),
        _ => None,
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

pub fn search_all(
    query: &str,
    explicit_all: bool,
    max_results: usize,
    offset: usize,
    loose: bool,
    max_matches: usize,
) -> Value {
    let han = query
        .chars()
        .any(|c| matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x3134f));
    let latin = query
        .chars()
        .any(|c| matches!(c as u32, 0x0041..=0x024f | 0x1e00..=0x1eff) && c.is_alphabetic());
    let selected: Vec<_> = LOCAL_SOURCES
        .iter()
        .copied()
        .filter(|s| {
            explicit_all
                || (!han && !latin)
                || (han && matches!(*s, "cbeta" | "shinzen" | "shoku_shinzen"))
                || (latin && !matches!(*s, "cbeta" | "shinzen" | "shoku_shinzen"))
        })
        .collect();
    let groups: Vec<Value> = selected.par_iter().map(|source| {
        let path = root(source).unwrap();
        if !path.is_dir() { return json!({"source":source,"status":"skipped","reason":"Local corpus is not installed"}); }
        let cjk = matches!(*source,"cbeta"|"shinzen"|"shoku_shinzen");
        let pattern = if cjk { phrase_regex_literal(query, XML_PHRASE_GAP).unwrap_or_else(||query.into()) } else { indic_query_pattern(query,loose) };
        let page_limit = max_results.min(3);
        let (mut page_hits, total) = match *source {
            "cbeta" => cbeta_grep_ordered_page(&path, &pattern, offset, page_limit, max_matches, GrepOrder::Canon),
            _ => {
                let hits = match *source {
                    "tipitaka" => tipitaka_grep(&path, &pattern, usize::MAX, max_matches),
                    "gretil" => gretil_grep(&path, &pattern, usize::MAX, max_matches),
                    "sarit" => sarit_grep(&path, &pattern, usize::MAX, max_matches),
                    "muktabodha" => muktabodha_grep(&path, &pattern, usize::MAX, max_matches),
                    "shinzen" => shinzen_grep(&path, query, usize::MAX, max_matches),
                    "shoku_shinzen" => shoku_shinzen_grep(&path, query, usize::MAX, max_matches),
                    "research" => research_grep(&path, &pattern, None, usize::MAX, max_matches),
                    _ => unreachable!(),
                };
                let total = hits.len();
                let page: Vec<GrepResult> = hits.into_iter().skip(offset).take(page_limit).collect();
                (page, total)
            }
        };
        if !page_hits.is_empty() && matches!(*source, "shinzen" | "shoku_shinzen") {
            if let Some(catalog) = catalog(source) {
                apply_shinzen_work_titles(&mut page_hits, &catalog, *source == "shoku_shinzen");
            }
        }
        let results: Vec<Value> = page_hits.iter().map(|hit| {
            let mut v = serde_json::to_value(hit).unwrap();
            let mut args = json!({"source":source,"id":hit.file_id,"contextBefore":2,"contextAfter":5});
            if let Some(m) = hit.matches.iter().find(|m| m.section.as_deref() != Some("apparatus")) {
                if let Some(lb) = &m.lb { args["lb"]=json!(lb); }
                else if let Some(n) = m.line_number { args["lineNumber"]=json!(n); }
            }
            v["nextAction"]=action("fetch",args); v
        }).collect();
        json!({"source":source,"status":"ok","totalFilesMatched":total,"results":results,"nextAction":action("search",json!({"source":source,"query":query,"loose":loose}))})
    }).collect();
    let mut remaining = max_results;
    let mut corpora = Vec::new();
    let mut skipped = Vec::new();
    for mut group in groups {
        if group["status"] == "skipped" {
            skipped.push(group);
            continue;
        }
        let results = group["results"].as_array_mut().unwrap();
        results.truncate(remaining);
        remaining -= results.len();
        let shown = results.len();
        if offset + shown < group["totalFilesMatched"].as_u64().unwrap_or(0) as usize {
            group["nextAction"]["args"]["offset"] = json!(offset + shown);
            group["nextAction"]["args"]["maxResults"] = json!(shown.max(1));
            group["nextAction"]["args"]["maxMatchesPerFile"] = json!(max_matches);
        } else {
            group.as_object_mut().unwrap().remove("nextAction");
        }
        corpora.push(group);
    }
    json!({"query":query,"corpora":corpora,"skipped":skipped,"nextActions":[action("search",json!({"source":"sat","query":query})),action("search",json!({"source":"jozen","query":query})),action("tibetan_search",json!({"query":query}))],"note":"Online corpora are searched separately (SAT / Jozen / Tibetan):"})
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
        if norm.is_empty() || norm == "all" || norm == "local" {
            None
        } else {
            Some(norm)
        }
    });
    let explicit_all = source.is_some_and(|s| s.eq_ignore_ascii_case("all"));

    let items: Vec<Value> = queries
        .par_iter()
        .map(|query| {
            if let Some(ref src) = single_source {
                let Some(path) = root(src) else {
                    return json!({"query":query,"source":src,"status":"error","error":format!("Unknown local source: {src}")});
                };
                if !path.is_dir() {
                    return json!({"query":query,"source":src,"status":"skipped","reason":"Local corpus is not installed","totalFilesMatched":0,"results":[]});
                }
                let cjk = matches!(src.as_str(), "cbeta" | "shinzen" | "shoku_shinzen");
                let pattern = if cjk {
                    phrase_regex_literal(query, XML_PHRASE_GAP).unwrap_or_else(|| query.clone())
                } else {
                    indic_query_pattern(query, loose)
                };
                let (mut page_hits, total) = match src.as_str() {
                    "cbeta" => cbeta_grep_ordered_page(
                        &path,
                        &pattern,
                        0,
                        max_results,
                        max_matches_per_file,
                        GrepOrder::Canon,
                    ),
                    _ => {
                        let hits = match src.as_str() {
                            "tipitaka" => {
                                tipitaka_grep(&path, &pattern, usize::MAX, max_matches_per_file)
                            }
                            "gretil" => {
                                gretil_grep(&path, &pattern, usize::MAX, max_matches_per_file)
                            }
                            "sarit" => {
                                sarit_grep(&path, &pattern, usize::MAX, max_matches_per_file)
                            }
                            "muktabodha" => {
                                muktabodha_grep(&path, &pattern, usize::MAX, max_matches_per_file)
                            }
                            "shinzen" => {
                                shinzen_grep(&path, query, usize::MAX, max_matches_per_file)
                            }
                            "shoku_shinzen" => {
                                shoku_shinzen_grep(&path, query, usize::MAX, max_matches_per_file)
                            }
                            "research" => research_grep(
                                &path,
                                &pattern,
                                None,
                                usize::MAX,
                                max_matches_per_file,
                            ),
                            _ => Vec::new(),
                        };
                        let total = hits.len();
                        let page = hits.into_iter().take(max_results).collect();
                        (page, total)
                    }
                };
                if !page_hits.is_empty() && matches!(src.as_str(), "shinzen" | "shoku_shinzen") {
                    if let Some(cat) = catalog(src) {
                        apply_shinzen_work_titles(&mut page_hits, &cat, src == "shoku_shinzen");
                    }
                }
                let results: Vec<Value> = page_hits
                    .iter()
                    .map(|hit| {
                        let mut v = serde_json::to_value(hit).unwrap();
                        let mut args = json!({"source":src,"id":hit.file_id,"contextBefore":2,"contextAfter":5});
                        if let Some(m) = hit
                            .matches
                            .iter()
                            .find(|m| m.section.as_deref() != Some("apparatus"))
                        {
                            if let Some(lb) = &m.lb {
                                args["lb"] = json!(lb);
                            } else if let Some(n) = m.line_number {
                                args["lineNumber"] = json!(n);
                            }
                        }
                        v["nextAction"] = action("fetch", args);
                        v
                    })
                    .collect();
                json!({"query":query,"source":src,"status":"ok","totalFilesMatched":total,"results":results})
            } else {
                search_all(query, explicit_all, max_results, 0, loose, max_matches_per_file)
            }
        })
        .collect();

    json!({
        "batchCount": queries.len(),
        "source": single_source.as_deref().unwrap_or(if explicit_all { "all" } else { "local" }),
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

    // SHINZEN / SHOKU_SHINZEN work IDs (SZW... / SKZW...) map to multi-page ranges in the catalog.
    if matches!(resolved_source.as_str(), "shinzen" | "shoku_shinzen") {
        if let Some(cat) = catalog(&resolved_source) {
            if let Some(work) = find_shinzen_work_by_id(&cat, id) {
                let start_p: usize = work.range.start_page.parse().unwrap_or(1);
                let end_p: usize = work
                    .range
                    .end_page
                    .as_deref()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(start_p);
                let same_vol = work
                    .range
                    .end_volume
                    .as_deref()
                    .is_none_or(|ev| ev == work.range.start_volume);
                let page_count = if same_vol && end_p >= start_p {
                    end_p - start_p + 1
                } else {
                    1
                };
                let step = (page_count / 12).max(1);
                let mut sections = Vec::new();
                if same_vol {
                    let mut p = start_p;
                    let mut idx = 0usize;
                    while p <= end_p {
                        let pid = if resolved_source == "shoku_shinzen" {
                            shoku_shinzen_id(&work.range.start_volume, &format!("{p:03}"))
                        } else {
                            shinzen_id(&work.range.start_volume, &format!("{p:03}"))
                        };
                        sections.push(json!({
                            "index": idx,
                            "kind": "page",
                            "level": 1,
                            "title": format!("第{}巻 p.{:03}", work.range.start_volume, p),
                            "pageId": pid,
                            "nextAction": action("fetch", json!({"source":resolved_source,"id":pid,"contextBefore":2,"contextAfter":10})),
                        }));
                        idx += 1;
                        if p == end_p {
                            break;
                        }
                        p = (p + step).min(end_p);
                    }
                }
                return Ok(json!({
                    "id": work.id,
                    "matchedId": work.id,
                    "source": resolved_source,
                    "title": work.title,
                    "author": work.author,
                    "citation": work.range.citation,
                    "pageCount": page_count,
                    "depth": depth,
                    "sectionCount": sections.len(),
                    "sections": sections,
                }));
            }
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
        "shinzen" | "shoku_shinzen" => {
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
    let is_cjk = matches!(doc.source.as_str(), "cbeta" | "shinzen" | "shoku_shinzen");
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

fn catalog(source: &str) -> Option<ShinzenWorkCatalog> {
    let name = if source == "shinzen" {
        "shinzen-work-catalog.json"
    } else {
        "shoku-shinzen-work-catalog.json"
    };
    fast_search::load_work_catalog_fast(&cache_dir().join(name), SHINZEN_WORK_CATALOG_INDEX_VERSION)
}

fn is_plain_text_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("txt") || e.eq_ignore_ascii_case("md"))
}

struct Document {
    source: String,
    id: String,
    path: PathBuf,
    xml: String,
    text: String,
    citation: String,
    include_notes: bool,
}
fn document(id: &str, source: Option<&str>) -> Result<Document, String> {
    document_with_options(id, source, false)
}
fn document_with_options(
    id: &str,
    source: Option<&str>,
    include_notes: bool,
) -> Result<Document, String> {
    let source = source_for_id(id, source)?;
    if !LOCAL_SOURCES.contains(&source.as_str()) {
        return Err("Only local corpora are supported".into());
    }
    let mut page_id = id.to_string();
    let mut work: Option<ShinzenWorkEntry> = None;
    let cat = if matches!(source.as_str(), "shinzen" | "shoku_shinzen") {
        catalog(&source)
    } else {
        None
    };
    if let Some(cat) = &cat {
        if let Some(entry) = find_shinzen_work_by_id(cat, id) {
            page_id = shinzen_work_start_fetch_id(entry)
                .ok_or("Work has no resolved page range")?
                .into();
            work = Some(entry.clone());
        }
    }
    let path =
        local_path(&source, &page_id).ok_or_else(|| format!("{source} text not found: {id}"))?;
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let xml = decode_xml_bytes(&bytes);
    let text = body_text_opts(
        &source,
        &page_id,
        &xml,
        is_plain_text_path(&path),
        include_notes,
    );
    let citation = if source == "shinzen" {
        let b = resolve_shinzen_bibliography_for_path(&root(&source).unwrap(), &path)
            .ok_or("Invalid page")?;
        if work.is_none() {
            let (v, p) = parse_shinzen_volume_page(&path).unwrap();
            work = cat
                .as_ref()
                .and_then(|c| find_shinzen_work_for_page(c, &v, &p));
        }
        shinzen_preferred_citation(&b, work.as_ref())
    } else if source == "shoku_shinzen" {
        let (v, p) = parse_shinzen_volume_page(&path).ok_or("Invalid page filename")?;
        if work.is_none() {
            let (v, p) = parse_shinzen_volume_page(&path).unwrap();
            work = cat
                .as_ref()
                .and_then(|c| find_shinzen_work_for_page(c, &v, &p));
        }
        shoku_shinzen_preferred_citation(&v, &p, work.as_ref())
    } else {
        page_id.clone()
    };
    Ok(Document {
        source,
        id: page_id,
        path,
        xml,
        text,
        citation,
        include_notes,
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
        "shinzen" | "shoku_shinzen" => extract_shinzen_text(raw),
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
    let doc = document(&id, source)?;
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
    let mut context_raw = None;
    let text = if let Some(n) = line {
        if matches!(doc.source.as_str(), "shinzen" | "shoku_shinzen") {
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
            if doc.source == "shoku_shinzen" {
                let lines = extract_shinzen_lines(&doc.xml);
                let corrected = apply_shoku_page_corrections(
                    &lines,
                    &doc.id,
                    &load_shoku_corrections(&shoku_shinzen_root()),
                );
                lines
                    .iter()
                    .zip(corrected)
                    .filter(|(l, _)| {
                        l.number >= n.saturating_sub(options.context_before)
                            && l.number <= n.saturating_add(options.context_after)
                    })
                    .map(|(l, t)| format!("[{}] {}", l.number, t))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                extract_shinzen_context(&doc.xml, n, options.context_before, options.context_after)
            }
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
    let mut result = json!({"id":id,"status":"ok","source":doc.source,"text":body,"citation":cite,"preferredCitation":cite,"matchedId":doc.id,"sourcePath":doc.path,"totalLength":total,"returnedStart":start,"returnedEnd":end,"truncated":end<total});
    if matches!(doc.source.as_str(), "shinzen" | "shoku_shinzen") {
        let vp = parse_shinzen_volume_page(&doc.path);
        let raw_img = extract_shinzen_graphic_url(&doc.xml);
        let (img_path, img_avail) = resolve_shinzen_page_image(
            raw_img.as_deref(),
            vp.as_ref().map(|(v, _)| v.as_str()),
            vp.as_ref().map(|(_, p)| p.as_str()),
            doc.source == "shoku_shinzen",
        );
        if let Some(img) = img_path {
            result["imagePath"] = json!(img);
        }
        result["imageAvailable"] = json!(img_avail);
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
fn chars(text: &str) -> Vec<(usize, char, char)> {
    let mut out = Vec::new();
    let mut iter = text.char_indices().peekable();
    while let Some((offset, ch)) = iter.next() {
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
        "shinzen" => extract_shinzen_text(xml),
        "shoku_shinzen" => apply_shoku_page_corrections(
            &extract_shinzen_lines(xml),
            id,
            &load_shoku_corrections(&shoku_shinzen_root()),
        )
        .join("\n"),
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

/// Match the display text while ignoring annotated reading aids, as phrase search does.
fn verification_chars(doc: &Document) -> Vec<(usize, char, char)> {
    let original = chars(&doc.text);
    if !matches!(doc.source.as_str(), "shinzen" | "shoku_shinzen") {
        return original;
    }
    static SKIP_RE: OnceLock<regex::Regex> = OnceLock::new();
    let skip = SKIP_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?s)<(?:note|rdg|sic|add|metamark)\b[^>]*>.*?</(?:note|rdg|sic|add|metamark)>",
        )
        .unwrap()
    });
    let clean = skip.replace_all(&doc.xml, "");
    let filtered = body_text(&doc.source, &doc.id, &clean, false);
    let mut cursor = 0;
    let mut out = Vec::new();
    for (_, ch, folded) in chars(&filtered) {
        while cursor < original.len() && original[cursor].1 != ch {
            cursor += 1;
        }
        if cursor == original.len() {
            return original;
        }
        out.push((original[cursor].0, ch, folded));
        cursor += 1;
    }
    out
}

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
    let doc = document_with_options(id, source, include_notes)?;
    let q = chars(quote);
    if q.is_empty() {
        return Err("quote must contain searchable characters".into());
    }
    let t = verification_chars(&doc);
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
        if matches!(doc.source.as_str(), "shinzen" | "shoku_shinzen") {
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
    // Longest common substring, O(body * quote), with bounded auxiliary memory.
    let mut prev = vec![0; q.len() + 1];
    let mut best = (0, 0, 0);
    let mut full_matches = Vec::new();
    for (i, tc) in t.iter().enumerate() {
        let mut cur = vec![0; q.len() + 1];
        for (j, qc) in q.iter().enumerate() {
            if tc.2 == qc.2 {
                cur[j + 1] = prev[j] + 1;
                if cur[j + 1] == q.len() {
                    full_matches.push((q.len(), i + 1, j + 1));
                }
                if cur[j + 1] > best.0 {
                    best = (cur[j + 1], i + 1, j + 1);
                }
            }
        }
        prev = cur;
    }
    let differences = |candidate: &&(usize, usize, usize)| {
        (0..q.len())
            .filter(|k| t[candidate.1 - q.len() + k].1 != q[*k].1)
            .count()
    };
    if let Some(candidate) = full_matches.iter().min_by_key(differences) {
        best = *candidate;
    }
    if let Some((from, to)) = requested {
        if let Some(candidate) = full_matches
            .iter()
            .filter(|(_, end, _)| {
                let n = chars(&doc.text[..t[end - q.len()].0]).len();
                n >= from && n < to
            })
            .min_by_key(differences)
        {
            best = *candidate;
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
    let a = t[start].0;
    let b = if end < t.len() {
        t[end].0
    } else {
        doc.text.len()
    };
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
    let start_count = chars(&doc.text[..a]).len();
    let end_count = chars(&doc.text[..b]).len().saturating_sub(1);
    let markers = lb_markers(&doc.xml);
    let at = |count| {
        let i = markers.partition_point(|(p, _)| prefix_count(&doc, *p) <= count);
        i.checked_sub(1).map(|i| markers[i].clone())
    };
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
    } else if matches!(doc.source.as_str(), "shinzen" | "shoku_shinzen") {
        let (v, p) = parse_shinzen_volume_page(&doc.path).unwrap();
        result["location"] = json!({"volume":v,"page":p,"lineNumber":first.as_ref().and_then(|(_,s)|s.parse::<usize>().ok()),"lineEnd":last.as_ref().and_then(|(_,s)|s.parse::<usize>().ok())});
    } else {
        let starts = std::iter::once(0)
            .chain(doc.xml.match_indices('\n').map(|(p, _)| p + 1))
            .collect::<Vec<_>>();
        let at = |count| {
            starts
                .partition_point(|p| prefix_count(&doc, *p) <= count)
                .max(1)
        };
        result["location"] = json!({"lineNumber":at(start_count),"lineEnd":at(end_count)});
    }
    let loc = &result["location"];
    if lb.is_some_and(|s| loc["lbStart"].as_str() != Some(s))
        || line.is_some_and(|n| loc["lineNumber"].as_u64() != Some(n as u64))
    {
        result["locationMismatch"] = json!(true);
    }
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

pub fn render(value: &Value) -> String {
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
                if let Some(hits) = item["results"].as_array() {
                    for h in hits {
                        out.push_str(&format!(
                            "  {}  {}\n",
                            h["file_id"].as_str().unwrap_or(""),
                            h["title"].as_str().unwrap_or("")
                        ));
                    }
                }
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
            if let Some(hits) = g["results"].as_array() {
                for h in hits {
                    out.push_str(&format!(
                        "{}  {}\n",
                        h["file_id"].as_str().unwrap_or(""),
                        h["title"].as_str().unwrap_or("")
                    ));
                    if let Some(ms) = h["matches"].as_array() {
                        for m in ms {
                            out.push_str(&format!(
                                "  {} {} | {}\n",
                                m["lb"]
                                    .as_str()
                                    .map(|lb| {
                                        let end = m["lb_end"].as_str().filter(|end| *end != lb);
                                        end.map(|end| format!("{lb}-{end}"))
                                            .unwrap_or_else(|| lb.to_string())
                                    })
                                    .unwrap_or_default(),
                                m["line_number"]
                                    .as_u64()
                                    .map(|n| format!("L{n}"))
                                    .unwrap_or_default(),
                                preview(
                                    m["context"].as_str().unwrap_or(""),
                                    matches!(
                                        g["source"].as_str(),
                                        Some("cbeta" | "shinzen" | "shoku_shinzen")
                                    )
                                )
                            ));
                        }
                    }
                    out.push_str(&format!(
                        "  fetch: {}\n",
                        h["nextAction"]["command"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| h["nextAction"].to_string())
                    ));
                }
            }
            if !g["nextAction"].is_null() {
                out.push_str(&format!(
                    "continue: {}\n",
                    g["nextAction"]["command"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| g["nextAction"].to_string())
                ));
            }
        }
        for g in value["skipped"].as_array().into_iter().flatten() {
            out.push_str(&format!("skipped {}: {}\n", g["source"], g["reason"]));
        }
        out.push_str("Online corpora are searched separately (SAT / Jozen / Tibetan):\n");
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
    let available = if id.to_ascii_uppercase().starts_with("SZW")
        || id.to_ascii_uppercase().starts_with("SKZW")
    {
        catalog(source)
            .and_then(|c| {
                find_shinzen_work_by_id(&c, id)
                    .and_then(|w| shinzen_work_start_fetch_id(w))
                    .map(str::to_owned)
            })
            .is_some_and(|id| local_path(source, &id).is_some())
    } else {
        local_path(source, id).is_some()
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
