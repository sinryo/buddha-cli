use crate::{slice_text_cli, SliceArgs};
use buddha_core::text_utils::{
    find_highlight_positions, is_subsequence, jaccard, normalized, token_jaccard,
    ws_cjk_variant_fuzzy_regex_literal,
};
use std::path::PathBuf;

pub(crate) const SAT_STARTID_SEMANTICS: &str = "detail_useid_not_match_anchor";
pub(crate) const SAT_FETCH_WARNING: &str =
    "sat-fetch by startid opens the containing detail text; use start_char only after inspecting fetched text";
pub(crate) const SAT_SLICE_SEMANTICS: &str =
    "start_char/end_char are offsets in extracted SAT detail text";

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
pub(crate) struct SatHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Clone a Solr doc with the (potentially huge) `body` field removed, so it can
/// be embedded in `_meta` without duplicating the full text already returned as
/// the response content.
fn doc_without_body(doc: &serde_json::Value) -> serde_json::Value {
    let mut v = doc.clone();
    if let Some(obj) = v.as_object_mut() {
        obj.remove("body");
    }
    v
}

pub(crate) fn http_client() -> &'static reqwest::blocking::Client {
    use std::sync::OnceLock;
    static CLI: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLI.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .user_agent(concat!("buddha-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap()
    })
}

pub(crate) fn cache_path_for(url: &str) -> PathBuf {
    crate::cmd::common::cache_path("sat", url, "txt")
}

pub(crate) fn sat_fetch_cli(url: &str) -> String {
    let cache = cache_path_for(url);
    if let Ok(t) = std::fs::read_to_string(&cache) {
        // Treat an empty cached file as a miss so a prior empty extraction
        // doesn't poison the cache permanently.
        if !t.trim().is_empty() {
            return t;
        }
    }
    crate::cmd::common::send_with_retry(
        || http_client().get(url),
        |r| {
            let html = r.text().ok()?;
            let t = sat_extract_text(&html);
            // Only cache non-empty extractions.
            if !t.trim().is_empty() {
                let _ = std::fs::write(&cache, &t);
            }
            Some(t)
        },
        3,
        500,
        |_| true,
    )
    .unwrap_or_default()
}

