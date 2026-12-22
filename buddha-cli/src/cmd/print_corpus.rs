//! 活字叢書（真言宗全書・続真言宗全書・弘法大師全集二版）の CLI。
//! どの叢書も同じ引数と同じ応答を使い、違いは [`PrintCorpus`] だけが持つ。

use crate::regex_utils::{apply_highlight, FuzzyMode};
use crate::{slice_text_cli, SliceArgs};
use buddha_core::operations::corrected_lines;
use buddha_core::path_resolver::resolve_page_image;
use buddha_core::print_corpus::{parse_page_stem, PrintCorpus};
use buddha_core::{
    extract_shinzen_graphic_url, load_page_corrections, print_corpus_grep,
    search_shinzen_work_catalog, shinzen_work_agent_view, shinzen_work_start_fetch_id,
    ShinzenWorkEntry,
};
use serde_json::json;
use std::path::PathBuf;

#[derive(clap::Args, Debug, Clone)]
pub struct TitleSearchArgs {
    /// Work title, author, or a volume/page label (第27巻, 19頁)
    #[arg(long)]
    pub query: String,
    /// Max results
    #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
    pub limit: usize,
    /// Output JSON
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub json: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct FetchArgs {
    /// Page or work id (e.g., SZ09p0243, SKZW0001, KDZ01p0060, KDT02p0060)
    #[arg(long)]
    pub id: Option<String>,
    /// Alternative: search query to pick the best title match
    #[arg(long)]
    pub query: Option<String>,
    /// Output format: plain or tei
    #[arg(long)]
    pub format: Option<String>,
    /// Return full text (no slicing)
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub full: bool,
    /// Highlight string/regex pattern
    #[arg(long)]
    pub highlight: Option<String>,
    /// Interpret highlight as regex
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub highlight_regex: bool,
    /// Highlight prefix
    #[arg(long)]
    pub highlight_prefix: Option<String>,
    /// Highlight suffix
    #[arg(long)]
    pub highlight_suffix: Option<String>,
    /// Pagination: start char (inclusive)
    #[arg(long)]
    pub start_char: Option<usize>,
    /// Pagination: end char (exclusive)
    #[arg(long)]
    pub end_char: Option<usize>,
    /// Pagination: max chars
    #[arg(long)]
    pub max_chars: Option<usize>,
    /// Pagination: page index
    #[arg(long)]
    pub page: Option<usize>,
    /// Pagination: page size
    #[arg(long)]
    pub page_size: Option<usize>,
    /// Target lb n line number for context extraction
    #[arg(long)]
    pub line_number: Option<usize>,
    /// Number of lines before target line (default: 2)
    #[arg(long, default_value_t = 2)]
    pub context_before: usize,
    /// Number of lines after target line (default: 5)
    #[arg(long, default_value_t = 5)]
    pub context_after: usize,
    /// Number of lines before/after target line (deprecated, use context_before/context_after)
    #[arg(long)]
    pub context_lines: Option<usize>,
    /// Output JSON
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub json: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct SearchArgs {
    /// Query. Plain text (or `A|B`) is a phrase that ignores okurigana, return marks,
    /// punctuation, line breaks and CJK variants (白文 such as 六大無礙常瑜伽 works);
    /// text with other regex syntax is a regex over each extracted line.
    #[arg(long)]
    pub query: String,
    /// Maximum number of files to return
    #[arg(long, default_value_t = 20, aliases = ["limit", "rows"])]
    pub max_results: usize,
    /// Number of matching files to skip in the sorted results
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    /// Maximum matches per file
    #[arg(long, default_value_t = 5)]
    pub max_matches_per_file: usize,
    /// Output JSON
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub json: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct PipelineArgs {
    /// Query string (regular expression)
    #[arg(long)]
    pub query: String,
    /// Maximum number of files to return
    #[arg(long, default_value_t = 10, aliases = ["limit", "rows"])]
    pub max_results: usize,
    /// Number of matching files to skip in the sorted results
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    /// Maximum matches per file
    #[arg(long, default_value_t = 3)]
    pub max_matches_per_file: usize,
    /// Output JSON
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub json: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct WorkCatalogArgs {
    /// Optional title/author query
    #[arg(long)]
    pub query: Option<String>,
    /// Optional volume number
    #[arg(long)]
    pub volume: Option<String>,
    /// Max results
    #[arg(long, default_value_t = 20, aliases = ["max-results", "rows"])]
    pub limit: usize,
    /// Output JSON
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub json: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct CorrectionsArgs {
    /// Output JSON
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
    pub json: bool,
}

/// 叢書が決まったあとの操作。
#[derive(Debug, Clone)]
pub enum PrintCommand<'a> {
    TitleSearch(&'a TitleSearchArgs),
    Fetch(&'a FetchArgs),
    Search(&'a SearchArgs),
    Pipeline(&'a PipelineArgs),
    WorkCatalog(&'a WorkCatalogArgs),
    Corrections(&'a CorrectionsArgs),
}

/// `want_json` は、その命令の `--json` と全体の設定を合わせて JSON にするかを答える。
pub fn run(
    corpus: &'static PrintCorpus,
    command: PrintCommand<'_>,
    want_json: impl Fn(bool) -> bool,
) -> anyhow::Result<()> {
    let json = want_json(match &command {
        PrintCommand::TitleSearch(a) => a.json,
        PrintCommand::Fetch(a) => a.json,
        PrintCommand::Search(a) => a.json,
        PrintCommand::Pipeline(a) => a.json,
        PrintCommand::WorkCatalog(a) => a.json,
        PrintCommand::Corrections(a) => a.json,
    });
    if !corpus.available() {
        return print_missing(corpus, json);
    }
    match command {
        PrintCommand::TitleSearch(a) => title_search(corpus, &a.query, a.limit, json),
        PrintCommand::Fetch(a) => fetch(corpus, a, json),
        PrintCommand::Search(a) => search(
            corpus,
            &a.query,
            a.max_results,
            a.offset,
            a.max_matches_per_file,
            json,
        ),
        PrintCommand::Pipeline(a) => search(
            corpus,
            &a.query,
            a.max_results,
            a.offset,
            a.max_matches_per_file,
            json,
        ),
        PrintCommand::WorkCatalog(a) => work_catalog(corpus, a, json),
        PrintCommand::Corrections(_) => corrections(corpus, json),
    }
}

fn print_envelope(text: String, meta: serde_json::Value) -> anyhow::Result<()> {
    let envelope = json!({
        "jsonrpc": "2.0",
        "id": null,
        "result": {"content": [{"type": "text", "text": text}], "_meta": meta}
    });
    println!("{}", super::common::cli_json(&envelope)?);
    Ok(())
}

fn print_missing(corpus: &PrintCorpus, json: bool) -> anyhow::Result<()> {
    let message = corpus.missing_message();
    if !json {
        println!("{message}");
        return Ok(());
    }
    let envelope = json!({
        "jsonrpc": "2.0",
        "id": null,
        "result": {
            "content": [{"type": "text", "text": message}],
            "isError": true,
            "_meta": {
                "available": false,
                "error": {"category":"data_unavailable","code":"corpus_not_installed","field":"source","retryable":false}
            }
        }
    });
    println!("{}", super::common::cli_json(&envelope)?);
    Ok(())
}

fn title_search(corpus: &PrintCorpus, query: &str, limit: usize, json: bool) -> anyhow::Result<()> {
    let found = corpus.title_search(query, limit);
    let hits: Vec<crate::ScoredHit<'_>> = found
        .iter()
        .map(|(score, entry)| crate::ScoredHit {
            entry,
            score: *score,
        })
        .collect();
    super::common::print_title_search(&hits, json, super::common::TitleIdSource::EntryId, true)
}

fn search(
    corpus: &PrintCorpus,
    query: &str,
    max_results: usize,
    offset: usize,
    max_matches_per_file: usize,
    json: bool,
) -> anyhow::Result<()> {
    print!(
        "{}",
        search_to_string(
            corpus,
            query,
            max_results,
            offset,
            max_matches_per_file,
            json
        )?
    );
    Ok(())
}

/// 常駐 process からも使う、検索結果の組み立て。
pub fn search_to_string(
    corpus: &PrintCorpus,
    query: &str,
    max_results: usize,
    offset: usize,
    max_matches_per_file: usize,
    json: bool,
) -> anyhow::Result<String> {
    // Search every page, then cut, so the text view can say how many matched.
    let results = print_corpus_grep(
        corpus,
        &corpus.tei_root(),
        query,
        usize::MAX,
        max_matches_per_file,
    );
    let (results, total) = buddha_core::paginate_grep_results(results, offset, max_results);
    let fetch = format!("{}-fetch", corpus.slug);
    super::common::corpus_grep_summary_to_string(
        &fetch,
        Some(total),
        query,
        query,
        &results,
        &format!("Use {fetch} with id + lineNumber for context"),
        json,
        super::common::SearchExtra::None,
        None,
        offset,
        json!({"query":query,"maxResults":max_results,"maxMatchesPerFile":max_matches_per_file}),
    )
}

/// 頁の範囲が確定していない作品 ID では、エラーにせず書誌を示して終える。
fn print_work_without_pages(
    corpus: &PrintCorpus,
    entry: &ShinzenWorkEntry,
    json: bool,
) -> anyhow::Result<()> {
    let hint = format!(
        "{} is a bibliographic entry with an unresolved page range: {}. Search by title to find its text.",
        entry.id,
        corpus.citation(&entry.range.citation, Some(entry))
    );
    if !json {
        println!("{hint}");
        return Ok(());
    }
    print_envelope(
        hint.clone(),
        json!({
            "workId": entry.id,
            "work": shinzen_work_agent_view(entry),
            "hint": hint,
            "nextActions": [{
                "tool": corpus.tool("search"),
                "args": {"query": entry.title, "maxResults": 5, "maxMatchesPerFile": 3}
            }]
        }),
    )
}

fn fetch(corpus: &PrintCorpus, args: &FetchArgs, json: bool) -> anyhow::Result<()> {
    let catalog = corpus.catalog();
    let mut resolved_work: Option<&ShinzenWorkEntry> = None;
    let mut target = args.id.clone();
    if target.is_none() {
        target = args
            .query
            .as_deref()
            .and_then(|q| corpus.title_search(q, 1).into_iter().next())
            .map(|(_, hit)| hit.id);
    }
    if let Some(id) = target.as_deref().filter(|id| corpus.is_work_id(id)) {
        let Some(work) = catalog.work(id) else {
            anyhow::bail!("{} work not found: {id}", corpus.slug);
        };
        let Some(page_id) = shinzen_work_start_fetch_id(work) else {
            return print_work_without_pages(corpus, work, json);
        };
        resolved_work = Some(work);
        target = Some(page_id.to_string());
    }

    let path = target
        .as_deref()
        .and_then(|id| corpus.page_path(id))
        .ok_or_else(|| anyhow::anyhow!("{} text not found; check --id or --query", corpus.slug))?;
    let (volume, page) = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(parse_page_stem)
        .ok_or_else(|| anyhow::anyhow!("invalid page file name: {}", path.display()))?;
    let page_id = corpus.page_id(&volume, &page);

    let xml = std::fs::read_to_string(&path)?;
    if let Some(line) = args.line_number {
        super::common::validate_shinzen_line(&xml, line)?;
    }
    let output_format = args.format.as_deref().unwrap_or("plain");
    let (text, extraction_method) = if output_format == "tei" {
        (xml.clone(), "tei".to_string())
    } else {
        let lines = buddha_core::extract_shinzen_lines(&xml);
        let corrected = corrected_lines(corpus.source, &page_id, &lines);
        match args.line_number {
            Some(n) => {
                let before = args.context_lines.unwrap_or(args.context_before);
                let after = args.context_lines.unwrap_or(args.context_after);
                let text = lines
                    .iter()
                    .zip(&corrected)
                    .filter(|(l, _)| {
                        l.number >= n.saturating_sub(before) && l.number <= n.saturating_add(after)
                    })
                    .map(|(l, t)| format!("[{}] {t}", l.number))
                    .collect::<Vec<_>>()
                    .join("\n");
                (text, format!("line-context-{n}-{before}-{after}"))
            }
            None => (corrected.join("\n"), "full".to_string()),
        }
    };

    let slice = SliceArgs {
        page: args.page,
        page_size: args.page_size,
        start_char: args.start_char,
        end_char: args.end_char,
        max_chars: args.max_chars,
    };
    let sliced = if args.full {
        text.clone()
    } else {
        slice_text_cli(&text, &slice)
    };
    let total_chars = text.chars().count();
    let (returned_start, returned_end) = if args.full {
        (0, total_chars)
    } else {
        (
            slice.start().unwrap_or(0).min(total_chars),
            slice.end_bound(total_chars, sliced.chars().count()),
        )
    };
    let (sliced, highlighted, hl_positions) = apply_highlight(
        &sliced,
        args.highlight.as_deref(),
        args.highlight_regex,
        args.highlight_prefix.as_deref(),
        args.highlight_suffix.as_deref(),
        FuzzyMode::Whitespace,
    );
    if !json && !crate::text_mode() {
        println!("{sliced}");
        return Ok(());
    }

    let mut biblio = corpus.bibliography_at(&corpus.tei_root(), &volume, &page, args.line_number);
    let work = resolved_work.or_else(|| biblio.work_id.as_deref().and_then(|id| catalog.work(id)));
    if let Some(w) = resolved_work {
        biblio.citation = corpus.citation(&biblio.page_citation, Some(w));
        biblio.work_id = Some(w.id.clone());
        biblio.work_title = Some(w.title.clone());
        biblio.author = w.author.clone();
    }
    let (image_path, image_available) = resolve_page_image(
        corpus,
        extract_shinzen_graphic_url(&xml).as_deref(),
        &volume,
        &page,
    );
    let mut meta = json!({
        "totalLength": total_chars,
        "returnedStart": returned_start,
        "returnedEnd": returned_end,
        "truncated": returned_start > 0 || returned_end < total_chars,
        "sourcePath": path.to_string_lossy(),
        "extractionMethod": extraction_method,
        "matchedId": page_id,
        "matchedTitle": biblio.citation,
        "biblio": biblio,
        "work": work.map(shinzen_work_agent_view),
        "preferredCitation": biblio.citation,
        "resolvedFromWork": resolved_work.map(|w| &w.id),
        "volume": volume,
        "page": page,
        "imageNumber": biblio.image_number,
        "printedPage": biblio.printed_page,
        "imagePath": image_path,
        "imageAvailable": image_available,
        "lineNumber": args.line_number,
        "highlighted": (highlighted > 0).then_some(highlighted),
        "highlightPositions": (!hl_positions.is_empty()).then_some(hl_positions),
    });
    if returned_end < total_chars {
        meta["nextStartChar"] = json!(returned_end);
    }
    if !json {
        super::common::print_text_fetch(&meta, &sliced);
        return Ok(());
    }
    print_envelope(sliced, meta)
}

fn work_catalog(corpus: &PrintCorpus, args: &WorkCatalogArgs, json: bool) -> anyhow::Result<()> {
    let catalog = corpus.catalog().as_work_catalog(corpus);
    let results = search_shinzen_work_catalog(
        &catalog,
        args.query.as_deref(),
        args.volume.as_deref(),
        args.limit,
    );
    if !json {
        if results.is_empty() {
            println!(
                "No results. Try part of the title or an author, or use buddha {}-search for text.",
                corpus.slug
            );
        }
        for entry in results {
            println!(
                "{} {} [{}]",
                entry.id,
                corpus.citation(&entry.range.citation, Some(&entry)),
                entry.confidence
            );
        }
        return Ok(());
    }
    let next_actions = results
        .iter()
        .take(5)
        .map(|entry| match shinzen_work_start_fetch_id(entry) {
            Some(fetch_id) => json!({"tool":corpus.tool("fetch"),"args":{"id":entry.id,"maxChars":2000},"resolvedPageId":fetch_id}),
            None => json!({"tool":corpus.tool("search"),"args":{"query":entry.title,"maxResults":5,"maxMatchesPerFile":3},"reason":"metadata-only"}),
        })
        .collect::<Vec<_>>();
    print_envelope(
        format!("{} {} work catalog entries", results.len(), corpus.label),
        json!({
            "results": results.iter().map(shinzen_work_agent_view).collect::<Vec<_>>(),
            "totalCatalogEntries": catalog.entries.len(),
            "warnings": catalog.warnings,
            "nextActions": next_actions,
        }),
    )
}

fn corrections(corpus: &PrintCorpus, json: bool) -> anyhow::Result<()> {
    let corrections = load_page_corrections(&corpus.root());
    if json {
        return print_envelope(
            format!("{} {} corrections", corrections.len(), corpus.label),
            json!({"count": corrections.len(), "corrections": corrections}),
        );
    }
    for c in &corrections {
        println!(
            "{} L{}: {} → {}  (verified_by={})",
            c.page, c.line, c.old, c.new, c.verified_by
        );
    }
    Ok(())
}

/// 目録と頁の対応は `catalog/*.tsv` をそのまま読むので、索引の作成は要らない。
/// 以前の `*-index` / `*-work-catalog-index` を呼ぶ script のために、頁の一覧だけは書き出せる。
pub fn legacy_index(
    corpus: &PrintCorpus,
    root: Option<PathBuf>,
    out: Option<PathBuf>,
) -> anyhow::Result<()> {
    let entries = corpus.page_entries_at(&root.unwrap_or_else(|| corpus.tei_root()));
    match out {
        Some(out) => {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out, serde_json::to_vec(&entries)?)?;
            println!(
                "Wrote {} {} page entries to {}",
                entries.len(),
                corpus.label,
                out.display()
            );
        }
        None => println!(
            "{}: {} pages. Titles and pages are read from catalog/*.tsv; no index file is needed.",
            corpus.label,
            entries.len()
        ),
    }
    Ok(())
}
