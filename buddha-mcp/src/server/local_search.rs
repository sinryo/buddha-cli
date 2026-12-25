//! 手元の叢書を一つ引く `<叢書>_search`。どの叢書も同じ引数と同じ応答を使う。

use super::*;
use buddha_core::concord::report::{Page, Request};
use buddha_core::{operations, print_corpus, GrepResult};
use serde_json::Value;

/// `cbeta_search` のような tool 名から叢書を取り出す。
pub(super) fn target(name: &str) -> Option<&'static str> {
    let source = name.strip_suffix("_search")?;
    operations::LOCAL_SOURCES
        .iter()
        .copied()
        .find(|s| *s == source)
}

/// 検索語の書き方と、絞り込み・並べ替えの引数。
pub(crate) fn describe(properties: &mut Value) {
    properties["query"] = json!({"type":"string","minLength":1,"description":"Phrase; crosses lines, punctuation and character variants. `A B`: words near each other (CJK), `A|B`: either, `-C`: texts without C; or a regex."});
    properties["in"] = json!({"type":"array","items":{"type":"string"},"description":"Local: only works matching any of: canon/volume (T18, X), number (T0848), division (密教部), dynasty/translator (唐, 不空), title word. `-` excludes."});
    properties["within"] = json!({"type":"integer","minimum":1,"description":"Local: max characters between `A B` (default 30)."});
    properties["sort"] = json!({"type":"string","enum":SORTS,"description":"Local. Default: canon for long quotations, else relevance. date: oldest dynasty first."});
}

pub(crate) const SORTS: &[&str] = &["relevance", "canon", "date", "matches", "smart"];