pub(crate) fn sat_extract_text(html: &str) -> String {
    use scraper::{Html, Selector};
    let dom = Html::parse_document(html);
    let sel = Selector::parse("body").unwrap();
    let mut out = String::new();
    for n in dom.select(&sel) {
        out.push_str(&n.text().collect::<Vec<_>>().join(" "));
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn sat_wrap7_build_url(
    q: &str,
    rows: usize,
    offs: usize,
    fields: &str,
    fq: &[String],
) -> String {
    let base = "https://21dzk.l.u-tokyo.ac.jp/SAT2018/wrap7.php";
    let mut url = format!(
        "{}?regex=off&q={}&rows={}&offs={}&schop=AND",
        base,
        urlencoding::encode(q),
        rows,
        offs
    );
    if !fields.trim().is_empty() {
        url.push_str(&format!("&fl={}", urlencoding::encode(fields)));
    }
    let joined_fq: Vec<&str> = fq
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !joined_fq.is_empty() {
        url.push_str(&format!(
            "&fq={}",
            urlencoding::encode(&joined_fq.join(","))
        ));
    }
    url
}

pub(crate) fn sat_wrap7_search_json(
    q: &str,
    rows: usize,
    offs: usize,
    fields: &str,
    fq: &[String],
) -> Option<serde_json::Value> {
    let url = sat_wrap7_build_url(q, rows, offs, fields, fq);
    crate::cmd::common::send_with_retry(
        || http_client().get(&url),
        |r| {
            let txt = r.text().ok()?;
            serde_json::from_str::<serde_json::Value>(&txt).ok()
        },
        3,
        400,
        |status| status.as_u16() == 429 || status.is_server_error(),
    )
}

fn sat_wrap7_ensure_fields(fields: &str, required: &[&str]) -> String {
    let mut out: Vec<String> = fields
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    for r in required {
        if !out.iter().any(|x| x == r) {
            out.push((*r).to_string());
        }
    }
    out.join(",")
}

pub(crate) fn sat_detail_build_url(useid: &str) -> String {
    format!(
        "https://21dzk.l.u-tokyo.ac.jp/SAT2018/satdb2018pre.php?mode=detail&ob=1&mode2=2&useid={}",
        urlencoding::encode(useid)
    )
}

pub(crate) fn title_score(title: &str, query: &str) -> f32 {
    title_score_norm(&normalized(title), &normalized(query), title, query)
}

/// Same as [`title_score`] but takes pre-normalized title/query to avoid
/// recomputing `normalized()` in hot loops.
pub(crate) fn title_score_norm(nt: &str, nq: &str, title_raw: &str, query_raw: &str) -> f32 {
    let s_char = jaccard(nt, nq);
    let s_tok = token_jaccard(title_raw, query_raw);
    let mut sc = s_char.max(s_tok);
    if sc < 0.95 && (is_subsequence(nt, nq) || is_subsequence(nq, nt)) {
        sc = sc.max(0.85);
    }
    sc
}

fn sat_candidate_order(docs: &[serde_json::Value], query: &str) -> Vec<(usize, &'static str, f32)> {
    let nq = normalized(query);
    let mut any: Vec<(usize, f32)> = Vec::new();
    let mut body: Vec<(usize, f32)> = Vec::new();
    let mut title_contains: Vec<(usize, f32)> = Vec::new();
    for (i, d) in docs.iter().enumerate() {
        let title = d.get("fascnm").and_then(|v| v.as_str()).unwrap_or("");
        let nt = normalized(title);
        let sc = title_score_norm(&nt, &nq, title, query);
        any.push((i, sc));
        if nq.is_empty() {
            continue;
        }
        if nt.contains(&nq) {
            title_contains.push((i, sc));
        }
        let b = d.get("body").and_then(|v| v.as_str()).unwrap_or("");
        if !b.is_empty() && normalized(b).contains(&nq) {
            body.push((i, sc));
        }
    }
    let sort_sc = |a: &(usize, f32), b: &(usize, f32)| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    };
    any.sort_by(sort_sc);

    let mut out: Vec<(usize, &'static str, f32)> = Vec::new();
    let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (i, sc) in body {
        if seen.insert(i) {
            out.push((i, "bodyContains", sc));
        }
    }
    for (i, sc) in title_contains {
        if seen.insert(i) {
            out.push((i, "titleContains", sc));
        }
    }
    for (i, sc) in any {
        if seen.insert(i) {
            out.push((i, "titleScore", sc));
        }
    }
    out
}

pub fn sat_search(
    query: &str,
    rows: usize,
    offs: usize,
    exact: bool,
    titles_only: bool,
    fields: &str,
    fq: &Vec<String>,
    vol: Option<&str>,
    work: Option<&str>,
    autofetch: bool,
    start_char: Option<usize>,
    max_chars: Option<usize>,
    json: bool,
) -> anyhow::Result<()> {
    let fq_norm = buddha_core::normalize_sat_fq_list(fq, vol, work);
    let fq = &fq_norm;
    let qt = query.trim();
    let q_sent = if exact && !qt.is_empty() {
        if qt.starts_with('"') && qt.ends_with('"') && qt.len() >= 2 {
            qt.to_string()
        } else {
            format!("\"{}\"", qt)
        }
    } else {
        qt.to_string()
    };

    let fields_used = format!("{},body,fascnum,startid,fascnm", fields);
    let wrap = sat_wrap7_search_json(&q_sent, rows, offs, &fields_used, fq);
    if autofetch {
        if let Some(w) = wrap.clone() {
            let docs = w
                .get("response")
                .and_then(|r| r.get("docs"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if !docs.is_empty() {
                let mut best_idx = 0usize;
                let mut best_sc = -1.0f32;
                for (i, d) in docs.iter().enumerate() {
                    let title = d.get("fascnm").and_then(|v| v.as_str()).unwrap_or("");
                    let sc = title_score(title, query);
                    if sc > best_sc {
                        best_sc = sc;
                        best_idx = i;
                    }
                }
                let chosen = &docs[best_idx];
                let useid = chosen.get("startid").and_then(|v| v.as_str()).unwrap_or("");
                let url = sat_detail_build_url(useid);
                let t = sat_fetch_cli(&url);
                let total_chars = t.chars().count();
                let start = start_char.unwrap_or(0);
                let args = SliceArgs {
                    page: None,
                    page_size: None,
                    start_char: Some(start),
                    end_char: None,
                    max_chars,
                };
                let sliced = slice_text_cli(&t, &args);
                let sliced_chars = sliced.chars().count();
                let returned_end = args.end_bound(total_chars, sliced_chars);
                if json {
                    let count = w
                        .get("response")
                        .and_then(|r| r.get("numFound"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let meta = serde_json::json!({
                        "totalLength": total_chars,
                        "returnedStart": start.min(total_chars),
                        "returnedEnd": returned_end,
                        "truncated": returned_end < total_chars,
                        "sourceUrl": url,
                        "extractionMethod": "sat-detail-extract",
                        "startidSemantics": SAT_STARTID_SEMANTICS,
                        "fetchWarning": SAT_FETCH_WARNING,
                        "sliceSemantics": SAT_SLICE_SEMANTICS,
                        "search": {"q": qt, "qSent": q_sent, "exact": exact, "rows": rows, "offs": offs, "fl": fields, "fq": fq, "count": count},
                        "chosen": doc_without_body(chosen),
                        "titleScore": best_sc,
                    });
                    let envelope = serde_json::json!({
                        "jsonrpc":"2.0","id": serde_json::Value::Null,
                        "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }
                    });
                    println!("{}", serde_json::to_string(&envelope)?);
                } else {
                    println!("{}", sliced);
                    eprintln!(
                        "[meta] url={} chosen_title={} score={}",
                        url,
                        chosen.get("fascnm").and_then(|v| v.as_str()).unwrap_or(""),
                        best_sc
                    );
                }
                return Ok(());
            }
        }
        if wrap.is_none()
            && sat_search_results_cli_opt(query, rows, offs, exact, titles_only).is_none()
        {
            anyhow::bail!(SAT_UNREACHABLE);
        }
        let text = "no results".to_string();
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
            "jsonrpc":"2.0","id":null,
            "result": {"content":[{"type":"text","text": text}],"_meta": {
                "count":0,
                "startidSemantics": SAT_STARTID_SEMANTICS,
                "fetchWarning": SAT_FETCH_WARNING
            }} }))?
            );
        } else {
            println!("{}", text);
        }
        return Ok(());
    }
    let wrap = match wrap {
        Some(w) => w,
        None => {
            let hits = sat_search_results_cli_opt(query, rows, offs, exact, titles_only)
                .ok_or_else(|| anyhow::anyhow!(SAT_UNREACHABLE))?;
            serde_json::json!({"response": {"numFound": hits.len(), "start": offs, "docs": hits }})
        }
    };
    let count = wrap
        .get("response")
        .and_then(|r| r.get("numFound"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let docs0 = wrap
        .get("response")
        .and_then(|r| r.get("docs"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let q_focus = qt
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(qt)
        .trim();
    let q_norm = normalized(q_focus);
    let docs: Vec<serde_json::Value> = if titles_only && !q_norm.is_empty() {
        docs0
            .into_iter()
            .filter(|d| {
                let t = d.get("fascnm").and_then(|v| v.as_str()).unwrap_or("");
                normalized(t).contains(&q_norm)
            })
            .collect()
    } else {
        docs0
    };

    if docs.is_empty() {
        let text = "no results".to_string();
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
            "jsonrpc":"2.0","id":null,
            "result": {"content":[{"type":"text","text": text}],"_meta": {
                "count":0,
                "startidSemantics": SAT_STARTID_SEMANTICS,
                "fetchWarning": SAT_FETCH_WARNING
            }} }))?
            );
        } else {
            println!("{}", text);
        }
        return Ok(());
    }

    let summary =
        buddha_core::operations::online_search_text("sat", &docs, count as usize, offs, 0);

    if json {
        let meta = serde_json::json!({
            "count": count,
            "displayedCount": docs.len(),
            "results": docs,
            "q": qt,
            "qSent": q_sent,
            "exact": exact,
            "rows": rows,
            "offs": offs,
            "titlesOnly": titles_only,
            "fl": fields,
            "fq": fq,
            "autoFetch": autofetch,
            "startidSemantics": SAT_STARTID_SEMANTICS,
            "fetchWarning": SAT_FETCH_WARNING
        });
        let envelope = serde_json::json!({
            "jsonrpc":"2.0","id": serde_json::Value::Null,
            "result": { "content": [{"type":"text","text": summary}], "_meta": meta }
        });
        println!("{}", serde_json::to_string(&envelope)?);
    } else {
        print!("{}", summary);
        // Preserve these args for reproducibility.
        eprintln!(
            "[meta] qSent={} exact={} rows={} offs={} fl={} fq_count={} titles_only={}",
            q_sent,
            exact,
            rows,
            offs,
            fields,
            fq.len(),
            titles_only
        );
    }
    Ok(())
}

