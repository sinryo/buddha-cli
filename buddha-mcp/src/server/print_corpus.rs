//! 活字叢書（真言宗全書・続真言宗全書・弘法大師全集二版）の tool。
//! 四叢書は同じ引数と同じ応答を使い、違いは [`PrintCorpus`] だけが持つ。

use super::*;
use buddha_core::operations::corrected_lines;
use buddha_core::path_resolver::resolve_page_image;
use buddha_core::print_corpus::{parse_page_stem, PrintCorpus, PRINT_CORPORA};
use buddha_core::{print_corpus_grep, GrepResult, ShinzenWorkEntry};
use serde_json::Value;

const VERBS: [&str; 5] = [
    "title_search",
    "work_catalog",
    "search",
    "fetch",
    "pipeline",
];

/// `shinzen_title_search` のような tool 名を、叢書と操作に分ける。
pub(super) fn target(name: &str) -> Option<(&'static PrintCorpus, &'static str)> {
    PRINT_CORPORA.iter().find_map(|corpus| {
        let verb = name.strip_prefix(corpus.source)?.strip_prefix('_')?;
        VERBS.iter().find(|v| **v == verb).map(|v| (*corpus, *v))
    })
}

pub(super) fn tools() -> Vec<Value> {
    PRINT_CORPORA
        .iter()
        .flat_map(|corpus| {
            let (label, name) = (corpus.label, corpus.name);
            let page_id = corpus.page_id("02", "60");
            let t = |verb: &str, description: String, schema: Value| {
                tool(&corpus.tool(verb), &description, schema)
            };
            [
                t(
                    "title_search",
                    format!("Work-title/author search in the local {label} {name} corpus. If the page ID is known, use {} directly.", corpus.tool("fetch")),
                    json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"number"}},"required":["query"]}),
                ),
                t(
                    "search",
                    format!("Search {label} text by phrase or regex. Use matching locations to fetch context; use offset to continue."),
                    json!({"type":"object","properties":{
                        "query":{"type":"string","description":"Regular expression pattern to search for"},
                        "maxResults":{"type":"number","description":"Maximum number of pages to return (default: 20)"},
                        "maxMatchesPerFile":{"type":"number","description":"Maximum matches per page (default: 5)"}
                    },"required":["query"]}),
                ),
                t(
                    "work_catalog",
                    format!("Search the {label} {name} work catalog by title, author, or volume: printed page range and evidence. Works with pages include fetch nextActions; metadata-only works include search nextActions."),
                    json!({"type":"object","properties":{
                        "query":{"type":"string","description":"Optional title/author query"},
                        "volume":{"type":"string","description":"Optional volume number"},
                        "limit":{"type":"number","description":"Maximum entries to return (default: 20)"}
                    }}),
                ),
                t(
                    "fetch",
                    format!("Retrieve {label} page text by ID (e.g. {page_id}). The ID counts page images; cite _meta.printedPage / preferredCitation. Supports lineNumber context and format=plain|tei."),
                    json!({"type":"object","properties":{
                        "id":{"type":"string"},
                        "query":{"type":"string"},
                        "format":{"type":"string","enum":["plain","tei"]},
                        "full":{"type":"boolean"},
                        "highlight":{"type":"string"},
                        "highlightRegex":{"type":"boolean"},
                        "highlightPrefix":{"type":"string"},
                        "highlightSuffix":{"type":"string"},
                        "startChar":{"type":"number"},"endChar":{"type":"number"},"maxChars":{"type":"number"},
                        "page":{"type":"number"},"pageSize":{"type":"number"},
                        "lineNumber":{"type":"number"},
                        "contextBefore":{"type":"number"},
                        "contextAfter":{"type":"number"},
                        "contextLines":{"type":"number"}
                    }}),
                ),
                t(
                    "pipeline",
                    format!("{label} summarize/context pipeline; set autoFetch=false for summary-only."),
                    json!({"type":"object","properties":{
                        "query":{"type":"string"},
                        "maxResults":{"type":"number"},
                        "maxMatchesPerFile":{"type":"number"},
                        "autoFetch":{"type":"boolean"}
                    },"required":["query"]}),
                ),
            ]
        })
        .collect()
}

pub(super) fn call(corpus: &PrintCorpus, verb: &str, id: Value, args: Value) -> Value {
    if !corpus.available() {
        return json!({"jsonrpc":"2.0","id":id,"result":{
            "content":[{"type":"text","text":corpus.missing_message()}],
            "isError":true,
            "_meta":{
                "available":false,
                "error":{"category":"data_unavailable","code":"corpus_not_installed","field":"source","retryable":false}
            }
        }});
    }
    match verb {
        "title_search" => title_search(corpus, id, &args),
        "work_catalog" => work_catalog(corpus, id, &args),
        "fetch" => fetch(corpus, id, &args),
        "pipeline" => search(corpus, id, &args, 10, 3),
        _ => search(corpus, id, &args, 20, 5),
    }
}