/// 文字列、または文字列の配列で渡される引数。
pub(super) fn strings(args: &Value, key: &str) -> Vec<String> {
    match &args[key] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn number(args: &Value, key: &str) -> Option<usize> {
    args[key].as_u64().map(|n| n as usize)
}

fn with_request<T>(
    args: &Value,
    default_results: usize,
    default_matches: usize,
    run: impl FnOnce(&Request<'_>) -> T,
) -> T {
    let scope = strings(args, "in");
    run(&Request {
        query: args["query"].as_str().unwrap_or("").trim(),
        loose: args["loose"].as_bool().unwrap_or(false),
        sort: args["sort"].as_str(),
        offset: number(args, "offset")
            .or_else(|| number(args, "offs"))
            .unwrap_or(0),
        max_results: number(args, "maxResults").unwrap_or(default_results),
        max_matches: number(args, "maxMatchesPerFile").unwrap_or(default_matches),
        within: number(args, "within"),
        scope: &scope,
        collection: args["collection"].as_str(),
    })
}

fn grep(source: &str, r: &Request<'_>) -> Result<Page, String> {
    let root = operations::root(source).unwrap_or_default();
    operations::grep_page(source, &root, r)
}

/// pipeline が使う、検索だけの入口。
pub(super) fn hits(source: &str, args: &Value) -> Result<(Vec<GrepResult>, usize), String> {
    with_request(args, 10, 3, |r| {
        grep(source, r).map(|page| (page.results, page.total))
    })
}

pub(super) fn invalid(id: Value, message: String) -> Value {
    let error = json!({"category":"invalid_argument","code":"INVALID_ARGUMENT","field":"query","retryable":false,"message":message});
    json!({"jsonrpc":"2.0","id":id,"result":{"isError":true,"content":[{"type":"text","text":message}],"_meta":{"error":error},"structuredContent":{"status":"error","error":error}}})
}

/// J-STAGE だけを引く指定で、論文が手元に無いときの答え。
pub(super) fn papers_missing(id: Value) -> Value {
    let message = "J-STAGE papers are not installed. Import them with scripts/import-jstage.py.";
    let error = json!({"category":"data_unavailable","code":"corpus_not_installed","field":"source","retryable":false});
    json!({"jsonrpc":"2.0","id":id,"result":{"isError":true,"content":[{"type":"text","text":message}],"_meta":{"available":false,"error":error}}})
}

pub(super) fn search(
    source: &str,
    id: Value,
    args: &Value,
    default_results: usize,
    default_matches: usize,
) -> Value {
    with_request(args, default_results, default_matches, |r| {
        if source == "research" && buddha_core::article::jstage_missing(r.collection, r.scope) {
            return papers_missing(id);
        }
        match grep(source, r) {
            Ok(page) => respond(source, id, args, r, page),
            Err(message) => invalid(id, message),
        }
    })
}

/// 一致箇所を続けて読む `fetch`。
fn fetch_action(source: &str, hit: &GrepResult, highlight: &str, regex: bool) -> Option<Value> {
    let main = hit
        .matches
        .iter()
        .find(|m| m.section.as_deref() != Some("apparatus"));
    let m = main.or(hit.matches.first())?;
    let mut args = json!({"id":hit.file_id,"contextBefore":2,"contextAfter":5,"highlight":highlight,"highlightRegex":regex});
    match (m.page_line(), m.line_number) {
        (Some(lb), _) => args["lb"] = json!(lb),
        (None, Some(line)) => args["lineNumber"] = json!(line),
        _ => return None,
    }
    if source == "cbeta" {
        args["format"] = json!("plain");
    }
    let mut action = json!({"tool":format!("{source}_fetch"),"args":args,"mode":"low-cost"});
    if let Some(b) = &hit.biblio {
        action["citation"] = json!(b.citation);
        action["workId"] = json!(b.work_id);
    }
    Some(action)
}

fn respond(source: &str, id: Value, args: &Value, r: &Request<'_>, page: Page) -> Value {
    let Page {
        results,
        total,
        detail,
    } = page;
    let print = print_corpus::corpus(source);
    let mut meta = json!({
        "queryRaw": r.query,
        "searchPattern": r.query,
        "count": results.len(),
        "totalFiles": results.len(),
        "maxMatchesPerFile": r.max_matches,
        "offset": r.offset,
        "totalFilesMatched": total,
        "truncatedByMaxResults": r.offset.saturating_add(results.len()) < total,
        "hint": format!("Use {source}_fetch with the id and lb or lineNumber to read a passage in context."),
    });
    let mut text = format!(
        "Found {} of {total} files with matches for '{}'\n",
        results.len(),
        r.query
    );
    let mut phrase = !buddha_core::text_utils::looks_like_user_regex(r.query);
    if let Some(d) = &detail {
        let d = serde_json::to_value(d).unwrap_or_default();
        text.push_str(&operations::render_detail(&d));
        phrase = d["matchMode"] == "phrase";
        if let (Some(meta), Some(d)) = (meta.as_object_mut(), d.as_object()) {
            meta.extend(d.clone());
        }
    }
    text.push('\n');

    // 既定では1件につき2か所まで見せる。数を指定したか、当たりが少なければ全部見せる。
    let shown = if args.get("maxMatchesPerFile").is_some() || results.len() <= 3 {
        r.max_matches
    } else {
        2
    };
    let mut suggestions = Vec::new();
    for (i, hit) in results.iter().enumerate() {
        text.push_str(&format!(
            "{}. {} ({})  {} matches\n",
            r.offset + i + 1,
            hit.title,
            hit.file_id,
            hit.total_matches
        ));
        for m in hit.matches.iter().take(shown) {
            let at = match (&m.lb, m.line_number) {
                (Some(lb), _) => format!("lb {lb}"),
                (None, Some(line)) => format!("line {line}"),
                _ => "location unknown".to_string(),
            };
            let page = m.printed_page.as_ref();
            let page = page.map(|p| format!(", p. {p}")).unwrap_or_default();
            let kind = m
                .matched_in
                .as_deref()
                .map(|k| format!(", {k}"))
                .unwrap_or_default();
            text.push_str(&format!(
                "   {at}{page}{kind}: {}\n",
                search_snippet(&m.context)
                    .chars()
                    .take(300)
                    .collect::<String>()
            ));
        }
        if i < hint_top(3) {
            // 語を離して引いたときは、検索語そのものは本文に続いていない。
            let highlight = match hit.matches.first() {
                Some(m) if !phrase && detail.is_some() => m.highlight.as_str(),
                _ => r.query,
            };
            let regex = !phrase && detail.is_none();
            suggestions.extend(fetch_action(source, hit, highlight, regex));
        }
    }

    if total == 0 && r.offset == 0 {
        let root = operations::root(source).unwrap_or_default();
        if let Some(near) = operations::closest(source, &root, r) {
            text.push_str("No match for the query as written. Nearest passages:\n");
            text.push_str(&operations::render_closest(&json!([near])));
            suggestions.extend(
                near["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(hint_top(3))
                    .map(|h| h["nextAction"].clone()),
            );
            meta["closest"] = json!([near]);
        }
    }

    meta["fetchSuggestions"] = json!(suggestions);
    if source != "tipitaka" && source != "research" {
        meta["pipelineHint"] = json!({
            "tool": format!("{source}_pipeline"),
            "args": {"query":r.query,"autoFetch":false,"maxResults":5,"maxMatchesPerFile":1}
        });
    }
    meta["results"] = json!(results
        .iter()
        .map(|hit| {
            let mut v = json!(hit);
            if let (Some(corpus), Some(b)) = (print, &hit.biblio) {
                v["preferredCitation"] = json!(b.citation);
                let catalog = corpus.catalog();
                if let Some(work) = b.work_id.as_deref().and_then(|w| catalog.work(w)) {
                    v["work"] = json!({
                        "id":work.id,
                        "title":work.title,
                        "author":work.author,
                        "rangeCitation":work.range.citation,
                        "confidence":work.confidence
                    });
                }
            }
            v
        })
        .collect::<Vec<_>>());
    if print.is_some() {
        meta["hint"] = json!(format!("Use {source}_fetch (id + lineNumber) for low-cost context. To find a WORK by title/author, use {source}_work_catalog."));
    }
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"_meta":meta}})
}