/// Locate all occurrences of `needle` inside SAT extracted text `t` (with CJK variant & whitespace folding).
pub(crate) fn locate_sat_matches(
    t: &str,
    needle: &str,
    context_chars: usize,
) -> (Vec<serde_json::Value>, String, Option<String>) {
    let q = needle.trim();
    if q.is_empty() {
        return (Vec::new(), String::new(), None);
    }
    let pat = ws_cjk_variant_fuzzy_regex_literal(q);
    let positions = find_highlight_positions(t, &pat, true);
    let chars: Vec<char> = t.chars().collect();
    let total = chars.len();
    let mut matches_json = Vec::with_capacity(positions.len());
    let mut rendered = String::new();
    let max_windows = 30usize;
    for (idx, pos) in positions.iter().enumerate() {
        let s = pos.start_char.min(total);
        let e = pos.end_char.min(total).max(s);
        let win_s = s.saturating_sub(context_chars);
        let win_e = (e + context_chars).min(total);
        let before: String = chars[win_s..s].iter().collect();
        let matched: String = chars[s..e].iter().collect();
        let after: String = chars[e..win_e].iter().collect();
        let excerpt = format!("{before}>>> {matched} <<<{after}");
        matches_json.push(serde_json::json!({
            "index": idx + 1,
            "startChar": s,
            "endChar": e,
            "matchedText": matched,
            "windowStartChar": win_s,
            "windowEndChar": win_e,
            "excerpt": excerpt,
        }));
        if idx < max_windows {
            rendered.push_str(&format!(
                "[match {}/{} @ char {}..{}]\n{}\n\n",
                idx + 1,
                positions.len(),
                s,
                e,
                excerpt
            ));
        }
    }
    if positions.len() > max_windows {
        rendered.push_str(&format!(
            "# ({} additional matches omitted; inspect _meta.matches with --json or fetch specific --start-char)\n",
            positions.len() - max_windows
        ));
    }
    (matches_json, rendered, Some(pat))
}