fn respond(id: Value, text: String, meta: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"_meta":meta}})
}

fn text_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn count_arg(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(Value::as_u64).map(|n| n as usize)
}

fn flag_arg(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn title_search(corpus: &PrintCorpus, id: Value, args: &Value) -> Value {
    let query = text_arg(args, "query").unwrap_or("").trim();
    let hits = corpus.title_search(query, count_arg(args, "limit").unwrap_or(10));
    let summary = hits
        .iter()
        .enumerate()
        .map(|(i, (_, hit))| format!("{}. {}  {}", i + 1, hit.id, hit.title))
        .collect::<Vec<_>>()
        .join("\n");
    let results = hits
        .iter()
        .map(|(score, hit)| {
            json!({"id":hit.id,"title":hit.title,"path":hit.path,"score":score,"meta":hit.meta})
        })
        .collect::<Vec<_>>();
    respond(
        id,
        summary,
        json!({"count":results.len(),"results":results}),
    )
}

fn work_catalog(corpus: &PrintCorpus, id: Value, args: &Value) -> Value {
    let query = text_arg(args, "query");
    let catalog = corpus.catalog().as_work_catalog(corpus);
    let results = search_shinzen_work_catalog(
        &catalog,
        query,
        text_arg(args, "volume"),
        count_arg(args, "limit").unwrap_or(20),
    );
    let mut summary = results
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let note = if entry.confidence == "metadata-only" {
                " (page range unresolved; bibliography only)"
            } else {
                ""
            };
            format!(
                "{}. {} {} [{}]{note}",
                i + 1,
                entry.id,
                corpus.citation(&entry.range.citation, Some(entry)),
                entry.confidence,
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let fetch_suggestions = results
        .iter()
        .filter_map(|entry| shinzen_work_start_fetch_id(entry).map(|start| (entry, start)))
        .take(3)
        .map(|(entry, start)| {
            json!({
                "tool":corpus.tool("fetch"),
                "args":{"id":start,"maxChars":2000},
                "mode":"work-start",
                "workId":entry.id,
                "citation":entry.range.citation,
            })
        })
        .collect::<Vec<_>>();
    let mut next_actions = results
        .iter()
        .take(5)
        .map(|entry| match shinzen_work_start_fetch_id(entry) {
            Some(start) => json!({
                "tool":corpus.tool("fetch"),
                "args":{"id":entry.id,"maxChars":2000},
                "resolvedPageId":start,
                "citation":entry.range.citation,
                "reason":"work-start"
            }),
            None => metadata_only_work_search_action(&corpus.tool("search"), &entry.title),
        })
        .collect::<Vec<_>>();
    if results.is_empty() {
        let (text, actions) = catalog_empty_result(corpus.source, query);
        summary = text;
        next_actions.extend(actions);
    }
    respond(
        id,
        summary,
        json!({
            "count":results.len(),
            "totalCatalogEntries":catalog.entries.len(),
            "results":results.iter().map(shinzen_work_agent_view).collect::<Vec<_>>(),
            "warnings":catalog.warnings,
            "fetchSuggestions":fetch_suggestions,
            "nextActions":next_actions,
            "hint":format!("fetchSuggestions open each work's first page. For passages inside a work, use {0}. confidence=metadata-only entries are citable but their page range is unresolved: use {0} with the title instead.", corpus.tool("search")),
        }),
    )
}

fn work_without_pages(corpus: &PrintCorpus, id: Value, entry: &ShinzenWorkEntry) -> Value {
    let search = corpus.tool("search");
    let text = format!(
        "{} is a bibliographic entry with an unresolved page range: {}. Follow the returned nextAction to find its text.",
        entry.id,
        corpus.citation(&entry.range.citation, Some(entry))
    );
    respond(
        id,
        text,
        json!({
            "workId":entry.id,
            "work":shinzen_work_agent_view(entry),
            "available":true,
            "nextActions":[metadata_only_work_search_action(&search, &entry.title)],
            "hint":"Bibliography is usable, but body pages are unresolved. Do not invent or fetch body text from this work ID."
        }),
    )
}

fn fetch(corpus: &PrintCorpus, id: Value, args: &Value) -> Value {
    let catalog = corpus.catalog();
    let mut from_work = None;
    let mut target = text_arg(args, "id").map(|s| s.trim().to_string());
    if target.is_none() {
        target = text_arg(args, "query")
            .and_then(|q| corpus.title_search(q, 1).into_iter().next())
            .map(|(_, hit)| hit.id);
    }
    if let Some(work) = target.as_deref().and_then(|t| catalog.work(t)) {
        let Some(start) = shinzen_work_start_fetch_id(work) else {
            return work_without_pages(corpus, id, work);
        };
        target = Some(start.to_string());
        from_work = Some(work);
    }
    let located = target
        .as_deref()
        .and_then(|t| corpus.page_path(t))
        .and_then(|path| {
            let (volume, page) = parse_page_stem(path.file_stem()?.to_str()?)?;
            let xml = fs::read_to_string(&path).ok()?;
            Some((path, volume, page, xml))
        });
    let Some((path, volume, page, xml)) = located else {
        let query = text_arg(args, "id")
            .or_else(|| text_arg(args, "query"))
            .unwrap_or("");
        let near = corpus.title_search(query, 3);
        let hits = near
            .iter()
            .map(|(score, entry)| ScoredHit {
                entry,
                score: *score,
            })
            .collect::<Vec<_>>();
        let candidates = fetch_candidates_from_hits(corpus.source, &hits, false);
        return json!({"jsonrpc":"2.0","id":id,"result":fetch_not_found_response(corpus.source, query, candidates)});
    };
    let page_id = corpus.page_id(&volume, &page);
    if let Some(error) = line_context_error(&xml, args, true) {
        return line_error_response(id, error);
    }

    let line_number = count_arg(args, "lineNumber");
    let mut corrections_applied = 0usize;
    let (text, extraction_method) = if text_arg(args, "format") == Some("tei") {
        (xml.clone(), "tei".to_string())
    } else {
        let lines = buddha_core::extract_shinzen_lines(&xml);
        let corrected = corrected_lines(corpus.source, &page_id, &lines);
        let both_sides = count_arg(args, "contextLines");
        let before = count_arg(args, "contextBefore")
            .or(both_sides)
            .unwrap_or(10);
        let after = count_arg(args, "contextAfter")
            .or(both_sides)
            .unwrap_or(100);
        let shown = lines
            .iter()
            .zip(&corrected)
            .filter(|(line, _)| {
                line_number.map_or(true, |n| {
                    line.number >= n.saturating_sub(before)
                        && line.number <= n.saturating_add(after)
                })
            })
            .collect::<Vec<_>>();
        corrections_applied = shown
            .iter()
            .filter(|(line, text)| line.text != **text)
            .count();
        let text = shown
            .iter()
            .map(|(line, text)| match line_number {
                Some(_) => format!("[{}] {text}", line.number),
                None => text.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let method = match line_number {
            Some(n) => format!("line-context-{n}-{before}-{after}"),
            None => "full".to_string(),
        };
        (text, method)
    };
    if let Some(error) = empty_line_context_error(&text, &extraction_method, true) {
        return line_error_response(id, error);
    }

    let full = flag_arg(args, "full");
    let mut sliced = if full {
        text.clone()
    } else {
        slice_text(&text, args)
    };
    let total_chars = text.chars().count();
    let returned_start = if full {
        0
    } else {
        count_arg(args, "page")
            .zip(count_arg(args, "pageSize"))
            .map(|(page, size)| page.saturating_mul(size))
            .or_else(|| count_arg(args, "startChar"))
            .unwrap_or(0)
            .min(total_chars)
    };
    let returned_end = (returned_start + sliced.chars().count()).min(total_chars);

    let mut highlighted = None;
    let mut highlight_positions = None;
    if let Some(pattern) = text_arg(args, "highlight") {
        let (decorated, count, positions) = buddha_core::text_utils::highlight_text(
            &sliced,
            pattern,
            flag_arg(args, "highlightRegex"),
            text_arg(args, "highlightPrefix").unwrap_or(">>> "),
            text_arg(args, "highlightSuffix").unwrap_or(" <<<"),
        );
        sliced = decorated;
        highlighted = (count > 0).then_some(count);
        highlight_positions = (!positions.is_empty()).then(|| {
            positions
                .into_iter()
                .map(|p| json!({"startChar":p.start_char,"endChar":p.end_char}))
                .collect::<Vec<_>>()
        });
    }

    let mut biblio = corpus.bibliography_at(&corpus.tei_root(), &volume, &page, line_number);
    if let Some(work) = from_work {
        biblio.citation = corpus.citation(&biblio.page_citation, Some(work));
        biblio.work_id = Some(work.id.clone());
        biblio.work_title = Some(work.title.clone());
        biblio.author = work.author.clone();
    }
    let work = from_work.or_else(|| biblio.work_id.as_deref().and_then(|w| catalog.work(w)));
    let (image_path, image_available) = resolve_page_image(
        corpus,
        extract_shinzen_graphic_url(&xml).as_deref(),
        &volume,
        &page,
    );
    let mut meta = json!({
        "totalLength":total_chars,
        "returnedStart":returned_start,
        "returnedEnd":returned_end,
        "truncated":returned_start > 0 || returned_end < total_chars,
        "sourcePath":path.to_string_lossy(),
        "extractionMethod":extraction_method,
        "matchedId":page_id,
        "matchedTitle":biblio.citation,
        "biblio":biblio,
        "work":work.map(shinzen_work_agent_view),
        "preferredCitation":biblio.citation,
        "resolvedFromWork":from_work.map(|w| &w.id),
        "volume":volume,
        "page":page,
        "imageNumber":biblio.image_number,
        "printedPage":biblio.printed_page,
        "chapter":biblio.chapter,
        "imagePath":image_path,
        "imageAvailable":image_available,
        "lineNumber":line_number,
        "correctionsApplied":corrections_applied,
        "highlighted":highlighted,
        "highlightPositions":highlight_positions,
    });
    if returned_end < total_chars {
        meta["nextStartChar"] = json!(returned_end);
    }
    respond(id, sliced, meta)
}

fn search(
    corpus: &PrintCorpus,
    id: Value,
    args: &Value,
    default_results: usize,
    default_matches: usize,
) -> Value {
    let query = text_arg(args, "query").unwrap_or("").trim();
    let max_results = count_arg(args, "maxResults").unwrap_or(default_results);
    let per_file = count_arg(args, "maxMatchesPerFile").unwrap_or(default_matches);
    let offset = count_arg(args, "offset")
        .or_else(|| count_arg(args, "offs"))
        .unwrap_or(0);
    let found = print_corpus_grep(corpus, &corpus.tei_root(), query, usize::MAX, per_file);
    let (results, total) = buddha_core::paginate_grep_results(found, offset, max_results);

    let mut summary = format!(
        "Found {} files with matches for '{query}':\n\n",
        results.len()
    );
    for (i, result) in results.iter().enumerate() {
        summary.push_str(&format!(
            "{}. {} ({})\n",
            i + 1,
            result.title,
            result.file_id
        ));
        for (j, m) in result.matches.iter().take(2).enumerate() {
            let at = m
                .line_number
                .map(|line| format!("line {line}"))
                .unwrap_or_else(|| "location unknown".to_string());
            summary.push_str(&format!(
                "   Match {} ({at}): ...{}...\n",
                j + 1,
                search_snippet(&m.context)
            ));
        }
        summary.push('\n');
    }

    let catalog = corpus.catalog();
    let work_of = |r: &GrepResult| {
        r.biblio
            .as_ref()
            .and_then(|b| b.work_id.as_deref())
            .and_then(|w| catalog.work(w))
    };
    let fetch_suggestions = results
        .iter()
        .take(hint_top(3))
        .filter_map(|r| {
            let line = r.matches.iter().find_map(|m| m.line_number)?;
            Some(json!({
                "tool":corpus.tool("fetch"),
                "args":{"id":r.file_id,"lineNumber":line,"contextBefore":2,"contextAfter":5,"highlight":query},
                "mode":"low-cost",
                "citation":r.biblio.as_ref().map(|b| &b.citation),
                "workId":work_of(r).map(|w| &w.id)
            }))
        })
        .collect::<Vec<_>>();
    let results_meta = results
        .iter()
        .map(|r| {
            let mut value = serde_json::to_value(r).unwrap_or_else(|_| json!({}));
            value["preferredCitation"] = json!(r.biblio.as_ref().map(|b| &b.citation));
            if let Some(work) = work_of(r) {
                value["work"] = json!({
                    "id":work.id,
                    "title":work.title,
                    "author":work.author,
                    "rangeCitation":work.range.citation,
                    "confidence":work.confidence
                });
            }
            value
        })
        .collect::<Vec<_>>();
    respond(
        id,
        summary,
        json!({
            "searchPattern":query,
            "count":results.len(),
            "totalFiles":results.len(),
            "maxMatchesPerFile":per_file,
            "offset":offset,
            "totalFilesMatched":total,
            "results":results_meta,
            "hint":format!("Use {} (id + lineNumber) for low-cost context. To find a WORK by title/author, use {}.", corpus.tool("fetch"), corpus.tool("work_catalog")),
            "fetchSuggestions":fetch_suggestions,
            "pipelineHint":{
                "tool":corpus.tool("pipeline"),
                "args":{"query":query,"autoFetch":false,"maxResults":5,"maxMatchesPerFile":1}
            }
        }),
    )
}
