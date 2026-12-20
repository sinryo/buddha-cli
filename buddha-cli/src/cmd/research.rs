use crate::regex_utils::{apply_highlight, FuzzyMode};
use crate::{
    decode_xml_bytes, load_or_build_research_index_cli, resolve_research_path_cli, slice_text_cli,
    SliceArgs,
};
use buddha_core::path_resolver::research_root;
use buddha_core::{extract_text_opts, list_heads_generic, research_grep};

pub fn research_title_search(
    query: &str,
    collection: Option<&str>,
    limit: usize,
    json: bool,
) -> anyhow::Result<()> {
    let idx = load_or_build_research_index_cli();
    let filtered: Vec<buddha_core::IndexEntry>;
    let slice: &[buddha_core::IndexEntry] =
        if let Some(col) = collection.map(str::trim).filter(|s| !s.is_empty()) {
            filtered = idx
                .iter()
                .filter(|e| {
                    e.meta
                        .as_ref()
                        .and_then(|m| m.get("collection"))
                        .is_some_and(|c| c.eq_ignore_ascii_case(col))
                })
                .cloned()
                .collect();
            &filtered
        } else {
            idx.as_slice()
        };
    let hits = super::super::best_match_gretil(slice, query, limit);
    super::common::print_title_search(&hits, json, super::common::TitleIdSource::EntryId, true)
}

pub fn research_fetch(args: &crate::Commands) -> anyhow::Result<()> {
    if let crate::Commands::ResearchFetch {
        id,
        query,
        include_notes,
        full,
        highlight,
        highlight_regex,
        highlight_prefix,
        highlight_suffix,
        headings_limit,
        start_char,
        end_char,
        max_chars,
        page,
        page_size,
        line_number,
        context_before,
        context_after,
        context_lines,
        json,
    } = args
    {
        let path = resolve_research_path_cli(id.as_deref(), query.as_deref());
        if path.as_os_str().is_empty() || !path.exists() {
            anyhow::bail!("research text not found; check --id or --query");
        }
        let bytes = std::fs::read(&path)?;
        let content = decode_xml_bytes(&bytes);

        let is_xml = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("xml"))
            .unwrap_or(false);

        let (text, extraction_method) = if let Some(line_num) = line_number {
            super::common::validate_line_number(&content, *line_num)?;
            let before = context_lines.unwrap_or(*context_before);
            let after = context_lines.unwrap_or(*context_after);
            let ctx = if is_xml {
                buddha_core::extract_xml_around_line_asymmetric(&content, *line_num, before, after)
            } else {
                buddha_core::extract_text_around_line_asymmetric(&content, *line_num, before, after)
            };
            (
                ctx,
                format!("line-context-{}-{}-{}", line_num, before, after),
            )
        } else if is_xml {
            (
                extract_text_opts(&content, *include_notes),
                "full-xml".to_string(),
            )
        } else {
            let method = if path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("md"))
            {
                "full-md"
            } else {
                "full-txt"
            };
            (content.clone(), method.to_string())
        };

        if let Some(line_num) = line_number {
            if is_xml {
                super::common::validate_line_text(&content, *line_num, &text)?;
            }
        }
        let slice = SliceArgs {
            page: *page,
            page_size: *page_size,
            start_char: *start_char,
            end_char: *end_char,
            max_chars: *max_chars,
        };
        let mut sliced = if *full {
            text.clone()
        } else {
            slice_text_cli(&text, &slice)
        };
        let pagination = super::common::pagination_meta(&text, &sliced, &slice, *full);
        let (decorated, highlighted, hl_positions) = apply_highlight(
            &sliced,
            highlight.as_deref(),
            *highlight_regex,
            highlight_prefix.as_deref(),
            highlight_suffix.as_deref(),
            FuzzyMode::Whitespace,
        );
        sliced = decorated;

        let heads = if is_xml {
            list_heads_generic(&content)
        } else {
            Vec::new()
        };

        if *json {
            let (matched_id, matched_title, matched_score) =
                if let Some(q) = query.as_deref().filter(|_| id.is_none()) {
                    let idx = load_or_build_research_index_cli();
                    if let Some(hit) = super::super::best_match_gretil(&idx, q, 1)
                        .into_iter()
                        .next()
                    {
                        (
                            Some(hit.entry.id.clone()),
                            Some(hit.entry.title.clone()),
                            Some(hit.score),
                        )
                    } else {
                        (id.clone(), None, None)
                    }
                } else {
                    (id.clone(), None, None)
                };
            let meta = super::common::build_fetch_meta(super::common::FetchMetaParams {
                pagination,
                source_path: path.to_string_lossy(),
                extraction_method: extraction_method.into(),
                part_matched: None,
                heads,
                headings_limit: *headings_limit,
                matched_id,
                matched_title,
                matched_score,
                highlighted: if highlighted > 0 {
                    Some(highlighted)
                } else {
                    None::<usize>
                },
                highlight_positions: if !hl_positions.is_empty() {
                    Some(hl_positions)
                } else {
                    None::<Vec<serde_json::Value>>
                },
            });
            let envelope = serde_json::json!({
                "jsonrpc":"2.0","id": serde_json::Value::Null,
                "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }
            });
            println!("{}", super::common::cli_json(&envelope)?);
        } else {
            println!("{}", sliced);
        }
    }
    Ok(())
}

pub fn research_search(
    query: &str,
    collection: Option<&str>,
    loose: bool,
    max_results: usize,
    offset: usize,
    max_matches_per_file: usize,
    json: bool,
) -> anyhow::Result<()> {
    let q = buddha_core::text_utils::indic_query_pattern(query, loose);
    let results = research_grep(
        &research_root(),
        &q,
        collection,
        usize::MAX,
        max_matches_per_file,
    );
    let (results, total) = buddha_core::paginate_grep_results(results, offset, max_results);
    let mut cont = serde_json::json!({
        "query": query,
        "maxResults": max_results,
        "maxMatchesPerFile": max_matches_per_file,
        "loose": loose
    });
    if let Some(col) = collection.filter(|s| !s.trim().is_empty()) {
        cont["collection"] = serde_json::json!(col);
    }
    super::common::indic_grep_summary(
        "research-fetch",
        Some(total),
        &q,
        query,
        loose,
        &results,
        "Use research-fetch with the RS:... file_id to read the full content",
        json,
        super::common::SearchExtra::None,
        offset,
        cont,
    )
}