pub fn sat_fetch(
    url: Option<&String>,
    useid: Option<&String>,
    start_char: Option<usize>,
    max_chars: Option<usize>,
    find: Option<&str>,
    context_chars: usize,
    json: bool,
) -> anyhow::Result<()> {
    let url_final = if let Some(uid) = useid {
        sat_detail_build_url(uid)
    } else {
        url.cloned().unwrap_or_default()
    };
    let t = sat_fetch_cli(&url_final);
    if t.trim().is_empty() {
        anyhow::bail!(SAT_UNREACHABLE);
    }
    let total_chars = t.chars().count();
    let find_q = find.map(str::trim).filter(|s| !s.is_empty());

    if let Some(q) = find_q {
        let (matches_json, rendered_windows, pat) = locate_sat_matches(&t, q, context_chars);
        if start_char.is_none() {
            let body = if matches_json.is_empty() {
                let preview: String = t.chars().take(max_chars.unwrap_or(800)).collect();
                format!(
                    "# matches: 0 for {:?} in {} chars ({})\n# preview (chars 0..{}):\n{}",
                    q,
                    total_chars,
                    url_final,
                    preview.chars().count(),
                    preview
                )
            } else {
                let mut header = format!(
                    "# matches: {} for {:?} in {} chars ({})\n",
                    matches_json.len(),
                    q,
                    total_chars,
                    url_final
                );
                if let Some(uid) = useid {
                    if let Some(first_start) = matches_json[0]
                        .get("windowStartChar")
                        .and_then(|v| v.as_u64())
                    {
                        header.push_str(&format!(
                            "# fetch wider slice: buddha sat-fetch --useid '{}' --start-char {} --max-chars 3000 --text\n",
                            uid, first_start
                        ));
                    }
                }
                header.push('\n');
                header.push_str(rendered_windows.trim_end());
                header
            };
            if json {
                let meta = serde_json::json!({
                    "totalLength": total_chars,
                    "findQuery": q,
                    "findPattern": pat,
                    "matchCount": matches_json.len(),
                    "matches": matches_json,
                    "contextChars": context_chars,
                    "sourceUrl": url_final,
                    "useid": useid,
                    "extractionMethod": "sat-detail-find",
                    "sliceSemantics": SAT_SLICE_SEMANTICS
                });
                let envelope = serde_json::json!({
                    "jsonrpc":"2.0","id": serde_json::Value::Null,
                    "result": { "content": [{"type":"text","text": body}], "_meta": meta }
                });
                println!("{}", serde_json::to_string(&envelope)?);
            } else {
                println!("{}", body);
            }
            return Ok(());
        }
    }

    let start = start_char.unwrap_or(0).min(total_chars);
    let args = SliceArgs {
        page: None,
        page_size: None,
        start_char: Some(start),
        end_char: None,
        max_chars,
    };
    let sliced = slice_text_cli(&t, &args);
    let sliced_chars = sliced.chars().count();
    let returned_end = args.end_bound(total_chars, sliced_chars);
    let truncated = returned_end < total_chars;
    if json {
        let mut meta = serde_json::json!({
            "totalLength": total_chars,
            "returnedStart": start,
            "returnedEnd": returned_end,
            "truncated": truncated,
            "sourceUrl": url_final,
            "useid": useid,
            "extractionMethod": "sat-detail-extract",
            "sliceSemantics": SAT_SLICE_SEMANTICS
        });
        if truncated {
            meta["nextStartChar"] = serde_json::json!(returned_end);
        }
        if let Some(q) = find_q {
            let (matches_json, _, pat) = locate_sat_matches(&t, q, context_chars);
            meta["findQuery"] = serde_json::json!(q);
            meta["findPattern"] = serde_json::json!(pat);
            meta["matchCount"] = serde_json::json!(matches_json.len());
            meta["matches"] = serde_json::json!(matches_json);
        }
        let envelope = serde_json::json!({
            "jsonrpc":"2.0","id": serde_json::Value::Null,
            "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }
        });
        println!("{}", serde_json::to_string(&envelope)?);
    } else {
        if crate::text_mode() {
            let label = useid.map(|s| s.as_str()).unwrap_or(url_final.as_str());
            println!(
                "# {}  (chars {}-{} of {})",
                label, start, returned_end, total_chars
            );
        }
        println!("{}", sliced);
        if crate::text_mode() && truncated {
            println!(
                "# truncated: chars {}-{} of {}; continue with --start-char {} (or locate terms across full fascicle with --find \"<term>\")",
                start, returned_end, total_chars, returned_end
            );
        }
    }
    Ok(())
}

pub fn sat_detail(
    useid: &str,
    key: &str,
    start_char: Option<usize>,
    max_chars: Option<usize>,
    json: bool,
) -> anyhow::Result<()> {
    let uid = useid.to_string();
    let find = if key.trim().is_empty() {
        None
    } else {
        Some(key)
    };
    sat_fetch(None, Some(&uid), start_char, max_chars, find, 300, json)
}

pub fn sat_pipeline(
    query: &str,
    rows: usize,
    offs: usize,
    fields: &str,
    fq: &Vec<String>,
    vol: Option<&str>,
    work: Option<&str>,
    start_char: Option<usize>,
    max_chars: Option<usize>,
    json: bool,
) -> anyhow::Result<()> {
    let fq_norm = buddha_core::normalize_sat_fq_list(fq, vol, work);
    let fq = &fq_norm;
    let fields_used =
        sat_wrap7_ensure_fields(fields, &["id", "fascnm", "startid", "endid", "body"]);
    let wrap = sat_wrap7_search_json(query, rows, offs, &fields_used, fq);
    if let Some(jsonv) = wrap.clone() {
        let docs = jsonv
            .get("response")
            .and_then(|r| r.get("docs"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if !docs.is_empty() {
            let nq = normalized(query);
            let candidates = sat_candidate_order(&docs, query);
            let mut chosen_i = candidates.first().map(|(i, _, _)| *i).unwrap_or(0);
            let mut chosen_by = candidates
                .first()
                .map(|(_, by, _)| *by)
                .unwrap_or("titleScore");
            let mut chosen_sc = candidates.first().map(|(_, _, sc)| *sc).unwrap_or(-1.0);
            let mut t = String::new();
            let mut url = String::new();

            // Validate against fetched detail when possible; avoid obvious false positives.
            for (i, by, sc) in candidates.into_iter().take(5) {
                let cand = &docs[i];
                let useid = cand.get("startid").and_then(|v| v.as_str()).unwrap_or("");
                if useid.is_empty() {
                    continue;
                }
                let cand_url = sat_detail_build_url(useid);
                let cand_t = sat_fetch_cli(&cand_url);
                if nq.is_empty() || normalized(&cand_t).contains(&nq) {
                    chosen_i = i;
                    chosen_by = by;
                    chosen_sc = sc;
                    url = cand_url;
                    t = cand_t;
                    break;
                }
                // Keep first candidate as fallback
                if t.is_empty() {
                    url = cand_url;
                    t = cand_t;
                }
            }

            let chosen = &docs[chosen_i];
            let start_requested = start_char.unwrap_or(0);
            let mut start = start_requested;
            let q_focus = query
                .trim()
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(query)
                .trim();
            let mut focus = serde_json::json!({"enabled": false});
            if start_char.is_none() && !q_focus.is_empty() {
                let pat = ws_cjk_variant_fuzzy_regex_literal(q_focus);
                if let Some(p0) = find_highlight_positions(&t, &pat, true).into_iter().next() {
                    start = p0.start_char.saturating_sub(50);
                    focus = serde_json::json!({
                        "enabled": true,
                        "query": q_focus,
                        "pattern": pat,
                        "matchStartChar": p0.start_char,
                        "matchEndChar": p0.end_char,
                        "startChar": start
                    });
                }
            }
            let args = SliceArgs {
                page: None,
                page_size: None,
                start_char: Some(start),
                end_char: None,
                max_chars,
            };
            let total_chars = t.chars().count();
            let sliced = slice_text_cli(&t, &args);
            let sliced_chars = sliced.chars().count();
            let returned_end = args.end_bound(total_chars, sliced_chars);
            if json {
                let count = jsonv
                    .get("response")
                    .and_then(|r| r.get("numFound"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let meta = serde_json::json!({
                    "totalLength": total_chars,
                    "returnedStart": start.min(total_chars),
                    "returnedEnd": returned_end,
                    "truncated": returned_end < total_chars,
                    "sourceUrl": url,
                    "extractionMethod": "sat-detail-extract",
                    "startidSemantics": SAT_STARTID_SEMANTICS,
                    "fetchWarning": SAT_FETCH_WARNING,
                    "sliceSemantics": SAT_SLICE_SEMANTICS,
                    "search": {"rows": rows, "offs": offs, "flRequested": fields, "flUsed": fields_used, "fq": fq, "count": count},
                    "chosen": doc_without_body(chosen),
                    "chosenBy": chosen_by,
                    "titleScore": chosen_sc,
                    "focus": focus,
                    "startCharRequested": start_requested
                });
                let envelope = serde_json::json!({
                    "jsonrpc":"2.0","id": serde_json::Value::Null,
                    "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }
                });
                println!("{}", serde_json::to_string(&envelope)?);
            } else {
                println!("{}", sliced);
                eprintln!(
                    "[meta] url={} chosen_title={} score={}",
                    url,
                    chosen.get("fascnm").and_then(|v| v.as_str()).unwrap_or(""),
                    chosen_sc
                );
            }
        } else {
            let text = "no results".to_string();
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                "jsonrpc":"2.0","id":null,
                "result": {"content":[{"type":"text","text": text}],"_meta": {"count":0}} }))?
                );
            } else {
                println!("{}", text);
            }
        }
    } else {
        let text = "no results".to_string();
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
            "jsonrpc":"2.0","id":null,
            "result": {"content":[{"type":"text","text": text}],"_meta": {"count":0}} }))?
            );
        } else {
            println!("{}", text);
        }
    }
    Ok(())
}

pub(crate) fn parse_sat_search_html(
    html: &str,
    q: &str,
    rows: usize,
    offs: usize,
    _exact: bool,
    titles_only: bool,
) -> Vec<SatHit> {
    use scraper::{Html, Selector};
    let doc = Html::parse_document(html);
    let row_sel = Selector::parse("tr").unwrap();
    let a_sel = Selector::parse("a").unwrap();
    let td_sel = Selector::parse("td").unwrap();
    let mut out: Vec<SatHit> = Vec::new();
    for tr in doc.select(&row_sel) {
        let mut tds = tr.select(&td_sel);
        let Some(_td1) = tds.next() else { continue };
        let Some(td2) = tds.next() else { continue };
        let Some(td3) = tds.next() else { continue };
        let title = td2
            .text()
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let url = if let Some(a) = td3.select(&a_sel).next() {
            a.value().attr("href").unwrap_or("").to_string()
        } else {
            String::new()
        };
        if !url.contains("satdb2018pre.php") {
            continue;
        }
        out.push(SatHit {
            title,
            url,
            snippet: String::new(),
        });
    }
    if titles_only {
        let nq = normalized(&q);
        let mut filtered: Vec<SatHit> = out
            .into_iter()
            .filter(|h| normalized(&h.title).contains(&nq))
            .collect();
        let mut seen = std::collections::HashSet::new();
        filtered.retain(|h| seen.insert(h.title.clone()));
        let start = std::cmp::min(offs, filtered.len());
        let end = std::cmp::min(start + rows, filtered.len());
        filtered[start..end].to_vec()
    } else {
        let start = std::cmp::min(offs, out.len());
        let end = std::cmp::min(start + rows, out.len());
        out[start..end].to_vec()
    }
}

/// `None` when SAT could not be reached at all (network error, timeout, non-2xx), so
/// callers can tell an outage from a genuine zero-hit search.
pub(crate) fn sat_search_results_cli_opt(
    q: &str,
    rows: usize,
    offs: usize,
    exact: bool,
    titles_only: bool,
) -> Option<Vec<SatHit>> {
    let base = "https://21dzk.l.u-tokyo.ac.jp/SAT2018/sat/satdb2018.php";
    let url = format!("{}?use=func&ui_lang=ja&form=0&smode=1&dpnum=10&db_num=100&tbl=SAT&jtype=AND&wk=&line=0&part=0&eps=&keyword={}&o8=1&l8=&o9=1&l9=&o4=2&l4=rb&spage={}&perpage={}",
        base, urlencoding::encode(q), offs, rows);
    crate::cmd::common::send_with_retry(
        || http_client().get(&url),
        |r| {
            // Gate on a 2xx status so a 4xx/5xx error page falls through to retry
            // instead of being parsed as an (empty) result.
            let html = r.text().ok()?;
            Some(parse_sat_search_html(
                &html,
                q,
                rows,
                offs,
                exact,
                titles_only,
            ))
        },
        3,
        500,
        |_| true,
    )
}

const SAT_UNREACHABLE: &str = "SAT unreachable: network error or timeout contacting 21dzk.l.u-tokyo.ac.jp (wrap7 and HTML search both failed); this is not a zero-hit result";
