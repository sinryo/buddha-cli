use anyhow::Result;
use buddha_core::text_utils::{
    compute_match_score_sanskrit, find_highlight_positions, is_subsequence, jaccard, normalized,
    phrase_regex_literal, token_jaccard, ws_cjk_variant_fuzzy_regex_literal, TEXT_PHRASE_GAP,
    XML_PHRASE_GAP,
};
use buddha_core::{
    build_cbeta_index, build_gretil_index, build_muktabodha_index, build_research_index,
    build_sarit_index, build_shinzen_index, build_shinzen_work_catalog, build_shoku_shinzen_index,
    build_shoku_shinzen_work_catalog, build_tipitaka_index, cbeta_gaiji_map_fast,
    cbeta_grep_ordered_page, extract_cbeta_juan, extract_cbeta_juan_plain,
    extract_cbeta_plain_from_snippet, extract_shinzen_context, extract_shinzen_graphic_url,
    extract_shinzen_text, extract_text, extract_text_around_line_asymmetric, extract_text_opts,
    find_shinzen_work_by_id, find_shinzen_work_for_bibliography, find_shinzen_work_for_page,
    gretil_grep, list_heads_cbeta, list_heads_generic, muktabodha_grep, research_grep,
    resolve_shinzen_bibliography_for_path, sarit_grep, search_shinzen_work_catalog, shinzen_grep,
    shinzen_preferred_citation, shinzen_work_agent_view, shinzen_work_start_fetch_id,
    shoku_shinzen_grep, shoku_shinzen_preferred_citation, tipitaka_grep, GrepOrder, IndexEntry,
    ShinzenWorkCatalog, SHINZEN_WORK_CATALOG_INDEX_VERSION,
};
use encoding_rs::Encoding;
use ewts::EwtsConverter;
use regex::Regex;
use reqwest::blocking::Client;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha1::{Digest, Sha1};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Version constant for the MCP server
const VERSION: &str = env!("CARGO_PKG_VERSION");
use buddha_core::path_resolver::{
    buddha_home, cache_dir, cbeta_root, find_exact_file_by_name, find_tipitaka_content_for_base,
    gretil_root, muktabodha_root, research_root, resolve_cbeta_path_by_id,
    resolve_gretil_path_direct, resolve_muktabodha_by_id, resolve_muktabodha_path_direct,
    resolve_research_by_id, resolve_research_path_direct, resolve_sarit_by_id,
    resolve_sarit_path_direct, resolve_shinzen_by_id, resolve_shinzen_path_direct,
    resolve_shoku_shinzen_by_id, resolve_shoku_shinzen_path_direct, resolve_tipitaka_by_id,
    sarit_root, shinzen_kunten_tei_root, shinzen_library_available, shoku_shinzen_kunten_tei_root,
    shoku_shinzen_library_available, tipitaka_root,
};

/// `BUDDHA_HINT_TOP`（legacy: `DAIZO_HINT_TOP`）から fetchSuggestions の件数を読む。
/// env 未設定・parse 失敗時は `default_n` を返す。env 読みは薄いラッパで、
/// 純粋ロジックは `hint_top_from` に分離してテスト可能にしている。
fn hint_top(default_n: usize) -> usize {
    let value = std::env::var("BUDDHA_HINT_TOP")
        .or_else(|_| std::env::var("DAIZO_HINT_TOP"))
        .ok();
    hint_top_from(value.as_deref(), default_n)
}

/// `hint_top` の純粋ロジック本体。`value` が `Some` かつ usize として parse できれば
/// その値を、そうでなければ `default_n` を返す。
/// 注意: 既存実装と同じく `"0"` は 0 として採用する（max(1) のクランプはしない）。
/// これにより `BUDDHA_HINT_TOP=0` で fetchSuggestions を完全に抑止できる後方互換を維持する。
fn hint_top_from(value: Option<&str>, default_n: usize) -> usize {
    value
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(default_n)
}

fn to_whitespace_fuzzy_literal(s: &str) -> String {
    // 連続した空白（改行含む）を \\s* に畳み込み、それ以外はリテラルとしてエスケープ
    let mut out = String::new();
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push_str("\\s*");
                in_ws = true;
            }
        } else {
            in_ws = false;
            out.push_str(&regex::escape(&ch.to_string()));
        }
    }
    out
}

fn cbeta_extract_lb_from_line_near(line: &str, anchor: Option<&str>) -> Option<String> {
    static LB_RE: OnceLock<Regex> = OnceLock::new();
    let re = LB_RE.get_or_init(|| Regex::new(r#"<lb\b[^>]*\bn\s*=\s*["']([^"']+)["']"#).unwrap());
    let lbs: Vec<(usize, String)> = re
        .captures_iter(line)
        .filter_map(|c| {
            let start = c.get(0).map(|m| m.start())?;
            let n = c.get(1).map(|m| m.as_str().to_string())?;
            Some((start, n))
        })
        .collect();
    if lbs.is_empty() {
        return None;
    }

    if let Some(anchor_text) = anchor.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(anchor_pos) = line.find(anchor_text) {
            return lbs
                .iter()
                .rev()
                .find(|(pos, _)| *pos <= anchor_pos)
                .map(|(_, n)| n.clone())
                .or_else(|| lbs.first().map(|(_, n)| n.clone()));
        }
    }

    lbs.first().map(|(_, n)| n.clone())
}

fn cbeta_extract_lb_from_line(line: &str) -> Option<String> {
    cbeta_extract_lb_from_line_near(line, None)
}

/// Matcher pattern for CBETA search: literal queries (and `|`-joined literals) become
/// phrases that tolerate markup, punctuation and line breaks; regex input is kept.
fn cbeta_match_pattern(q_raw: &str, compiled: &str) -> String {
    phrase_regex_literal(q_raw, XML_PHRASE_GAP).unwrap_or_else(|| compiled.to_string())
}

/// Highlight pattern for a literal query over extracted plain text (crosses line breaks).
fn plain_highlight_pattern(q_raw: &str) -> String {
    phrase_regex_literal(q_raw, TEXT_PHRASE_GAP)
        .unwrap_or_else(|| ws_cjk_variant_fuzzy_regex_literal(q_raw))
}

fn cbeta_part_arg(args: &serde_json::Value) -> Option<String> {
    let v = args.get("part")?;
    match v {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        serde_json::Value::Number(n) => n.as_u64().map(|u| u.to_string()),
        _ => None,
    }
}

fn should_focus_highlight(args: &serde_json::Value) -> bool {
    let full_flag = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
    let focus_hl = args
        .get("focusHighlight")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let has_target = args.get("lb").is_some() || args.get("lineNumber").is_some();
    let has_hard_slice = args.get("startChar").is_some()
        || args.get("endChar").is_some()
        || args.get("maxChars").is_some();
    !full_flag && focus_hl && !has_target && !has_hard_slice
}

// ============ MCP stdio framing ============

fn dbg_enabled() -> bool {
    std::env::var("BUDDHA_DEBUG")
        .or_else(|_| std::env::var("DAIZO_DEBUG"))
        .ok()
        .as_deref()
        == Some("1")
}
fn dbg_log(msg: &str) {
    if !dbg_enabled() {
        return;
    }
    let path = buddha_home().join("buddha-mcp.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{}", msg);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FramingMode {
    Lsp,
    Lines,
}

static MODE: OnceLock<FramingMode> = OnceLock::new();

fn set_mode(m: FramingMode) {
    let _ = MODE.set(m);
}
fn get_mode() -> FramingMode {
    *MODE.get().unwrap_or(&FramingMode::Lsp)
}

fn read_message(stdin: &mut impl BufRead) -> Result<Option<serde_json::Value>> {
    // Try to read one logical unit. Support two modes:
    // 1) LSP-style headers with Content-Length and blank line
    // 2) Single-line JSON (newline-delimited JSON)

    let mut line = String::new();
    let n = stdin.read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }

    let trimmed = line.trim_start();
    if trimmed.starts_with('{') {
        // newline-delimited JSON
        set_mode(FramingMode::Lines);
        dbg_log(&format!("[lines] {}", line.trim_end()));
        let v: serde_json::Value = serde_json::from_str(line.trim_end())?;
        return Ok(Some(v));
    }

    // Otherwise, collect headers until blank line, include the first line we read
    let mut headers = String::new();
    headers.push_str(&line);
    loop {
        if line == "\n" || line == "\r\n" || line.trim().is_empty() {
            break;
        }
        line.clear();
        let n = stdin.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        headers.push_str(&line);
        if line == "\n" || line == "\r\n" || line.trim().is_empty() {
            break;
        }
    }
    set_mode(FramingMode::Lsp);
    dbg_log(&format!(
        "[hdr]{}",
        headers.replace('\r', "\\r").replace('\n', "\\n")
    ));

    // parse Content-Length
    let mut content_length = 0usize;
    for hline in headers.lines() {
        let h = hline.trim();
        if h.to_lowercase().starts_with("content-length:") {
            if let Some(v) = h.split(':').nth(1) {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length == 0 {
        dbg_log("[body] skip len=0");
        return Ok(Some(serde_json::Value::Null));
    }
    let mut content = vec![0u8; content_length];
    stdin.read_exact(&mut content)?;
    dbg_log(&format!("[body-bytes]{}", content_length));
    let v: serde_json::Value = serde_json::from_slice(&content)?;
    Ok(Some(v))
}

fn write_message(stdout: &mut impl Write, v: &serde_json::Value) -> Result<()> {
    match get_mode() {
        FramingMode::Lines => {
            let body = serde_json::to_string(v)?;
            writeln!(stdout, "{}", body)?;
            stdout.flush()?;
            dbg_log(&format!("[send-lines] {} chars", body.len()));
        }
        FramingMode::Lsp => {
            let body = serde_json::to_vec(v)?;
            write!(
                stdout,
                "Content-Length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n",
                body.len()
            )?;
            stdout.write_all(&body)?;
            stdout.flush()?;
            dbg_log(&format!("[send-lsp] {} bytes", body.len()));
        }
    }
    Ok(())
}

/// Look up `primary` first, then `fallback`, returning `default_v` if neither is set.
fn env_usize_fb(primary: &str, fallback: &str, default_v: usize) -> usize {
    std::env::var(primary)
        .or_else(|_| std::env::var(fallback))
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(default_v)
}

fn default_max_chars() -> usize {
    env_usize_fb("BUDDHA_MCP_MAX_CHARS", "DAIZO_MCP_MAX_CHARS", 6000)
}
fn default_snippet_len() -> usize {
    env_usize_fb("BUDDHA_MCP_SNIPPET_LEN", "DAIZO_MCP_SNIPPET_LEN", 120)
}
fn default_auto_files() -> usize {
    env_usize_fb("BUDDHA_MCP_AUTO_FILES", "DAIZO_MCP_AUTO_FILES", 1)
}
fn default_auto_matches() -> usize {
    env_usize_fb("BUDDHA_MCP_AUTO_MATCHES", "DAIZO_MCP_AUTO_MATCHES", 1)
}
fn default_inline_max_chars() -> usize {
    env_usize_fb(
        "BUDDHA_MCP_INLINE_MAX_CHARS",
        "DAIZO_MCP_INLINE_MAX_CHARS",
        12_000,
    )
}

fn mcp_spill_dir() -> PathBuf {
    cache_dir().join("mcp-spill")
}

fn content_text_char_count(content: &[serde_json::Value]) -> usize {
    content
        .iter()
        .filter_map(|item| item.get("text").and_then(|v| v.as_str()))
        .map(|text| text.chars().count())
        .sum()
}

fn content_text_preview(content: &[serde_json::Value], max_chars: usize) -> String {
    let mut joined = String::new();
    for text in content
        .iter()
        .filter_map(|item| item.get("text").and_then(|v| v.as_str()))
    {
        if !joined.is_empty() {
            joined.push_str("\n\n");
        }
        joined.push_str(text);
        if joined.chars().count() >= max_chars {
            break;
        }
    }
    truncate_chars(&joined, max_chars)
}

fn spill_large_content_response(resp: serde_json::Value) -> serde_json::Value {
    let inline_max_chars = default_inline_max_chars();
    if inline_max_chars == 0 {
        return resp;
    }
    spill_large_content_response_to(resp, inline_max_chars, &mcp_spill_dir())
}

fn spill_large_content_response_to(
    mut resp: serde_json::Value,
    inline_max_chars: usize,
    spill_dir: &Path,
) -> serde_json::Value {
    if inline_max_chars == 0 {
        return resp;
    }

    let Some(content) = resp
        .pointer("/result/content")
        .and_then(|v| v.as_array())
        .cloned()
    else {
        return resp;
    };

    let total_text_chars = content_text_char_count(&content);
    if total_text_chars <= inline_max_chars {
        return resp;
    }

    ensure_dir(spill_dir);
    let content_bytes = serde_json::to_vec(&content).unwrap_or_default();
    let mut hasher = Sha1::new();
    hasher.update(&content_bytes);
    let digest = format!("{:x}", hasher.finalize());
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let filename = format!("{}-{}.json", now_ms, &digest[..12]);
    let path = spill_dir.join(filename);
    let file_uri = url::Url::from_file_path(&path)
        .ok()
        .map(|u| u.to_string())
        .unwrap_or_else(|| format!("file://{}", path.to_string_lossy()));

    let payload = json!({
        "version": 1,
        "stored": "mcp_result_content",
        "totalTextChars": total_text_chars,
        "inlineThresholdChars": inline_max_chars,
        "content": content,
    });
    if fs::write(
        &path,
        serde_json::to_vec_pretty(&payload).unwrap_or_default(),
    )
    .is_err()
    {
        return resp;
    }

    let preview_chars = std::cmp::min(inline_max_chars, 1200);
    let preview = content_text_preview(
        payload
            .get("content")
            .and_then(|v| v.as_array())
            .map(|v| v.as_slice())
            .unwrap_or(&[]),
        preview_chars,
    );
    let replacement_text = format!(
        "Large MCP response content was stored outside the inline response.\npath: {}\nuri: {}\ntextChars: {}\ninlineThresholdChars: {}\n\nPreview:\n{}",
        path.to_string_lossy(),
        file_uri,
        total_text_chars,
        inline_max_chars,
        preview
    );

    if let Some(result) = resp.get_mut("result").and_then(|v| v.as_object_mut()) {
        result.insert(
            "content".to_string(),
            json!([{ "type": "text", "text": replacement_text }]),
        );
        let meta = result
            .entry("_meta".to_string())
            .or_insert_with(|| json!({}));
        if !meta.is_object() {
            *meta = json!({});
        }
        if let Some(meta_obj) = meta.as_object_mut() {
            meta_obj.insert(
                "spilledContent".to_string(),
                json!({
                    "reason": "inline_text_chars_exceeded",
                    "path": path.to_string_lossy(),
                    "uri": file_uri,
                    "textChars": total_text_chars,
                    "inlineThresholdChars": inline_max_chars,
                    "previewChars": preview_chars,
                }),
            );
        }
    }

    resp
}

#[derive(Deserialize)]
struct Request {
    id: serde_json::Value,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

// ============ Paths & cache (via buddha-core::path_resolver) ============
fn ensure_dir(p: &Path) {
    let _ = fs::create_dir_all(p);
}

fn search_snippet(context: &str) -> String {
    static TAGS: OnceLock<Regex> = OnceLock::new();
    TAGS.get_or_init(|| Regex::new(r"<[^>]*>").unwrap())
        .replace_all(context, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn load_index(path: &Path) -> Option<Vec<IndexEntry>> {
    buddha_core::fast_search::load_index_entries_fast(path)
}

fn save_index(path: &Path, entries: &Vec<IndexEntry>) -> Result<()> {
    ensure_dir(path.parent().unwrap());
    buddha_core::fast_search::write_index_entries_with_bin(path, entries);
    Ok(())
}

// ============ Tool handlers ============

const LATEST_MCP_PROTOCOL: &str = "2025-11-25";
const SUPPORTED_MCP_PROTOCOLS: &[&str] = &[
    LATEST_MCP_PROTOCOL,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

fn handle_initialize(id: serde_json::Value, params: &serde_json::Value) -> serde_json::Value {
    let requested = params
        .get("protocolVersion")
        .and_then(|value| value.as_str());
    let protocol_version = requested
        .filter(|version| SUPPORTED_MCP_PROTOCOLS.contains(version))
        .unwrap_or(LATEST_MCP_PROTOCOL);
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": { "name": "buddha-mcp", "title": "Buddha Text Research", "version": VERSION },
            "instructions": "Use fetch directly for recognized IDs (T/DN/SZ/SZW/SKZ/SKZW). Use verify to confirm quotations. If the corpus is unknown, omit source in search. For title lookup call resolve. Otherwise call search, then execute only the most relevant returned nextAction with lineNumber+highlight. Read structuredContent.text when present, otherwise content. Prefer format=plain and bounded maxChars; continue from structuredContent.page.nextStartChar. Treat result.isError=true as failure, follow nextActions once, and never retry unchanged validation arguments. When retryable=true, retry at most once after a short delay, then stop and report. Use work_catalog first for a work title or author in shinzen/shoku_shinzen."
        }
    })
}

fn tools_list() -> Vec<serde_json::Value> {
    if crate::unified::is_unified_mode() {
        return crate::unified::unified_tools_list();
    }
    legacy_tools_list()
}

fn legacy_tools_list() -> Vec<serde_json::Value> {
    vec![
        tool("buddha_version", "Get buddha-mcp server version and build information. Use this to check compatibility and troubleshoot issues.", json!({"type":"object","properties":{}})),
        tool("buddha_usage", "Usage guidance for AI (low-token). FAST PATH: use direct IDs when known. Local corpora: CBETA (T0001/T0262), Tipitaka (DN1/MN1), GRETIL (saddharmapuNDarIka), SARIT (file stem), MUKTABODHA (file stem). Online: SAT, JOZEN, Tibetan (tibetan_search).", json!({"type":"object","properties":{}})),
        tool("buddha_system_prompt", "System prompt template for search, fetch, nextActions, and quotation verification.", json!({"type":"object","properties":{}})),
        tool("buddha_profile", "Run an in-process benchmark for a tool call and return timing stats (warm cache). Use for performance measurement.", json!({"type":"object","properties":{
            "tool":{"type":"string","description":"Tool name to call (e.g., cbeta_search, cbeta_fetch, buddha_resolve)."},
            "arguments":{"type":"object","description":"Arguments object passed to the tool."},
            "iterations":{"type":"number","description":"Measured iterations (default: 10)."},
            "warmup":{"type":"number","description":"Warmup iterations (default: 1)."},
            "includeSamples":{"type":"boolean","description":"Include per-iteration samples in _meta (default: false)."}
        },"required":["tool","arguments"]})),
        tool("buddha_resolve", "Resolve a user query (title/alias/ID) to candidate corpus IDs and recommended next tool calls. Use this when you don't know which corpus/ID to use.", json!({"type":"object","properties":{
            "query":{"type":"string","description":"User query (title/alias/ID). Examples: '法華経', 'T0262', 'DN1', 'vajracchedikA'."},
            "sources":{"type":"array","items":{"type":"string","enum":["cbeta","tipitaka","gretil","sarit","muktabodha","shinzen","shoku_shinzen"]},"description":"Search scope. Default: all local corpora."},
            "limitPerSource":{"type":"number","description":"Max candidates per source (default: 5)"},
            "limit":{"type":"number","description":"Max total candidates (default: 10)"},
            "preferSource":{"type":"string","description":"Optional local-corpus ranking bias, including shinzen or shoku_shinzen"},
            "minScore":{"type":"number","description":"Filter out candidates below this score (default: 0.1)"}
        },"required":["query"]})),
        tool("cbeta_fetch", "Retrieve CBETA text by ID/part. FAST: If Taisho number is known (e.g. T0001, T0262 for Lotus Sutra), use id directly without search. Supports low-cost slices via id+lb (preferred) or id+lineNumber (XML line). TIP: Always pass 'highlight' with search term when fetching context!", json!({"type":"object","properties":{
            "id":{"type":"string","description":"Taisho number (e.g. T0001, T0262). Use this directly if known - much faster than query!"},
            "query":{"type":"string","description":"Fuzzy title search (slower). Prefer id if Taisho number is known."},
            "part":{"type":"string","description":"Juan/part number (e.g. '001'). Use for long texts."},
            "lb":{"type":"string","description":"CBETA line break marker n=... (e.g. '0114b27'). More stable than XML lineNumber."},
            "headIndex":{"type":"number","description":"Extract section by <head> index (0-based)."},
            "headQuery":{"type":"string","description":"Extract section by <head> substring match (e.g., '方便品')."},
            "includeNotes":{"type":"boolean"},
            "format":{"type":"string","description":"Output format. Use 'plain' for readable plain text (gaiji resolved, teiHeader excluded, line breaks preserved). Default keeps current behavior."},
            "full":{"type":"boolean","description":"Return full text without slicing"},
            "focusHighlight":{"type":"boolean","description":"If highlight is provided and no lb/lineNumber is specified, focus output around the first highlight match (default true)."},
            "highlight":{"type":"string","description":"Highlight string or regex pattern (used with lineNumber-based context)"},
            "highlightRegex":{"type":"boolean","description":"Interpret highlight as regex (default false)"},
            "highlightPrefix":{"type":"string","description":"Prefix marker for highlights (default \">>> \")"},
            "highlightSuffix":{"type":"string","description":"Suffix marker for highlights (default \" <<<\")"},
            "headingsLimit":{"type":"number"},
            "startChar":{"type":"number"},"endChar":{"type":"number"},"maxChars":{"type":"number"},
            "page":{"type":"number"},"pageSize":{"type":"number"},
            "lineNumber":{"type":"number","description":"Target XML line number for context extraction (from *_search). Prefer lb when available."},
            "contextBefore":{"type":"number","description":"Number of lines before target line (default: 2)"},
            "contextAfter":{"type":"number","description":"Number of lines after target line (default: 5)"},
            "contextLines":{"type":"number","description":"Number of lines before/after target line (deprecated, use contextBefore/contextAfter)"}
        }})),
        tool("cbeta_search", "Search CBETA text by phrase or regex. Use matching locations to fetch context; use offset to continue.", json!({"type":"object","properties":{
            "query":{"type":"string","description":"Phrase (plain text or A|B; crosses line breaks, markup, punctuation and CJK variants) or regular expression"},
            "maxResults":{"type":"number","description":"Maximum number of files to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per file (default: 5)"},
            "sort":{"type":"string","enum":["canon","matches"],"description":"canon (default): Taishō first by text number; matches: most hits first"}
        },"required":["query"]})),
        tool("cbeta_title_search", "Title-based search in CBETA corpus. Note: If Taisho number is already known (e.g. T0262), skip search and use cbeta_fetch directly with id!", json!({"type":"object","properties":{"query":{"type":"string","description":"Title to search. If you already know Taisho number, use cbeta_fetch with id instead."},"limit":{"type":"number"}},"required":["query"]})),
        tool("cbeta_pipeline", "CBETA summarize/context pipeline; set autoFetch=false for summary-only (see cbeta_search _meta.pipelineHint)", json!({"type":"object","properties":{
            "query":{"type":"string"},
            "maxResults":{"type":"number"},
            "maxMatchesPerFile":{"type":"number"},
            "contextBefore":{"type":"number"},
            "contextAfter":{"type":"number"},
            "autoFetch":{"type":"boolean"},
            "autoFetchFiles":{"type":"number","description":"Auto-fetch top N files (default 1 when autoFetch=true)"},
            "includeMatchLine":{"type":"boolean","description":"Include the matched line in auto-fetched context (default true)"},
            "includeHighlightSnippet":{"type":"boolean","description":"Include a short highlight snippet before each context (default true)"},
            "snippetPrefix":{"type":"string","description":"Prefix for highlight snippets in pipeline (default \">>> \")"},
            "snippetSuffix":{"type":"string","description":"Suffix for highlight snippets in pipeline (default '')"},
            "highlight":{"type":"string","description":"Highlight string or regex pattern inside contexts"},
            "highlightRegex":{"type":"boolean","description":"Interpret highlight as regex (default false)"},
            "highlightPrefix":{"type":"string","description":"Prefix marker for highlights (default from env or \">>> \")"},
            "highlightSuffix":{"type":"string","description":"Suffix marker for highlights (default from env or \" <<<\")"},
            "full":{"type":"boolean"},
            "includeNotes":{"type":"boolean"}
        },"required":["query"]})),
        tool(
            "sat_detail",
            "Fetch SAT detail by useid. Use sat_search to get useid (startid) then call sat_detail/sat_fetch to retrieve text.",
            json!({"type":"object","properties":{"useid":{"type":"string"},"key":{"type":"string"},"startChar":{"type":"number"},"maxChars":{"type":"number"}},"required":["useid"]}),
        ),
        tool(
            "sat_fetch",
            "Fetch SAT page text (prefer useid over URL). Use sat_search to get useid (startid).",
            json!({"type":"object","properties":{
            "url":{"type":"string"},
            "useid":{"type":"string"},
            "startChar":{"type":"number"},
            "maxChars":{"type":"number"}
        }})),
        tool(
            "sat_pipeline",
            "SAT pipeline: search (wrap7) -> pick best hit -> auto-fetch detail text. Use when you want the best matching text content immediately (single best).",
            json!({"type":"object","properties":{
            "query":{"type":"string"},
            "exact":{"type":"boolean","description":"If true (default), quote the query for phrase search."},
            "rows":{"type":"number"},
            "offs":{"type":"number"},
            "fields":{"type":"string"},
            "fq":{"type":"array","items":{"type":"string"}},
            "startChar":{"type":"number"},
            "maxChars":{"type":"number"}
        },"required":["query"]}),
        ),
		        tool("sat_search", "Search SAT Taisho Shinshu Daizokyo text database (online). Returns _meta.results (raw docs) AND _meta.fetchSuggestions (use sat_detail/sat_fetch with useid). Tip: filter by Taisho id range using fq (e.g., fq:[\"id:[T2000 TO T2920]\"] for Japanese compositions T56-T85).", json!({"type":"object","properties":{
		            "query":{"type":"string"},
		            "rows":{"type":"number"},
		            "offs":{"type":"number"},
		            "exact":{"type":"boolean"},
	            "titlesOnly":{"type":"boolean"},
		            "fields":{"type":"string"},
		            "fq":{"type":"array","items":{"type":"string"}},
		            "autoFetch":{"type":"boolean"}
		        },"required":["query"]})),
	        tool("jozen_search", "Search Jodo Shu Zensho text database (online). Returns _meta.results and _meta.fetchSuggestions (use jozen_fetch with lineno).", json!({"type":"object","properties":{
	            "query":{"type":"string","description":"Search keyword(s). Separate words by space for AND search."},
	            "page":{"type":"number","description":"Page number (1-based). Default: 1."},
	            "maxResults":{"type":"number","description":"Max results to return from that page (<=50). Default: 20."},
	            "maxSnippetChars":{"type":"number","description":"Max snippet length in characters. Default: BUDDHA_MCP_SNIPPET_LEN or 120."}
	        },"required":["query"]})),
	        tool("jozen_fetch", "Fetch Jodo Shu Zensho detail page by lineno (online). Returns page text with line IDs.", json!({"type":"object","properties":{
	            "lineno":{"type":"string","description":"Line/page id (e.g., 'J01_0200B19' or 'J01_0200')"},
	            "startChar":{"type":"number"},
	            "maxChars":{"type":"number"}
	        },"required":["lineno"]})),
	        tool("tibetan_search", "Full-text search over Tibetan corpora (online). Use this when you want Tibetan full-text search without downloading corpora. Sources: adarshah, buda.", json!({"type":"object","properties":{
	            "query":{"type":"string","description":"Search query. Tibetan Unicode or EWTS/Wylie accepted (we may auto-convert EWTS to Unicode)."},
	            "sources":{"type":"array","items":{"type":"string","enum":["adarshah","buda"]},"description":"Search backends. Default: ['adarshah','buda']."},
	            "limit":{"type":"number","description":"Max total results (default: 10)"},
            "exact":{"type":"boolean","description":"If true (default), prefer phrase/exact behavior when supported by the backend (currently BUDA)."},
            "maxSnippetChars":{"type":"number","description":"Max snippet length in characters (default: 240). Use 0 to disable truncation."},
            "wildcard":{"type":"boolean","description":"Adarshah-only: wildcard search (default false)."}
        },"required":["query"]})),
        tool("tipitaka_fetch", "Retrieve Tipitaka text. FAST: Use Nikāya codes directly (DN, MN, SN, AN, KN) without search. Examples: DN1, MN1, SN1, AN1. Or use file stems like s0101m.mul.", json!({"type":"object","properties":{
            "id":{"type":"string","description":"Nikāya code (DN, MN, SN, AN, KN) with optional number (e.g., DN1, MN1) or file stem (e.g., s0101m.mul). Use directly for fast access!"},
            "query":{"type":"string","description":"Fuzzy title search (slower). Prefer id if Nikāya code is known."},
            "headIndex":{"type":"number"},
            "headQuery":{"type":"string"},
            "headingsLimit":{"type":"number"},
            "highlight":{"type":"string","description":"Highlight string or regex pattern (used with lineNumber-based context)"},
            "highlightRegex":{"type":"boolean","description":"Interpret highlight as regex (default false)"},
            "highlightPrefix":{"type":"string","description":"Prefix marker for highlights (default from env or '>>> ')"},
            "highlightSuffix":{"type":"string","description":"Suffix marker for highlights (default from env or ' <<<')"},
            "startChar":{"type":"number"},
            "endChar":{"type":"number"},
            "maxChars":{"type":"number"},
            "page":{"type":"number"},
            "pageSize":{"type":"number"},
            "lineNumber":{"type":"number","description":"Target line number for context extraction"},
            "contextBefore":{"type":"number","description":"Number of lines before target line (default: 2)"},
            "contextAfter":{"type":"number","description":"Number of lines after target line (default: 5)"},
            "contextLines":{"type":"number","description":"Number of lines before/after target line (deprecated, use contextBefore/contextAfter)"}
        }})),
        tool("tipitaka_search", "Search TIPITAKA text by phrase or regex. Use matching locations to fetch context; use offset to continue.", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal Pali/Sanskrit queries only."},
            "query":{"type":"string","description":"Regular expression pattern to search for"},
            "maxResults":{"type":"number","description":"Maximum number of files to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per file (default: 5)"}
        },"required":["query"]})),
        tool("tipitaka_title_search", "Title-based search in Tipitaka corpus. Note: If Nikāya code is known (DN, MN, SN, AN, KN), skip search and use tipitaka_fetch directly with id!", json!({"type":"object","properties":{"query":{"type":"string","description":"Title to search. If you know Nikāya code, use tipitaka_fetch with id instead."},"limit":{"type":"number"}},"required":["query"]})),
        // GRETIL (Sanskrit TEI)
        tool("gretil_title_search", "Title-based search in GRETIL corpus. Note: If text name is known, skip search and use gretil_fetch directly with id!", json!({"type":"object","properties":{"query":{"type":"string","description":"Title to search. If you know the file stem (e.g., 'saddharmapuNDarIka'), use gretil_fetch with id instead."},"limit":{"type":"number"}},"required":["query"]})),
        tool("gretil_search", "Search GRETIL text by phrase or regex. Use matching locations to fetch context; use offset to continue.", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal Pali/Sanskrit queries only."},
            "query":{"type":"string","description":"Regular expression pattern to search for"},
            "maxResults":{"type":"number","description":"Maximum number of files to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per file (default: 5)"}
        },"required":["query"]})),
        tool("gretil_fetch", "Retrieve GRETIL Sanskrit text by ID. FAST ACCESS: Use id directly (e.g., 'saddharmapuNDarIka', 'vajracchedikA', 'prajJApAramitAhRdayasUtra'). File stems follow sa_<textname>.xml pattern; you can omit 'sa_' prefix.", json!({"type":"object","properties":{
            "id":{"type":"string"},
            "query":{"type":"string"},
            "headIndex":{"type":"number","description":"Extract section by <head> index (0-based)."},
            "headQuery":{"type":"string","description":"Extract section by <head> substring match."},
            "includeNotes":{"type":"boolean"},
            "full":{"type":"boolean","description":"Return full text without slicing"},
            "highlight":{"type":"string","description":"Highlight string or regex pattern (used with lineNumber-based context)"},
            "highlightRegex":{"type":"boolean","description":"Interpret highlight as regex (default false)"},
            "highlightPrefix":{"type":"string","description":"Prefix marker for highlights (default '>>> ')"},
            "highlightSuffix":{"type":"string","description":"Suffix marker for highlights (default ' <<<')"},
            "headingsLimit":{"type":"number"},
            "startChar":{"type":"number"},"endChar":{"type":"number"},"maxChars":{"type":"number"},
            "page":{"type":"number"},"pageSize":{"type":"number"},
            "lineNumber":{"type":"number","description":"Target line number for context extraction"},
            "contextBefore":{"type":"number","description":"Number of lines before target line (default: 2)"},
            "contextAfter":{"type":"number","description":"Number of lines after target line (default: 5)"},
            "contextLines":{"type":"number","description":"Number of lines before/after target line (deprecated, use contextBefore/contextAfter)"}
        }})),
        tool("gretil_pipeline", "GRETIL summarize/context pipeline; set autoFetch=false for summary-only (see gretil_search _meta.pipelineHint)", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal Pali/Sanskrit queries only."},
            "query":{"type":"string"},
            "maxResults":{"type":"number"},
            "maxMatchesPerFile":{"type":"number"},
            "contextBefore":{"type":"number"},
            "contextAfter":{"type":"number"},
            "autoFetch":{"type":"boolean"},
            "autoFetchFiles":{"type":"number","description":"Auto-fetch top N files (default 1 when autoFetch=true)"},
            "includeMatchLine":{"type":"boolean","description":"Include the matched line in auto-fetched context (default true)"},
            "includeHighlightSnippet":{"type":"boolean","description":"Include a short highlight snippet before each context (default true)"},
            "snippetPrefix":{"type":"string","description":"Prefix for highlight snippets in pipeline (default '>>> ')"},
            "snippetSuffix":{"type":"string","description":"Suffix for highlight snippets in pipeline (default '')"},
            "highlight":{"type":"string","description":"Highlight string or regex pattern inside contexts"},
            "highlightRegex":{"type":"boolean","description":"Interpret highlight as regex (default false)"},
            "highlightPrefix":{"type":"string","description":"Prefix marker for highlights (default from env or '>>> ')"},
            "highlightSuffix":{"type":"string","description":"Suffix marker for highlights (default from env or ' <<<')"},
            "full":{"type":"boolean"},
            "includeNotes":{"type":"boolean"}
        },"required":["query"]})),
        // SARIT (TEI P5)
        tool("sarit_title_search", "Title-based search in SARIT corpus. Note: If file stem is known, skip search and use sarit_fetch directly with id!", json!({"type":"object","properties":{"query":{"type":"string","description":"Title to search. If you know the file stem (e.g., 'asvaghosa-buddhacarita'), use sarit_fetch with id instead."},"limit":{"type":"number"}},"required":["query"]})),
        tool("sarit_search", "Search SARIT text by phrase or regex. Use matching locations to fetch context; use offset to continue.", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal Pali/Sanskrit queries only."},
            "query":{"type":"string","description":"Regular expression pattern to search for"},
            "maxResults":{"type":"number","description":"Maximum number of files to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per file (default: 5)"}
        },"required":["query"]})),
        tool("sarit_fetch", "Retrieve SARIT TEI P5 text by ID. FAST ACCESS: Use id directly (file stem). Tries both repository root and transliterated/ subdir.", json!({"type":"object","properties":{
            "id":{"type":"string"},
            "query":{"type":"string"},
            "headIndex":{"type":"number","description":"Extract section by <head> index (0-based)."},
            "headQuery":{"type":"string","description":"Extract section by <head> substring match."},
            "includeNotes":{"type":"boolean"},
            "full":{"type":"boolean","description":"Return full text without slicing"},
            "highlight":{"type":"string","description":"Highlight string or regex pattern (used with lineNumber-based context)"},
            "highlightRegex":{"type":"boolean","description":"Interpret highlight as regex (default false)"},
            "highlightPrefix":{"type":"string","description":"Prefix marker for highlights (default '>>> ')"},
            "highlightSuffix":{"type":"string","description":"Suffix marker for highlights (default ' <<<')"},
            "headingsLimit":{"type":"number"},
            "startChar":{"type":"number"},"endChar":{"type":"number"},"maxChars":{"type":"number"},
            "page":{"type":"number"},"pageSize":{"type":"number"},
            "lineNumber":{"type":"number","description":"Target line number for context extraction"},
            "contextBefore":{"type":"number","description":"Number of lines before target line (default: 2)"},
            "contextAfter":{"type":"number","description":"Number of lines after target line (default: 5)"},
            "contextLines":{"type":"number","description":"Number of lines before/after target line (deprecated, use contextBefore/contextAfter)"}
        }})),
        tool("sarit_pipeline", "SARIT summarize/context pipeline; set autoFetch=false for summary-only (see sarit_search _meta.pipelineHint)", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal Pali/Sanskrit queries only."},
            "query":{"type":"string"},
            "maxResults":{"type":"number"},
            "maxMatchesPerFile":{"type":"number"},
            "contextBefore":{"type":"number"},
            "contextAfter":{"type":"number"},
            "autoFetch":{"type":"boolean"},
            "autoFetchFiles":{"type":"number","description":"Auto-fetch top N files (default 1 when autoFetch=true)"},
            "includeMatchLine":{"type":"boolean","description":"Include the matched line in auto-fetched context (default true)"},
            "includeHighlightSnippet":{"type":"boolean","description":"Include a short highlight snippet before each context (default true)"},
            "snippetPrefix":{"type":"string","description":"Prefix for highlight snippets in pipeline (default '>>> ')"},
            "snippetSuffix":{"type":"string","description":"Suffix for highlight snippets in pipeline (default '')"},
            "highlight":{"type":"string","description":"Highlight string or regex pattern inside contexts"},
            "highlightRegex":{"type":"boolean","description":"Interpret highlight as regex (default false)"},
            "highlightPrefix":{"type":"string","description":"Prefix marker for highlights (default from env or '>>> ')"},
            "highlightSuffix":{"type":"string","description":"Suffix marker for highlights (default from env or ' <<<')"},
            "full":{"type":"boolean"},
            "includeNotes":{"type":"boolean"}
        },"required":["query"]})),
        // SHINZEN (真言宗全書)
        tool("shinzen_title_search", "Title/page search in local SHINZEN 真言宗全書 corpus. If page ID is known, use shinzen_fetch directly.", json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"number"}},"required":["query"]})),
        tool("shinzen_search", "Search SHINZEN text by phrase or regex. Use matching locations to fetch context; use offset to continue.", json!({"type":"object","properties":{
            "query":{"type":"string","description":"Regular expression pattern to search for"},
            "maxResults":{"type":"number","description":"Maximum number of pages to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per page (default: 5)"}
        },"required":["query"]})),
        tool("shinzen_work_catalog", "Search the precomputed SHINZEN work catalog: work title, author, page range, summary, and evidence.", json!({"type":"object","properties":{
            "query":{"type":"string","description":"Optional title/author query"},
            "volume":{"type":"string","description":"Optional SHINZEN volume number"},
            "limit":{"type":"number","description":"Maximum entries to return (default: 20)"}
        }})),
        tool("shinzen_fetch", "Retrieve SHINZEN page text by ID (e.g. SZ09p0243). Supports lineNumber context and format=plain|tei.", json!({"type":"object","properties":{
            "id":{"type":"string"},
            "query":{"type":"string"},
            "format":{"type":"string"},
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
        }})),
        tool("shinzen_pipeline", "SHINZEN summarize/context pipeline; set autoFetch=false for summary-only.", json!({"type":"object","properties":{
            "query":{"type":"string"},
            "maxResults":{"type":"number"},
            "maxMatchesPerFile":{"type":"number"},
            "autoFetch":{"type":"boolean"}
        },"required":["query"]})),
        // SHOKU_SHINZEN (続真言宗全書)
        tool("shoku_shinzen_title_search", "Title/page search in local SHOKU_SHINZEN 続真言宗全書 corpus. If page ID is known (SKZ..p..), use shoku_shinzen_fetch directly.", json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"number"}},"required":["query"]})),
        tool("shoku_shinzen_search", "Fast regex search over extracted SHOKU_SHINZEN line text; use shoku_shinzen_fetch with id+lineNumber+highlight.", json!({"type":"object","properties":{
            "query":{"type":"string","description":"Regular expression pattern to search for"},
            "maxResults":{"type":"number","description":"Maximum number of files to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per file (default: 5)"}
        },"required":["query"]})),
        tool("shoku_shinzen_work_catalog", "Search the 続真言宗全書 work catalog by title, author, or volume. Resolved SKZW works include fetch nextActions; metadata-only works include search nextActions.", json!({"type":"object","properties":{
            "query":{"type":"string","description":"Optional title/author query"},
            "volume":{"type":"string","description":"Optional volume number"},
            "limit":{"type":"number","description":"Maximum entries to return (default: 20)"}
        }})),
        tool("shoku_shinzen_fetch", "Retrieve SHOKU_SHINZEN page text by ID (e.g. SKZ09p0243). Supports lineNumber context and format=plain|tei.", json!({"type":"object","properties":{
            "id":{"type":"string"},
            "query":{"type":"string"},
            "format":{"type":"string","enum":["plain","tei"]},
            "full":{"type":"boolean"},
            "highlight":{"type":"string"},
            "highlightRegex":{"type":"boolean"},
            "highlightPrefix":{"type":"string"},
            "highlightSuffix":{"type":"string"},
            "startChar":{"type":"number"},
            "endChar":{"type":"number"},
            "maxChars":{"type":"number"},
            "page":{"type":"number"},
            "pageSize":{"type":"number"},
            "lineNumber":{"type":"number"},
            "contextBefore":{"type":"number"},
            "contextAfter":{"type":"number"}
        },"required":[]})),
        tool("shoku_shinzen_pipeline", "SHOKU_SHINZEN summarize/context pipeline.", json!({"type":"object","properties":{
            "query":{"type":"string"},
            "maxResults":{"type":"number"},
            "maxMatchesPerFile":{"type":"number"}
        },"required":["query"]})),
        // MUKTABODHA
        tool("muktabodha_title_search", "Title-based search in MUKTABODHA Sanskrit library (IAST). If file stem is known, use muktabodha_fetch with id.", json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"number"}},"required":["query"]})),
        tool("muktabodha_search", "Search MUKTABODHA text by phrase or regex. Use matching locations to fetch context; use offset to continue.", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal Pali/Sanskrit queries only."},
            "query":{"type":"string","description":"Regular expression pattern to search for"},
            "maxResults":{"type":"number","description":"Maximum number of files to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per file (default: 5)"}
        },"required":["query"]})),
        tool("muktabodha_fetch", "Retrieve MUKTABODHA text by ID (file stem). Supports both .xml (TEI) and .txt files.", json!({"type":"object","properties":{
            "id":{"type":"string"},
            "query":{"type":"string"},
            "includeNotes":{"type":"boolean"},
            "full":{"type":"boolean"},
            "highlight":{"type":"string"},
            "highlightRegex":{"type":"boolean"},
            "highlightPrefix":{"type":"string"},
            "highlightSuffix":{"type":"string"},
            "headingsLimit":{"type":"number"},
            "startChar":{"type":"number"},"endChar":{"type":"number"},"maxChars":{"type":"number"},
            "page":{"type":"number"},"pageSize":{"type":"number"},
            "lineNumber":{"type":"number"},
            "contextBefore":{"type":"number"},
            "contextAfter":{"type":"number"},
            "contextLines":{"type":"number"}
        }})),
        tool("muktabodha_pipeline", "MUKTABODHA summarize/context pipeline; set autoFetch=false for summary-only.", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal Pali/Sanskrit queries only."},
            "query":{"type":"string"},
            "maxResults":{"type":"number"},
            "maxMatchesPerFile":{"type":"number"},
            "contextBefore":{"type":"number"},
            "contextAfter":{"type":"number"},
            "autoFetch":{"type":"boolean"},
            "autoFetchFiles":{"type":"number"},
            "includeMatchLine":{"type":"boolean"},
            "includeHighlightSnippet":{"type":"boolean"},
            "snippetPrefix":{"type":"string"},
            "snippetSuffix":{"type":"string"},
            "highlight":{"type":"string"},
            "highlightRegex":{"type":"boolean"},
            "highlightPrefix":{"type":"string"},
            "highlightSuffix":{"type":"string"},
            "full":{"type":"boolean"},
            "includeNotes":{"type":"boolean"}
        },"required":["query"]})),
        // RESEARCH
        tool("research_title_search", "Title-based search in local RESEARCH collections ($BUDDHA_DIR/RESEARCH).", json!({"type":"object","properties":{"query":{"type":"string"},"collection":{"type":"string"},"limit":{"type":"number"}},"required":["query"]})),
        tool("research_search", "Search local RESEARCH scholarly collections by phrase or regex.", json!({"type":"object","properties":{
            "loose":{"type":"boolean","description":"Ignore Latin diacritics and case; literal queries only."},
            "collection":{"type":"string","description":"Optional collection filter (e.g. oeaw, wstb, bdk, 84000)."},
            "query":{"type":"string","description":"Phrase or regex pattern to search for"},
            "maxResults":{"type":"number","description":"Maximum number of files to return (default: 20)"},
            "maxMatchesPerFile":{"type":"number","description":"Maximum matches per file (default: 5)"}
        },"required":["query"]})),
        tool("research_fetch", "Retrieve local RESEARCH document by RS:... ID or title query. Supports .txt, .md, and .xml.", json!({"type":"object","properties":{
            "id":{"type":"string"},
            "query":{"type":"string"},
            "includeNotes":{"type":"boolean"},
            "full":{"type":"boolean"},
            "highlight":{"type":"string"},
            "highlightRegex":{"type":"boolean"},
            "highlightPrefix":{"type":"string"},
            "highlightSuffix":{"type":"string"},
            "headingsLimit":{"type":"number"},
            "startChar":{"type":"number"},"endChar":{"type":"number"},"maxChars":{"type":"number"},
            "page":{"type":"number"},"pageSize":{"type":"number"},
            "lineNumber":{"type":"number"},
            "contextBefore":{"type":"number"},
            "contextAfter":{"type":"number"},
            "contextLines":{"type":"number"}
        }})),
    ]
}

fn tool(name: &str, description: &str, mut input_schema: serde_json::Value) -> serde_json::Value {
    if let Some((source, kind)) = name.rsplit_once('_') {
        if matches!(
            source,
            "cbeta"
                | "tipitaka"
                | "gretil"
                | "sarit"
                | "muktabodha"
                | "shinzen"
                | "shoku_shinzen"
                | "research"
        ) && matches!(kind, "search" | "pipeline")
        {
            input_schema["properties"]["offset"] = json!({"type":"integer","minimum":0,"default":0,"description":"Skip this many sorted matching files."});
            input_schema["properties"]["offs"] = json!({"type":"integer","minimum":0,"description":"Alias for offset for local corpora."});
        }
    }
    json!({"name": name, "description": description, "inputSchema": input_schema })
}

fn handle_tools_list(id: serde_json::Value) -> serde_json::Value {
    json!({"jsonrpc":"2.0","id":id,"result": {"tools": tools_list()}})
}

// normalization and token similarity helpers are provided by buddha_core::text_utils

// メモリキャッシュ: プロセス内でインデックスを再利用し、毎回のJSONパースを回避
static CBETA_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();

fn load_or_build_cbeta_index() -> &'static Vec<IndexEntry> {
    // NOTE: Do not clone the entire index on every call; keep a single in-process instance.
    CBETA_INDEX_CACHE.get_or_init(|| {
        let out = cache_dir().join("cbeta-index.json");
        if let Some(v) = load_index(&out) {
            // 既存インデックスの健全性を軽くチェック（パスの存在 + メタの有無）
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            let lacks_meta = v.iter().take(10).any(|e| e.meta.is_none());
            let lacks_ver = v.iter().take(10).any(|e| {
                e.meta
                    .as_ref()
                    .and_then(|m| m.get("indexVersion"))
                    .map(|s| s.as_str() != "cbeta_index_v2")
                    .unwrap_or(true)
            });
            if !v.is_empty() && missing == 0 && !lacks_meta && !lacks_ver {
                return v;
            }
        }

        let entries = build_cbeta_index(&cbeta_root());
        let _ = save_index(&out, &entries);
        entries
    })
}

struct TitleHayCache {
    hay_norm: Vec<String>,
    hay_ws: Vec<String>,
}

static CBETA_TITLE_HAY_CACHE: OnceLock<TitleHayCache> = OnceLock::new();

fn cbeta_title_hay_cache(entries: &[IndexEntry]) -> Option<&'static TitleHayCache> {
    if let Some(c) = CBETA_TITLE_HAY_CACHE.get() {
        if c.hay_norm.len() == entries.len() && c.hay_ws.len() == entries.len() {
            return Some(c);
        }
        return None;
    }
    let c = CBETA_TITLE_HAY_CACHE.get_or_init(|| {
        let mut hay_norm: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_ws: Vec<String> = Vec::with_capacity(entries.len());
        for e in entries.iter() {
            let meta_str = e
                .meta
                .as_ref()
                .map(|m| {
                    let mut s = String::new();
                    for v in m.values() {
                        if !s.is_empty() {
                            s.push(' ');
                        }
                        s.push_str(v);
                    }
                    s
                })
                .unwrap_or_default();
            let hay_all = format!("{} {} {}", e.title, e.id, meta_str);
            hay_norm.push(buddha_core::text_utils::normalized(&hay_all));
            hay_ws.push(buddha_core::text_utils::normalized_with_spaces(&hay_all));
        }
        TitleHayCache { hay_norm, hay_ws }
    });
    if c.hay_norm.len() == entries.len() && c.hay_ws.len() == entries.len() {
        Some(c)
    } else {
        None
    }
}
// メモリキャッシュ: Tipitakaインデックス
static TIPITAKA_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();

fn load_or_build_tipitaka_index() -> &'static Vec<IndexEntry> {
    // NOTE: Do not clone the entire index on every call; keep a single in-process instance.
    TIPITAKA_INDEX_CACHE.get_or_init(|| {
        let out = cache_dir().join("tipitaka-index.json");
        if let Some(mut v) = load_index(&out) {
            v.retain(|e| !e.path.ends_with(".toc.xml"));
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            let lacks_meta = v.iter().take(10).any(|e| e.meta.is_none());
            let lacks_heads = v.iter().take(20).any(|e| {
                e.meta
                    .as_ref()
                    .map(|m| !m.contains_key("headsPreview"))
                    .unwrap_or(true)
            });
            let lacks_ver = v.iter().take(10).any(|e| {
                e.meta
                    .as_ref()
                    .and_then(|m| m.get("indexVersion"))
                    .map(|s| s.as_str() != "tipitaka_index_v2")
                    .unwrap_or(true)
            });
            let lacks_composite = v.iter().take(50).any(|e| {
                if let Some(m) = &e.meta {
                    let p = m.get("alias_prefix").map(|s| s.as_str()).unwrap_or("");
                    if p == "SN" || p == "AN" {
                        return !m.get("alias").map(|a| a.contains('.')).unwrap_or(false);
                    }
                }
                false
            });
            if !v.is_empty()
                && missing == 0
                && !lacks_meta
                && !lacks_heads
                && !lacks_ver
                && !lacks_composite
            {
                return v;
            }
        }

        let mut entries = build_tipitaka_index(&tipitaka_root());
        entries.retain(|e| !e.path.ends_with(".toc.xml"));
        let _ = save_index(&out, &entries);
        entries
    })
}
// メモリキャッシュ: GRETILインデックス
static GRETIL_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();

fn load_or_build_gretil_index() -> &'static Vec<IndexEntry> {
    // NOTE: Do not clone the entire index on every call; keep a single in-process instance.
    GRETIL_INDEX_CACHE.get_or_init(|| {
        let out = cache_dir().join("gretil-index.json");
        if let Some(v) = load_index(&out) {
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            if !v.is_empty() && missing == 0 {
                return v;
            }
        }
        let entries = build_gretil_index(&gretil_root());
        let _ = save_index(&out, &entries);
        entries
    })
}

// メモリキャッシュ: SARITインデックス
static SARIT_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();

fn load_or_build_sarit_index() -> &'static Vec<IndexEntry> {
    SARIT_INDEX_CACHE.get_or_init(|| {
        let out = cache_dir().join("sarit-index.json");
        if let Some(v) = load_index(&out) {
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            if !v.is_empty() && missing == 0 {
                return v;
            }
        }

        let entries = build_sarit_index(&sarit_root());
        let _ = save_index(&out, &entries);
        entries
    })
}

static SHINZEN_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();
static SHINZEN_WORK_CATALOG_CACHE: OnceLock<ShinzenWorkCatalog> = OnceLock::new();

fn load_or_build_shinzen_index() -> &'static Vec<IndexEntry> {
    SHINZEN_INDEX_CACHE.get_or_init(|| {
        if !shinzen_library_available() {
            return Vec::new();
        }
        let out = cache_dir().join("shinzen-index.json");
        if let Some(v) = load_index(&out) {
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            let lacks_ver = v.iter().take(10).any(|e| {
                e.meta
                    .as_ref()
                    .and_then(|m| m.get("indexVersion"))
                    .map(|s| s.as_str() != "shinzen_index_v1")
                    .unwrap_or(true)
            });
            if !v.is_empty() && missing == 0 && !lacks_ver {
                return v;
            }
        }
        let entries = build_shinzen_index(&shinzen_kunten_tei_root());
        let _ = save_index(&out, &entries);
        entries
    })
}

fn catalog_empty_result(source: &str, query: Option<&str>) -> (String, Vec<serde_json::Value>) {
    let text = format!("No results. Try part of the title or an author, or search {{source: {source}, query: …}} for text.");
    let actions = query.filter(|q| !q.trim().is_empty()).map(|q| vec![json!({"tool":format!("{source}_search"),"args":{"query":q},"reason":"catalog-empty"})]).unwrap_or_default();
    (text, actions)
}

#[cfg(test)]
#[test]
fn empty_catalog_suggests_body_search_for_each_source() {
    for source in ["shinzen", "shoku_shinzen"] {
        let (text, actions) = catalog_empty_result(source, Some("護摩"));
        assert!(text.contains("No results") && text.contains("text"));
        assert_eq!(actions[0]["tool"], format!("{source}_search"));
        assert_eq!(actions[0]["args"]["query"], "護摩");
    }
}

fn load_or_build_shinzen_work_catalog() -> &'static ShinzenWorkCatalog {
    SHINZEN_WORK_CATALOG_CACHE.get_or_init(|| {
        if !shinzen_library_available() {
            return ShinzenWorkCatalog {
                index_version: SHINZEN_WORK_CATALOG_INDEX_VERSION.to_string(),
                source: "SHINZEN unavailable".to_string(),
                entries: Vec::new(),
                warnings: vec!["SHINZEN library is not available".to_string()],
            };
        }
        let out = cache_dir().join("shinzen-work-catalog.json");
        if let Some(catalog) = buddha_core::fast_search::load_work_catalog_fast(
            &out,
            SHINZEN_WORK_CATALOG_INDEX_VERSION,
        ) {
            return catalog;
        }
        let catalog = build_shinzen_work_catalog(&shinzen_kunten_tei_root());
        buddha_core::fast_search::write_work_catalog_with_bin(&out, &catalog);
        catalog
    })
}

const SHINZEN_MISSING_MESSAGE: &str =
    "SHINZEN library is unavailable. Check buddha init or the manual installation.";
const SHOKU_SHINZEN_MISSING_MESSAGE: &str =
    "SHOKU_SHINZEN library is unavailable. Check buddha init or the manual installation.";

static SHOKU_SHINZEN_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();
static SHOKU_SHINZEN_WORK_CATALOG_CACHE: OnceLock<ShinzenWorkCatalog> = OnceLock::new();

fn load_or_build_shoku_shinzen_index() -> &'static Vec<IndexEntry> {
    SHOKU_SHINZEN_INDEX_CACHE.get_or_init(|| {
        if !shoku_shinzen_library_available() {
            return Vec::new();
        }
        let out = cache_dir().join("shoku-shinzen-index.json");
        if let Some(v) = load_index(&out) {
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            let lacks_ver = v.iter().take(10).any(|e| {
                e.meta
                    .as_ref()
                    .and_then(|m| m.get("indexVersion"))
                    .map(|s| s.as_str() != "shoku_shinzen_index_v1")
                    .unwrap_or(true)
            });
            if !v.is_empty() && missing == 0 && !lacks_ver {
                return v;
            }
        }
        let entries = build_shoku_shinzen_index(&shoku_shinzen_kunten_tei_root());
        let _ = save_index(&out, &entries);
        entries
    })
}

fn load_or_build_shoku_shinzen_work_catalog() -> &'static ShinzenWorkCatalog {
    SHOKU_SHINZEN_WORK_CATALOG_CACHE.get_or_init(|| {
        if !shoku_shinzen_library_available() {
            return ShinzenWorkCatalog {
                index_version: SHINZEN_WORK_CATALOG_INDEX_VERSION.to_string(),
                source: "SHOKU_SHINZEN unavailable".to_string(),
                entries: Vec::new(),
                warnings: vec!["SHOKU_SHINZEN library is not available".to_string()],
            };
        }
        let out = cache_dir().join("shoku-shinzen-work-catalog.json");
        if let Some(catalog) = buddha_core::fast_search::load_work_catalog_fast(
            &out,
            SHINZEN_WORK_CATALOG_INDEX_VERSION,
        ) {
            return catalog;
        }
        let catalog = build_shoku_shinzen_work_catalog(&shoku_shinzen_kunten_tei_root());
        buddha_core::fast_search::write_work_catalog_with_bin(&out, &catalog);
        catalog
    })
}

fn shoku_shinzen_missing_response(id: serde_json::Value) -> serde_json::Value {
    json!({"jsonrpc":"2.0","id": id, "result": {
        "content": [{"type":"text","text": SHOKU_SHINZEN_MISSING_MESSAGE}],
        "isError": true,
        "_meta": {
            "available": false,
            "error": {"category":"data_unavailable","code":"corpus_not_installed","field":"source","retryable":false}
        }
    }})
}

fn resolve_shoku_shinzen_path_mcp(args: &serde_json::Value) -> (PathBuf, Option<String>) {
    let id_str = args.get("id").and_then(|v| v.as_str());
    let query = args.get("query").and_then(|v| v.as_str());
    if let Some(id_str) = id_str {
        if let Some(path) = resolve_shoku_shinzen_path_direct(id_str) {
            return (path, Some(id_str.to_string()));
        }
        let idx = load_or_build_shoku_shinzen_index();
        if let Some(path) = resolve_shoku_shinzen_by_id(idx, id_str) {
            return (path, Some(id_str.to_string()));
        }
    }
    if let Some(q) = query {
        let idx = load_or_build_shoku_shinzen_index();
        let hits = best_match_sarit(idx, q, 1);
        if let Some(h) = hits.first() {
            return (PathBuf::from(&h.entry.path), Some(h.entry.id.clone()));
        }
    }
    (PathBuf::new(), None)
}

fn shinzen_missing_response(id: serde_json::Value) -> serde_json::Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": SHINZEN_MISSING_MESSAGE}],
            "isError": true,
            "_meta": {
                "available": false,
                "error": {"category":"data_unavailable","code":"corpus_not_installed","field":"source","retryable":false}
            }
        }
    })
}

fn resolve_shinzen_path_mcp(args: &serde_json::Value) -> (PathBuf, Option<String>) {
    if let Some(id_str) = args.get("id").and_then(|v| v.as_str()) {
        if let Some(path) = resolve_shinzen_path_direct(id_str) {
            return (path, Some(id_str.to_string()));
        }
        let idx = load_or_build_shinzen_index();
        if let Some(path) = resolve_shinzen_by_id(idx, id_str) {
            return (path, Some(id_str.to_string()));
        }
    }
    if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
        let idx = load_or_build_shinzen_index();
        if let Some(hit) = best_match_sarit(idx, q, 1).into_iter().next() {
            return (PathBuf::from(&hit.entry.path), Some(hit.entry.id.clone()));
        }
    }
    (PathBuf::new(), None)
}

// メモリキャッシュ: MUKTABODHAインデックス
static MUKTABODHA_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();

fn load_or_build_muktabodha_index() -> &'static Vec<IndexEntry> {
    MUKTABODHA_INDEX_CACHE.get_or_init(|| {
        let out = cache_dir().join("muktabodha-index.json");
        if let Some(v) = load_index(&out) {
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            if !v.is_empty() && missing == 0 {
                return v;
            }
        }

        let entries = build_muktabodha_index(&muktabodha_root());
        let _ = save_index(&out, &entries);
        entries
    })
}

static RESEARCH_INDEX_CACHE: OnceLock<Vec<IndexEntry>> = OnceLock::new();

fn load_or_build_research_index() -> &'static Vec<IndexEntry> {
    RESEARCH_INDEX_CACHE.get_or_init(|| {
        let out = cache_dir().join("research-index.json");
        if let Some(v) = load_index(&out) {
            let missing = v
                .iter()
                .take(10)
                .filter(|e| !Path::new(&e.path).exists())
                .count();
            let lacks_ver = v.iter().take(10).any(|e| {
                e.meta
                    .as_ref()
                    .and_then(|m| m.get("indexVersion"))
                    .map(|s| s.as_str() != "research_index_v1")
                    .unwrap_or(true)
            });
            if !v.is_empty() && missing == 0 && !lacks_ver {
                return v;
            }
        }
        let entries = build_research_index(&research_root());
        let _ = save_index(&out, &entries);
        entries
    })
}

struct GretilHayCache {
    hay_norm: Vec<String>,
    hay_ws: Vec<String>,
    hay_fold: Vec<String>,
}

static GRETIL_TITLE_HAY_CACHE: OnceLock<GretilHayCache> = OnceLock::new();

fn gretil_title_hay_cache(entries: &[IndexEntry]) -> Option<&'static GretilHayCache> {
    if let Some(c) = GRETIL_TITLE_HAY_CACHE.get() {
        if c.hay_norm.len() == entries.len()
            && c.hay_ws.len() == entries.len()
            && c.hay_fold.len() == entries.len()
        {
            return Some(c);
        }
        return None;
    }
    let c = GRETIL_TITLE_HAY_CACHE.get_or_init(|| {
        let mut hay_norm: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_ws: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_fold: Vec<String> = Vec::with_capacity(entries.len());
        for e in entries.iter() {
            let meta_str = e
                .meta
                .as_ref()
                .map(|m| {
                    let mut s = String::new();
                    for v in m.values() {
                        if !s.is_empty() {
                            s.push(' ');
                        }
                        s.push_str(v);
                    }
                    s
                })
                .unwrap_or_default();
            let hay_all = format!("{} {} {}", e.title, e.id, meta_str);
            hay_norm.push(buddha_core::text_utils::normalized(&hay_all));
            hay_ws.push(buddha_core::text_utils::normalized_with_spaces(&hay_all));
            hay_fold.push(buddha_core::text_utils::normalized_sanskrit(&hay_all));
        }
        GretilHayCache {
            hay_norm,
            hay_ws,
            hay_fold,
        }
    });
    if c.hay_norm.len() == entries.len()
        && c.hay_ws.len() == entries.len()
        && c.hay_fold.len() == entries.len()
    {
        Some(c)
    } else {
        None
    }
}

static SARIT_TITLE_HAY_CACHE: OnceLock<GretilHayCache> = OnceLock::new();

fn sarit_title_hay_cache(entries: &[IndexEntry]) -> Option<&'static GretilHayCache> {
    if let Some(c) = SARIT_TITLE_HAY_CACHE.get() {
        if c.hay_norm.len() == entries.len()
            && c.hay_ws.len() == entries.len()
            && c.hay_fold.len() == entries.len()
        {
            return Some(c);
        }
        return None;
    }
    let c = SARIT_TITLE_HAY_CACHE.get_or_init(|| {
        let mut hay_norm: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_ws: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_fold: Vec<String> = Vec::with_capacity(entries.len());
        for e in entries.iter() {
            let meta_str = e
                .meta
                .as_ref()
                .map(|m| {
                    let mut s = String::new();
                    for v in m.values() {
                        if !s.is_empty() {
                            s.push(' ');
                        }
                        s.push_str(v);
                    }
                    s
                })
                .unwrap_or_default();
            let hay_all = format!("{} {} {}", e.title, e.id, meta_str);
            hay_norm.push(buddha_core::text_utils::normalized(&hay_all));
            hay_ws.push(buddha_core::text_utils::normalized_with_spaces(&hay_all));
            hay_fold.push(buddha_core::text_utils::normalized_sanskrit(&hay_all));
        }
        GretilHayCache {
            hay_norm,
            hay_ws,
            hay_fold,
        }
    });
    if c.hay_norm.len() == entries.len()
        && c.hay_ws.len() == entries.len()
        && c.hay_fold.len() == entries.len()
    {
        Some(c)
    } else {
        None
    }
}

static MUKTABODHA_TITLE_HAY_CACHE: OnceLock<GretilHayCache> = OnceLock::new();

fn muktabodha_title_hay_cache(entries: &[IndexEntry]) -> Option<&'static GretilHayCache> {
    if let Some(c) = MUKTABODHA_TITLE_HAY_CACHE.get() {
        if c.hay_norm.len() == entries.len()
            && c.hay_ws.len() == entries.len()
            && c.hay_fold.len() == entries.len()
        {
            return Some(c);
        }
        return None;
    }
    let c = MUKTABODHA_TITLE_HAY_CACHE.get_or_init(|| {
        let mut hay_norm: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_ws: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_fold: Vec<String> = Vec::with_capacity(entries.len());
        for e in entries.iter() {
            let meta_str = e
                .meta
                .as_ref()
                .map(|m| {
                    let mut s = String::new();
                    for v in m.values() {
                        if !s.is_empty() {
                            s.push(' ');
                        }
                        s.push_str(v);
                    }
                    s
                })
                .unwrap_or_default();
            let hay_all = format!("{} {} {}", e.title, e.id, meta_str);
            hay_norm.push(buddha_core::text_utils::normalized(&hay_all));
            hay_ws.push(buddha_core::text_utils::normalized_with_spaces(&hay_all));
            hay_fold.push(buddha_core::text_utils::normalized_sanskrit(&hay_all));
        }
        GretilHayCache {
            hay_norm,
            hay_ws,
            hay_fold,
        }
    });
    if c.hay_norm.len() == entries.len()
        && c.hay_ws.len() == entries.len()
        && c.hay_fold.len() == entries.len()
    {
        Some(c)
    } else {
        None
    }
}

static RESEARCH_TITLE_HAY_CACHE: OnceLock<GretilHayCache> = OnceLock::new();

fn research_title_hay_cache(entries: &[IndexEntry]) -> Option<&'static GretilHayCache> {
    if let Some(c) = RESEARCH_TITLE_HAY_CACHE.get() {
        if c.hay_norm.len() == entries.len()
            && c.hay_ws.len() == entries.len()
            && c.hay_fold.len() == entries.len()
        {
            return Some(c);
        }
        return None;
    }
    let c = RESEARCH_TITLE_HAY_CACHE.get_or_init(|| {
        let mut hay_norm: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_ws: Vec<String> = Vec::with_capacity(entries.len());
        let mut hay_fold: Vec<String> = Vec::with_capacity(entries.len());
        for e in entries.iter() {
            let meta_str = e
                .meta
                .as_ref()
                .map(|m| {
                    let mut s = String::new();
                    for v in m.values() {
                        if !s.is_empty() {
                            s.push(' ');
                        }
                        s.push_str(v);
                    }
                    s
                })
                .unwrap_or_default();
            let hay_all = format!("{} {} {}", e.title, e.id, meta_str);
            hay_norm.push(buddha_core::text_utils::normalized(&hay_all));
            hay_ws.push(buddha_core::text_utils::normalized_with_spaces(&hay_all));
            hay_fold.push(buddha_core::text_utils::normalized_sanskrit(&hay_all));
        }
        GretilHayCache {
            hay_norm,
            hay_ws,
            hay_fold,
        }
    });
    if c.hay_norm.len() == entries.len()
        && c.hay_ws.len() == entries.len()
        && c.hay_fold.len() == entries.len()
    {
        Some(c)
    } else {
        None
    }
}

#[derive(Clone)]
struct CbetaFileCacheEntry {
    path: PathBuf,
    xml: Arc<String>,
    gaiji: Option<Arc<std::collections::HashMap<String, String>>>,
    heads: Option<Arc<Vec<String>>>,
}

static CBETA_FILE_CACHE: OnceLock<Mutex<Vec<CbetaFileCacheEntry>>> = OnceLock::new();

fn cbeta_file_cache_cap() -> usize {
    std::env::var("BUDDHA_CBETA_FILE_CACHE")
        .or_else(|_| std::env::var("DAIZO_CBETA_FILE_CACHE"))
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(0, 16)
}

fn cbeta_xml_cached(path: &Path) -> Arc<String> {
    let cache = CBETA_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    // Fast path: cache hit
    if let Some(xml) = {
        let mut guard = cache.lock().unwrap();
        if let Some(pos) = guard.iter().position(|e| e.path == path) {
            let entry = guard.remove(pos);
            let xml = entry.xml.clone();
            guard.insert(0, entry);
            Some(xml)
        } else {
            None
        }
    } {
        return xml;
    }

    // Miss: read outside lock
    let xml_s = fs::read_to_string(path).unwrap_or_default();
    let xml = Arc::new(xml_s);

    let mut guard = cache.lock().unwrap();
    guard.retain(|e| e.path != path);
    guard.insert(
        0,
        CbetaFileCacheEntry {
            path: path.to_path_buf(),
            xml: xml.clone(),
            gaiji: None,
            heads: None,
        },
    );
    let cap = cbeta_file_cache_cap();
    if cap == 0 {
        guard.clear();
    } else if guard.len() > cap {
        guard.truncate(cap);
    }
    xml
}

fn cbeta_gaiji_cached(path: &Path, xml: &str) -> Arc<std::collections::HashMap<String, String>> {
    let cache = CBETA_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Some(g) = {
        let mut guard = cache.lock().unwrap();
        if let Some(pos) = guard.iter().position(|e| e.path == path) {
            let entry = guard.remove(pos);
            let g = entry.gaiji.clone();
            guard.insert(0, entry);
            g
        } else {
            None
        }
    } {
        return g;
    }

    // Miss: compute outside lock
    let g_map = cbeta_gaiji_map_fast(xml);
    let g = Arc::new(g_map);

    let mut guard = cache.lock().unwrap();
    if let Some(pos) = guard.iter().position(|e| e.path == path) {
        guard[pos].gaiji = Some(g.clone());
        // keep LRU-ish by moving to front
        let entry = guard.remove(pos);
        guard.insert(0, entry);
    }
    g
}

fn cbeta_heads_cached(path: &Path, xml: &str) -> Arc<Vec<String>> {
    let cache = CBETA_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Some(h) = {
        let mut guard = cache.lock().unwrap();
        if let Some(pos) = guard.iter().position(|e| e.path == path) {
            let entry = guard.remove(pos);
            let h = entry.heads.clone();
            guard.insert(0, entry);
            h
        } else {
            None
        }
    } {
        return h;
    }

    // Miss: compute outside lock
    let heads = list_heads_cbeta(xml);
    let h = Arc::new(heads);

    let mut guard = cache.lock().unwrap();
    if let Some(pos) = guard.iter().position(|e| e.path == path) {
        guard[pos].heads = Some(h.clone());
        let entry = guard.remove(pos);
        guard.insert(0, entry);
    }
    h
}

#[derive(Clone, Debug, Serialize)]
struct ScoredHit<'a> {
    #[serde(skip_serializing)]
    entry: &'a IndexEntry,
    score: f32,
}

fn scored_cmp(a: &(f32, &IndexEntry), b: &(f32, &IndexEntry)) -> std::cmp::Ordering {
    match b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal) {
        std::cmp::Ordering::Equal => a.1.id.cmp(&b.1.id),
        other => other,
    }
}

fn topk_insert<'a>(
    top: &mut Vec<(f32, &'a IndexEntry)>,
    cand: (f32, &'a IndexEntry),
    limit: usize,
) {
    if limit == 0 {
        return;
    }
    if top.len() == limit {
        if let Some(worst) = top.last() {
            // Keep `top` sorted best-first; ignore candidates not better than worst.
            if scored_cmp(&cand, worst) != std::cmp::Ordering::Less {
                return;
            }
        }
    }
    // Find insertion point (limit is small; linear scan is faster than full sort).
    let mut pos = top.len();
    for i in 0..top.len() {
        if scored_cmp(&cand, &top[i]) == std::cmp::Ordering::Less {
            pos = i;
            break;
        }
    }
    if pos == top.len() {
        top.push(cand);
    } else {
        top.insert(pos, cand);
    }
    if top.len() > limit {
        top.truncate(limit);
    }
}

fn best_match<'a>(entries: &'a [IndexEntry], q: &str, limit: usize) -> Vec<ScoredHit<'a>> {
    let pq = buddha_core::text_utils::PrecomputedQuery::new(q, false);
    let nq = pq.normalized();
    let hay_cache = cbeta_title_hay_cache(entries);
    let mut top: Vec<(f32, &IndexEntry)> = Vec::with_capacity(limit.min(32));
    for (i, e) in entries.iter().enumerate() {
        let mut s = if let Some(cache) = hay_cache {
            buddha_core::text_utils::compute_match_score_precomputed_with_hay(
                e,
                &cache.hay_norm[i],
                &cache.hay_ws[i],
                &pq,
            )
        } else {
            buddha_core::text_utils::compute_match_score_precomputed(e, &pq)
        };
        if let Some(meta) = &e.meta {
            // CBETA: bias toward Taisho canon by default (common user expectation).
            if meta.get("canon").map(|c| c.as_str()) == Some("T") {
                s = (s + 0.02).min(1.2);
            } else if e.id.starts_with('T') {
                s = (s + 0.01).min(1.2);
            }
            for k in ["author", "editor", "translator", "publisher"].iter() {
                if let Some(v) = meta.get(*k) {
                    let nv = normalized(v);
                    if !nv.is_empty() && (nv.contains(nq) || nq.contains(&nv)) {
                        s = s.max(0.93);
                    }
                }
            }
        }
        topk_insert(&mut top, (s, e), limit);
    }
    top.into_iter()
        .map(|(s, e)| ScoredHit { entry: e, score: s })
        .collect()
}

fn best_match_tipitaka<'a>(entries: &'a [IndexEntry], q: &str, limit: usize) -> Vec<ScoredHit<'a>> {
    let mut top: Vec<(f32, &IndexEntry)> = Vec::with_capacity(limit.min(32));
    let pq = buddha_core::text_utils::PrecomputedQuery::new(q, true);
    for e in entries.iter() {
        let s = buddha_core::text_utils::compute_match_score_precomputed(e, &pq);
        topk_insert(&mut top, (s, e), limit);
    }
    top.into_iter()
        .map(|(s, e)| ScoredHit { entry: e, score: s })
        .collect()
}

fn best_match_gretil<'a>(entries: &'a [IndexEntry], q: &str, limit: usize) -> Vec<ScoredHit<'a>> {
    let nq = normalized(q);
    let nq_ws = buddha_core::text_utils::normalized_with_spaces(q);
    let nq_nospace = nq_ws.replace(' ', "");
    let nq_fold = buddha_core::text_utils::normalized_sanskrit(q);
    let q_tokens: std::collections::HashSet<String> =
        nq_ws.split_whitespace().map(|w| w.to_string()).collect();
    let has_digit = q.chars().any(|c| c.is_ascii_digit());
    let hay_cache = gretil_title_hay_cache(entries);

    let mut top: Vec<(f32, &IndexEntry)> = Vec::with_capacity(limit.min(32));
    for (i, e) in entries.iter().enumerate() {
        let mut s = if let Some(cache) = hay_cache {
            let hay = &cache.hay_norm[i];
            let hay_ws = &cache.hay_ws[i];
            let hay_fold = &cache.hay_fold[i];

            let mut score = if hay.contains(&nq) {
                1.0
            } else {
                let s_char = jaccard(hay, &nq);
                let s_tok = if q_tokens.is_empty() {
                    0.0
                } else {
                    // token jaccard from pre-normalized whitespace form (avoid per-entry NFKD)
                    let mut uniq: Vec<&str> = Vec::new();
                    let mut inter = 0usize;
                    for tok in hay_ws.split_whitespace() {
                        if uniq.iter().any(|t| *t == tok) {
                            continue;
                        }
                        if q_tokens.contains(tok) {
                            inter += 1;
                        }
                        uniq.push(tok);
                    }
                    let sa_len = uniq.len();
                    let sb_len = q_tokens.len();
                    if sa_len == 0 || sb_len == 0 {
                        0.0
                    } else {
                        let uni = (sa_len + sb_len).saturating_sub(inter);
                        if uni == 0 {
                            0.0
                        } else {
                            inter as f32 / uni as f32
                        }
                    }
                };
                s_char.max(s_tok).max(jaccard(hay_fold, &nq_fold))
            };

            if score < 0.95 {
                let subseq = is_subsequence(hay, &nq)
                    || is_subsequence(&nq, hay)
                    || is_subsequence(hay_fold, &nq_fold);
                if subseq {
                    score = score.max(0.85);
                }
            }

            let alias = e
                .meta
                .as_ref()
                .and_then(|m| m.get("alias").map(|s| s.as_str()))
                .unwrap_or("");
            let nalias = buddha_core::text_utils::normalized_with_spaces(alias).replace(' ', "");
            let nalias_fold = buddha_core::text_utils::normalized_sanskrit(alias);
            if !nalias.is_empty() {
                if nalias.split_whitespace().any(|a| a == nq_nospace)
                    || nalias.contains(&nq_nospace)
                    || (!nalias_fold.is_empty() && nalias_fold.contains(&nq_fold))
                {
                    score = score.max(0.95);
                }
            }

            if has_digit && !nq_ws.is_empty() && hay_ws.contains(&nq_ws) {
                score = (score + 0.05).min(1.0);
            }
            score
        } else {
            compute_match_score_sanskrit(e, q)
        };

        if let Some(meta) = &e.meta {
            for k in ["author", "editor", "translator", "publisher"].iter() {
                if let Some(v) = meta.get(*k) {
                    let nv = normalized(v);
                    if !nv.is_empty() && (nv.contains(&nq) || nq.contains(&nv)) {
                        s = s.max(0.93);
                    }
                }
            }
        }
        topk_insert(&mut top, (s, e), limit);
    }
    top.into_iter()
        .map(|(s, e)| ScoredHit { entry: e, score: s })
        .collect()
}

fn best_match_sarit<'a>(entries: &'a [IndexEntry], q: &str, limit: usize) -> Vec<ScoredHit<'a>> {
    // SARIT は多表記（デーヴァナーガリー/ローマナイズ等）を含むため、
    // GRETIL と同等の正規化・折り畳みロジックを使う。
    let nq = normalized(q);
    let nq_ws = buddha_core::text_utils::normalized_with_spaces(q);
    let nq_nospace = nq_ws.replace(' ', "");
    let nq_fold = buddha_core::text_utils::normalized_sanskrit(q);
    let q_tokens: std::collections::HashSet<String> =
        nq_ws.split_whitespace().map(|w| w.to_string()).collect();
    let has_digit = q.chars().any(|c| c.is_ascii_digit());
    let hay_cache = sarit_title_hay_cache(entries);

    let mut top: Vec<(f32, &IndexEntry)> = Vec::with_capacity(limit.min(32));
    for (i, e) in entries.iter().enumerate() {
        let mut s = if let Some(cache) = hay_cache {
            let hay = &cache.hay_norm[i];
            let hay_ws = &cache.hay_ws[i];
            let hay_fold = &cache.hay_fold[i];

            let mut score = if hay.contains(&nq) {
                1.0
            } else {
                let s_char = jaccard(hay, &nq);
                let s_tok = if q_tokens.is_empty() {
                    0.0
                } else {
                    let mut uniq: Vec<&str> = Vec::new();
                    let mut inter = 0usize;
                    for tok in hay_ws.split_whitespace() {
                        if uniq.iter().any(|t| *t == tok) {
                            continue;
                        }
                        if q_tokens.contains(tok) {
                            inter += 1;
                        }
                        uniq.push(tok);
                    }
                    let sa_len = uniq.len();
                    let sb_len = q_tokens.len();
                    if sa_len == 0 || sb_len == 0 {
                        0.0
                    } else {
                        let uni = (sa_len + sb_len).saturating_sub(inter);
                        if uni == 0 {
                            0.0
                        } else {
                            inter as f32 / uni as f32
                        }
                    }
                };
                s_char.max(s_tok).max(jaccard(hay_fold, &nq_fold))
            };

            if score < 0.95 {
                let subseq = is_subsequence(hay, &nq)
                    || is_subsequence(&nq, hay)
                    || is_subsequence(hay_fold, &nq_fold);
                if subseq {
                    score = score.max(0.85);
                }
            }

            let alias = e
                .meta
                .as_ref()
                .and_then(|m| m.get("alias").map(|s| s.as_str()))
                .unwrap_or("");
            let nalias = buddha_core::text_utils::normalized_with_spaces(alias).replace(' ', "");
            let nalias_fold = buddha_core::text_utils::normalized_sanskrit(alias);
            if !nalias.is_empty() {
                if nalias.split_whitespace().any(|a| a == nq_nospace)
                    || nalias.contains(&nq_nospace)
                    || (!nalias_fold.is_empty() && nalias_fold.contains(&nq_fold))
                {
                    score = score.max(0.95);
                }
            }

            if has_digit && !nq_ws.is_empty() && hay_ws.contains(&nq_ws) {
                score = (score + 0.05).min(1.0);
            }
            score
        } else {
            compute_match_score_sanskrit(e, q)
        };

        if let Some(meta) = &e.meta {
            for k in ["author", "editor", "translator", "publisher"].iter() {
                if let Some(v) = meta.get(*k) {
                    let nv = normalized(v);
                    if !nv.is_empty() && (nv.contains(&nq) || nq.contains(&nv)) {
                        s = s.max(0.93);
                    }
                }
            }
        }
        topk_insert(&mut top, (s, e), limit);
    }
    top.into_iter()
        .map(|(s, e)| ScoredHit { entry: e, score: s })
        .collect()
}

fn best_match_muktabodha<'a>(
    entries: &'a [IndexEntry],
    q: &str,
    limit: usize,
) -> Vec<ScoredHit<'a>> {
    let hay_cache = muktabodha_title_hay_cache(entries);
    best_match_sanskrit_cached(entries, q, limit, hay_cache)
}

fn best_match_research<'a>(entries: &'a [IndexEntry], q: &str, limit: usize) -> Vec<ScoredHit<'a>> {
    let hay_cache = research_title_hay_cache(entries);
    best_match_sanskrit_cached(entries, q, limit, hay_cache)
}

fn best_match_sanskrit_cached<'a>(
    entries: &'a [IndexEntry],
    q: &str,
    limit: usize,
    hay_cache: Option<&GretilHayCache>,
) -> Vec<ScoredHit<'a>> {
    // サンスクリット向け（IAST）として GRETIL と同じ方式でスコアリング。
    let nq = normalized(q);
    let nq_ws = buddha_core::text_utils::normalized_with_spaces(q);
    let nq_nospace = nq_ws.replace(' ', "");
    let nq_fold = buddha_core::text_utils::normalized_sanskrit(q);
    let q_tokens: std::collections::HashSet<String> =
        nq_ws.split_whitespace().map(|w| w.to_string()).collect();
    let has_digit = q.chars().any(|c| c.is_ascii_digit());

    let mut top: Vec<(f32, &IndexEntry)> = Vec::with_capacity(limit.min(32));
    for (i, e) in entries.iter().enumerate() {
        let mut s = if let Some(cache) = hay_cache {
            let hay = &cache.hay_norm[i];
            let hay_ws = &cache.hay_ws[i];
            let hay_fold = &cache.hay_fold[i];

            let mut score = if hay.contains(&nq) {
                1.0
            } else {
                let s_char = jaccard(hay, &nq);
                let s_tok = if q_tokens.is_empty() {
                    0.0
                } else {
                    let mut uniq: Vec<&str> = Vec::new();
                    let mut inter = 0usize;
                    for tok in hay_ws.split_whitespace() {
                        if uniq.iter().any(|t| *t == tok) {
                            continue;
                        }
                        if q_tokens.contains(tok) {
                            inter += 1;
                        }
                        uniq.push(tok);
                    }
                    let sa_len = uniq.len();
                    let sb_len = q_tokens.len();
                    if sa_len == 0 || sb_len == 0 {
                        0.0
                    } else {
                        let uni = (sa_len + sb_len).saturating_sub(inter);
                        if uni == 0 {
                            0.0
                        } else {
                            inter as f32 / uni as f32
                        }
                    }
                };
                s_char.max(s_tok).max(jaccard(hay_fold, &nq_fold))
            };

            if score < 0.95 {
                let subseq = is_subsequence(hay, &nq)
                    || is_subsequence(&nq, hay)
                    || is_subsequence(hay_fold, &nq_fold);
                if subseq {
                    score = score.max(0.85);
                }
            }

            let alias = e
                .meta
                .as_ref()
                .and_then(|m| m.get("alias").map(|s| s.as_str()))
                .unwrap_or("");
            let nalias = buddha_core::text_utils::normalized_with_spaces(alias).replace(' ', "");
            let nalias_fold = buddha_core::text_utils::normalized_sanskrit(alias);
            if !nalias.is_empty() {
                if nalias.split_whitespace().any(|a| a == nq_nospace)
                    || nalias.contains(&nq_nospace)
                    || (!nalias_fold.is_empty() && nalias_fold.contains(&nq_fold))
                {
                    score = score.max(0.95);
                }
            }

            if has_digit && !nq_ws.is_empty() && hay_ws.contains(&nq_ws) {
                score = (score + 0.05).min(1.0);
            }
            score
        } else {
            compute_match_score_sanskrit(e, q)
        };

        if let Some(meta) = &e.meta {
            for k in ["author", "editor", "translator", "publisher"].iter() {
                if let Some(v) = meta.get(*k) {
                    let nv = normalized(v);
                    if !nv.is_empty() && (nv.contains(&nq) || nq.contains(&nv)) {
                        s = s.max(0.93);
                    }
                }
            }
        }
        topk_insert(&mut top, (s, e), limit);
    }
    top.into_iter()
        .map(|(s, e)| ScoredHit { entry: e, score: s })
        .collect()
}

#[derive(Clone, Copy)]
struct ResolveCrosswalk {
    key: &'static str,
    aliases: &'static [&'static str],
    cbeta_id: Option<&'static str>,
    cbeta_title: Option<&'static str>,
    tipitaka_id: Option<&'static str>,
    tipitaka_title: Option<&'static str>,
    gretil_id: Option<&'static str>,
    gretil_title: Option<&'static str>,
}

// Curated cross-corpus aliases for buddha_resolve. Keep this small and high precision.
static RESOLVE_CROSSWALK: &[ResolveCrosswalk] = &[
    ResolveCrosswalk {
        key: "heart-sutra",
        aliases: &[
            "般若心経",
            "般若心經",
            "般若波羅蜜多心経",
            "般若波羅蜜多心經",
            "T0251",
            "T08n0251",
            "prajJApAramitAhRdayasUtra",
            "sa_prajJApAramitAhRdayasUtra",
            "Heart Sutra",
        ],
        cbeta_id: Some("T0251"),
        cbeta_title: Some("般若波羅蜜多心經"),
        tipitaka_id: None,
        tipitaka_title: None,
        gretil_id: Some("prajJApAramitAhRdayasUtra"),
        gretil_title: Some("Prajñāpāramitāhṛdayasūtra"),
    },
    ResolveCrosswalk {
        key: "diamond-sutra",
        aliases: &[
            "金剛経",
            "金剛經",
            "金剛般若経",
            "金剛般若經",
            "金剛般若波羅蜜経",
            "金剛般若波羅蜜經",
            "T0235",
            "T08n0235",
            "vajracchedikA",
            "sa_vajracchedikA-prajJApAramitA",
            "Diamond Sutra",
        ],
        cbeta_id: Some("T0235"),
        cbeta_title: Some("金剛般若波羅蜜經"),
        tipitaka_id: None,
        tipitaka_title: None,
        gretil_id: Some("vajracchedikA"),
        gretil_title: Some("Vajracchedikā"),
    },
    ResolveCrosswalk {
        key: "lotus-sutra",
        aliases: &[
            "法華経",
            "法華經",
            "妙法蓮華経",
            "妙法蓮華經",
            "T0262",
            "T09n0262",
            "saddharmapuNDarIka",
            "sa_saddharmapuNDarIka",
            "Lotus Sutra",
        ],
        cbeta_id: Some("T0262"),
        cbeta_title: Some("妙法蓮華經"),
        tipitaka_id: None,
        tipitaka_title: None,
        gretil_id: Some("saddharmapuNDarIka"),
        gretil_title: Some("Saddharmapuṇḍarīka"),
    },
    ResolveCrosswalk {
        key: "lankavatara-sutra",
        aliases: &[
            "楞伽経",
            "楞伽經",
            "楞伽阿跋多羅宝経",
            "楞伽阿跋多羅寶經",
            "T0670",
            "T16n0670",
            "laGkAvatArasUtra",
            "saddharmalaGkAvatArasUtra",
        ],
        cbeta_id: Some("T0670"),
        cbeta_title: Some("楞伽阿跋多羅寶經"),
        tipitaka_id: None,
        tipitaka_title: None,
        gretil_id: Some("laGkAvatArasUtra"),
        gretil_title: Some("Laṅkāvatārasūtra"),
    },
];

pub fn resolve_crosswalk_candidates(
    q: &str,
    sources: &[String],
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    struct NormCrosswalk {
        aliases: Vec<String>,
        cbeta_id_norm: Option<String>,
        tipitaka_id_norm: Option<String>,
        gretil_id_norm: Option<String>,
    }
    static NORM_CW: OnceLock<Vec<NormCrosswalk>> = OnceLock::new();
    let norm_cw = NORM_CW.get_or_init(|| {
        RESOLVE_CROSSWALK
            .iter()
            .map(|cw| NormCrosswalk {
                aliases: cw
                    .aliases
                    .iter()
                    .map(|a| normalized(a))
                    .filter(|s| !s.is_empty())
                    .collect(),
                cbeta_id_norm: cw.cbeta_id.map(normalized),
                tipitaka_id_norm: cw.tipitaka_id.map(normalized),
                gretil_id_norm: cw.gretil_id.map(normalized),
            })
            .collect()
    });
    let nq = normalized(q);
    if nq.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for (cw, ncw) in RESOLVE_CROSSWALK.iter().zip(norm_cw.iter()) {
        let hit = ncw
            .aliases
            .iter()
            .any(|na| na == &nq || (nq.len() >= 6 && (na.contains(&nq) || nq.contains(na))));
        if !hit {
            continue;
        }

        if sources.iter().any(|s| s == "cbeta") {
            if let Some(id) = cw.cbeta_id {
                let bias = if prefer_source == Some("cbeta") {
                    0.02
                } else {
                    0.0
                };
                let boost = if ncw.cbeta_id_norm.as_deref() == Some(nq.as_str()) {
                    0.05
                } else {
                    0.0
                };
                out.push((
                    1.05 + bias + boost,
                    json!({
                        "source": "cbeta",
                        "id": id,
                        "title": cw.cbeta_title,
                        "score": 1.0,
                        "fetch": {"tool": "cbeta_fetch", "args": {"id": id}},
                        "resolvedBy": "crosswalk",
                        "key": cw.key
                    }),
                ));
            }
        }
        if sources.iter().any(|s| s == "tipitaka") {
            if let Some(id) = cw.tipitaka_id {
                let bias = if prefer_source == Some("tipitaka") {
                    0.02
                } else {
                    0.0
                };
                let boost = if ncw.tipitaka_id_norm.as_deref() == Some(nq.as_str()) {
                    0.05
                } else {
                    0.0
                };
                out.push((
                    1.05 + bias + boost,
                    json!({
                        "source": "tipitaka",
                        "id": id,
                        "title": cw.tipitaka_title,
                        "score": 1.0,
                        "fetch": {"tool": "tipitaka_fetch", "args": {"id": id}},
                        "resolvedBy": "crosswalk",
                        "key": cw.key
                    }),
                ));
            }
        }
        if sources.iter().any(|s| s == "gretil") {
            if let Some(id) = cw.gretil_id {
                let bias = if prefer_source == Some("gretil") {
                    0.02
                } else {
                    0.0
                };
                let boost = if ncw.gretil_id_norm.as_deref() == Some(nq.as_str()) {
                    0.05
                } else {
                    0.0
                };
                out.push((
                    1.05 + bias + boost,
                    json!({
                        "source": "gretil",
                        "id": id,
                        "title": cw.gretil_title,
                        "score": 1.0,
                        "fetch": {"tool": "gretil_fetch", "args": {"id": id}},
                        "resolvedBy": "crosswalk",
                        "key": cw.key
                    }),
                ));
            }
        }
    }
    out
}

fn resolve_best_match<'a>(
    entries: &'a [buddha_core::IndexEntry],
    q: &str,
    limit: usize,
) -> Vec<ScoredHit<'a>> {
    let pq = buddha_core::text_utils::PrecomputedQuery::new(q, false);
    let nq = pq.normalized();
    // Score everything, then order by the full key below: a top-k cut on score alone
    // would let id order decide which of many 1.0 ties survive.
    let mut top: Vec<(f32, &buddha_core::IndexEntry)> = Vec::with_capacity(entries.len());
    for e in entries.iter() {
        let mut s = buddha_core::text_utils::compute_match_score_precomputed(e, &pq);
        if let Some(meta) = &e.meta {
            for k in ["author", "editor", "translator", "publisher"].iter() {
                if let Some(v) = meta.get(*k) {
                    let nv = normalized(v);
                    if !nv.is_empty() && (nv.contains(nq) || nq.contains(&nv)) {
                        s = s.max(0.93);
                    }
                }
            }
        }
        if s > 0.0 {
            top.push((s, e));
        }
    }
    // Many entries reach the 1.0 ceiling (a heading or note merely contains the query).
    // Break ties by how the *title* matches, then Taishō first, then text number (sūtras
    // before commentaries), so 金剛般若 → T08n0235 金剛般若波羅蜜經 rather than a commentary.
    let key = |e: &buddha_core::IndexEntry| {
        let nt = normalized(&e.title);
        let rank = if nq.is_empty() {
            0
        } else if nt == nq {
            4
        } else if nt.starts_with(nq) {
            3
        } else if nt.contains(nq) {
            2
        } else if buddha_core::text_utils::is_subsequence(&nt, nq) {
            1
        } else {
            0
        };
        let taisho = e.id.starts_with('T') && e.id[1..].starts_with(|c: char| c.is_ascii_digit());
        (std::cmp::Reverse(rank), !taisho)
    };
    top.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| key(a.1).cmp(&key(b.1)))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    top.truncate(limit);
    top.into_iter()
        .map(|(s, e)| ScoredHit { entry: e, score: s })
        .collect()
}

fn resolve_title_candidates_cbeta(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let idx = load_or_build_cbeta_index();
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for h in resolve_best_match(idx, q, limit_per_source) {
        if h.score < min_score {
            continue;
        }
        let bias = if prefer_source == Some("cbeta") {
            0.02
        } else {
            0.0
        };
        let v = json!({
            "source": "cbeta",
            "id": &h.entry.id,
            "title": &h.entry.title,
            "score": h.score,
            "path": &h.entry.path,
            "fetch": {"tool": "cbeta_fetch", "args": {"id": &h.entry.id}},
            "resolvedBy": "title-index"
        });
        out.push((h.score + bias, v));
    }
    out
}

fn resolve_title_candidates_tipitaka(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let idx = load_or_build_tipitaka_index();
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for h in best_match_tipitaka(idx, q, limit_per_source) {
        if h.score < min_score {
            continue;
        }
        let bias = if prefer_source == Some("tipitaka") {
            0.02
        } else {
            0.0
        };
        let stem = Path::new(&h.entry.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&h.entry.id)
            .to_string();
        let v = json!({
            "source": "tipitaka",
            "id": &stem,
            "title": &h.entry.title,
            "score": h.score,
            "path": &h.entry.path,
            "meta": &h.entry.meta,
            "fetch": {"tool": "tipitaka_fetch", "args": {"id": &stem}},
            "resolvedBy": "title-index"
        });
        out.push((h.score + bias, v));
    }
    out
}

fn resolve_title_candidates_gretil(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let idx = load_or_build_gretil_index();
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for h in best_match_gretil(idx, q, limit_per_source) {
        if h.score < min_score {
            continue;
        }
        let bias = if prefer_source == Some("gretil") {
            0.02
        } else {
            0.0
        };
        let v = json!({
            "source": "gretil",
            "id": &h.entry.id,
            "title": &h.entry.title,
            "score": h.score,
            "path": &h.entry.path,
            "meta": &h.entry.meta,
            "fetch": {"tool": "gretil_fetch", "args": {"id": &h.entry.id}},
            "resolvedBy": "title-index"
        });
        out.push((h.score + bias, v));
    }
    out
}

fn resolve_title_candidates_sarit(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let idx = load_or_build_sarit_index();
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for h in best_match_sarit(idx, q, limit_per_source) {
        if h.score < min_score {
            continue;
        }
        let bias = if prefer_source == Some("sarit") {
            0.02
        } else {
            0.0
        };
        let v = json!({
            "source": "sarit",
            "id": &h.entry.id,
            "title": &h.entry.title,
            "score": h.score,
            "path": &h.entry.path,
            "meta": &h.entry.meta,
            "fetch": {"tool": "sarit_fetch", "args": {"id": &h.entry.id}},
            "resolvedBy": "title-index"
        });
        out.push((h.score + bias, v));
    }
    out
}

fn resolve_title_candidates_muktabodha(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let idx = load_or_build_muktabodha_index();
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for h in best_match_muktabodha(idx, q, limit_per_source) {
        if h.score < min_score {
            continue;
        }
        let bias = if prefer_source == Some("muktabodha") {
            0.02
        } else {
            0.0
        };
        let v = json!({
            "source": "muktabodha",
            "id": &h.entry.id,
            "title": &h.entry.title,
            "score": h.score,
            "path": &h.entry.path,
            "meta": &h.entry.meta,
            "fetch": {"tool": "muktabodha_fetch", "args": {"id": &h.entry.id}},
            "resolvedBy": "title-index"
        });
        out.push((h.score + bias, v));
    }
    out
}

fn resolve_title_candidates_research(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    if !research_root().is_dir() {
        return Vec::new();
    }
    let idx = load_or_build_research_index();
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for h in best_match_research(idx, q, limit_per_source) {
        if h.score < min_score {
            continue;
        }
        let bias = if prefer_source == Some("research") {
            0.02
        } else {
            0.0
        };
        let v = json!({
            "source": "research",
            "id": &h.entry.id,
            "title": &h.entry.title,
            "score": h.score,
            "path": &h.entry.path,
            "meta": &h.entry.meta,
            "fetch": {"tool": "research_fetch", "args": {"id": &h.entry.id}},
            "resolvedBy": "title-index"
        });
        out.push((h.score + bias, v));
    }
    out
}

fn resolve_title_candidates_shinzen(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let idx = load_or_build_shinzen_index();
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    for h in best_match_sarit(idx, q, limit_per_source) {
        if h.score < min_score {
            continue;
        }
        let bias = if prefer_source == Some("shinzen") {
            0.02
        } else {
            0.0
        };
        let v = json!({
            "source": "shinzen",
            "id": &h.entry.id,
            "title": &h.entry.title,
            "score": h.score,
            "path": &h.entry.path,
            "meta": &h.entry.meta,
            "fetch": {"tool": "shinzen_fetch", "args": {"id": &h.entry.id}},
            "resolvedBy": "title-index"
        });
        out.push((h.score + bias, v));
    }
    out
}

fn resolve_title_candidates_shoku_shinzen(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let idx = load_or_build_shoku_shinzen_index();
    let mut out = Vec::new();
    let bias = if prefer_source == Some("shoku_shinzen") {
        0.02
    } else {
        0.0
    };
    for hit in best_match_sarit(idx, q, limit_per_source) {
        if hit.score < min_score {
            continue;
        }
        out.push((
            hit.score + bias,
            json!({
                "source":"shoku_shinzen",
                "id":hit.entry.id,
                "title":hit.entry.title,
                "score":hit.score,
                "path":hit.entry.path,
                "meta":hit.entry.meta,
                "fetch":{"tool":"shoku_shinzen_fetch","args":{"id":hit.entry.id}},
                "resolvedBy":"title-index"
            }),
        ));
    }
    out
}

/// スコアリング用の軽量正規化。buddha_core の `normalize_shinzen_search_text`
/// （private）と揃うよう、空白除去＋新字体→旧字体の主要置換だけを行う。
/// `search_shinzen_work_catalog` はこの系統の正規化で部分一致フィルタ済みなので、
/// ここでは完全一致/包含/著者一致の分類（スコア付け）にのみ使う。
fn normalize_shinzen_query(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .replace('顕', "顯")
        .replace('仏', "佛")
        .replace('経', "經")
        .replace('宝', "寶")
        .replace('実', "實")
        .replace('覚', "覺")
        .replace('教', "敎")
        .replace('権', "權")
        .replace('蔵', "藏")
        .replace('帰', "歸")
        .replace('声', "聲")
        .replace('霊', "靈")
        .replace('録', "錄")
        .replace("決択", "決擇")
        .replace('决', "決")
}

/// 真言宗全書「作品カタログ」(SZW…) から候補を出す。ページ単位の title-index
/// (`resolve_title_candidates_shinzen`) が作品名クエリにほぼ無力なため、作品名/別名/
/// 著者の正規化部分文字列マッチで候補を作る。metadata-only（頁範囲未確定）の作品は
/// fetch を付けず、書誌として引用可能である旨の note と shinzen_search への next を付す。
fn resolve_work_candidates(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
    source: &str,
    fetch_tool: &str,
    search_tool: &str,
    catalog: &ShinzenWorkCatalog,
) -> Vec<(f32, serde_json::Value)> {
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    let qn = normalize_shinzen_query(q);
    if qn.is_empty() {
        return out;
    }
    for entry in search_shinzen_work_catalog(catalog, Some(q), None, limit_per_source) {
        let title_n = normalize_shinzen_query(&entry.title);
        let title_hit = title_n.contains(&qn) || qn.contains(&title_n);
        let alias_hit = entry
            .aliases
            .iter()
            .any(|a| normalize_shinzen_query(a).contains(&qn));
        let author_hit = entry
            .author
            .as_ref()
            .map(|a| normalize_shinzen_query(a).contains(&qn))
            .unwrap_or(false);
        let base: f32 = if title_n == qn {
            1.0
        } else if title_hit || alias_hit {
            0.75
        } else if author_hit {
            0.55
        } else {
            // 正規化差でどのフィールドにも当たらない場合の床値。
            0.55
        };
        if base < min_score {
            continue;
        }
        let bias = if prefer_source == Some(source) {
            0.02
        } else {
            0.0
        };
        let mut v = json!({
            "source": source,
            "id": &entry.id,
            "title": &entry.title,
            "author": &entry.author,
            "score": base,
            "rangeCitation": &entry.range.citation,
            "confidence": &entry.confidence,
            "resolvedBy": "work-catalog"
        });
        if shinzen_work_start_fetch_id(&entry).is_some() {
            v["fetch"] = json!({"tool": fetch_tool, "args": {"id": &entry.id, "maxChars": 2000}});
        } else {
            v["note"] = json!("page range unresolved; work is citable but has no fetchable pages");
            v["next"] = json!({"tool": search_tool, "args": {"query": &entry.title}});
        }
        out.push((base + bias, v));
    }
    out
}

fn resolve_work_candidates_shinzen(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    resolve_work_candidates(
        q,
        limit_per_source,
        min_score,
        prefer_source,
        "shinzen",
        "shinzen_fetch",
        "shinzen_search",
        load_or_build_shinzen_work_catalog(),
    )
}

fn resolve_work_candidates_shoku_shinzen(
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    resolve_work_candidates(
        q,
        limit_per_source,
        min_score,
        prefer_source,
        "shoku_shinzen",
        "shoku_shinzen_fetch",
        "shoku_shinzen_search",
        load_or_build_shoku_shinzen_work_catalog(),
    )
}

// jaccard and is_subsequence moved to buddha_core::text_utils

// resolve_cbeta_path moved to buddha_core::path_resolver

// removed: unused helper

fn slice_text(text: &str, args: &serde_json::Value) -> String {
    // Slice by character positions (safe for UTF-8).
    let default_max = 8000usize;
    let start_char = args
        .get("page")
        .and_then(|v| v.as_u64())
        .and_then(|p| {
            args.get("pageSize")
                .and_then(|s| s.as_u64())
                .map(|ps| (p as usize) * (ps as usize))
        })
        .or_else(|| {
            args.get("startChar")
                .and_then(|v| v.as_u64().map(|x| x as usize))
        })
        .unwrap_or(0);
    let total_chars = text.chars().count();
    let start_char = std::cmp::min(start_char, total_chars);
    let end_char = if let (Some(p), Some(ps)) = (
        args.get("page").and_then(|v| v.as_u64()),
        args.get("pageSize").and_then(|v| v.as_u64()),
    ) {
        Some((p as usize) * (ps as usize) + (ps as usize))
    } else if let Some(ec) = args.get("endChar").and_then(|v| v.as_u64()) {
        Some(ec as usize)
    } else if let Some(mc) = args.get("maxChars").and_then(|v| v.as_u64()) {
        Some(start_char + mc as usize)
    } else {
        None
    };
    let end_char = end_char
        .map(|e| std::cmp::min(e, total_chars))
        .unwrap_or_else(|| std::cmp::min(start_char + default_max, total_chars));
    if start_char >= end_char {
        return String::new();
    }
    // Convert char indices to byte indices
    let s_byte = text
        .char_indices()
        .nth(start_char)
        .map(|(b, _)| b)
        .unwrap_or(text.len());
    let e_byte = text
        .char_indices()
        .nth(end_char)
        .map(|(b, _)| b)
        .unwrap_or(text.len());
    if s_byte > e_byte {
        return String::new();
    }
    text[s_byte..e_byte].to_string()
}

fn slice_text_bounds(
    text: &str,
    start_char: usize,
    max_chars: usize,
) -> (String, usize, usize, usize) {
    let total_chars = text.chars().count();
    let effective_start = std::cmp::min(start_char, total_chars);
    let target_end = effective_start.saturating_add(max_chars);
    let effective_end = std::cmp::min(target_end, total_chars);

    let start_byte = if effective_start == total_chars {
        text.len()
    } else {
        text.char_indices()
            .nth(effective_start)
            .map(|(idx, _)| idx)
            .unwrap_or(text.len())
    };
    let end_byte = if effective_end == total_chars {
        text.len()
    } else {
        text.char_indices()
            .nth(effective_end)
            .map(|(idx, _)| idx)
            .unwrap_or(text.len())
    };

    let slice = if start_byte <= end_byte {
        text[start_byte..end_byte].to_string()
    } else {
        String::new()
    };

    (slice, total_chars, effective_start, effective_end)
}

/// CBETA の matched_id（`T0235` / `T10n0299` / `T08n0235` 等の揺れ）を
/// DILA オンラインリーダの作品 id（`T0235` 形式＝canon＋Taisho番号）へ正規化する。
/// canon＝先頭アルファベット。番号＝末尾の `n`/`N` 以降、無ければ canon 直後の数字。
fn cbeta_dila_id(matched_id: &str) -> Option<String> {
    let canon: String = matched_id
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if canon.is_empty() {
        return None;
    }
    let tail = match matched_id.rfind(['n', 'N']) {
        Some(pos) => &matched_id[pos + 1..],
        None => &matched_id[canon.len()..],
    };
    let num: String = tail.chars().filter(|c| c.is_ascii_digit()).collect();
    if num.is_empty() {
        return None;
    }
    Some(format!("{}{}", canon, num))
}

/// ローカル5コーパス（cbeta/tipitaka/gretil/sarit/muktabodha）の出典情報
/// `(citation, sourceUrl)` を組む。shinzen は対象外（biblio/preferredCitation が担う）。
/// 不確かな URL（既定ブランチ未特定など）は None を返し、誤った出典を出さない。
fn local_source_link(
    source: &str,
    matched_id: Option<&str>,
    path: &Path,
) -> (Option<String>, Option<String>) {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned());
    let file_name = path.file_name().map(|s| s.to_string_lossy().into_owned());
    match source {
        "cbeta" => match matched_id {
            Some(mid) if !mid.is_empty() => {
                let url =
                    cbeta_dila_id(mid).map(|d| format!("https://cbetaonline.dila.edu.tw/zh/{}", d));
                (Some(format!("CBETA {}", mid)), url)
            }
            _ => (None, None),
        },
        "sarit" => {
            // SARIT-corpus は TEI ファイルがリポジトリ直下・default branch=master（repo.rs で確認済）。
            let citation = stem.as_ref().map(|s| format!("SARIT: {}", s));
            let url = file_name
                .as_ref()
                .map(|f| format!("https://github.com/sarit/SARIT-corpus/blob/master/{}", f));
            (citation, url)
        }
        "tipitaka" => {
            // repo.rs の clone はブランチ未指定＝既定ブランチを特定できないため URL は出さない。
            (
                stem.as_ref().map(|s| format!("Tipitaka (romn): {}", s)),
                None,
            )
        }
        "gretil" => {
            // 個別ファイルは zip 配布で安定 URL が無い。コーパストップのみ提示。
            (
                stem.as_ref().map(|s| format!("GRETIL: {}", s)),
                Some("https://gretil.sub.uni-goettingen.de/".to_string()),
            )
        }
        "muktabodha" => (stem.as_ref().map(|s| format!("Muktabodha: {}", s)), None),
        "research" => (stem.as_ref().map(|s| format!("Research: {}", s)), None),
        _ => (None, None),
    }
}

/// Compute model-facing pagination metadata using Unicode character offsets. This deliberately does
/// not inspect the decorated output because highlight markers change its byte and character length.
fn fetch_page_bounds(
    text: &str,
    args: &serde_json::Value,
    full: bool,
    cap: usize,
) -> (usize, usize, usize, bool) {
    let total = text.chars().count();
    let start = args
        .get("page")
        .and_then(|v| v.as_u64())
        .and_then(|p| {
            args.get("pageSize")
                .and_then(|s| s.as_u64())
                .map(|ps| (p as usize) * (ps as usize))
        })
        .or_else(|| {
            args.get("startChar")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize)
        })
        .unwrap_or(0)
        .min(total);
    let window_end = if full {
        total
    } else {
        let end = if let (Some(p), Some(ps)) = (
            args.get("page").and_then(|v| v.as_u64()),
            args.get("pageSize").and_then(|v| v.as_u64()),
        ) {
            (p as usize) * (ps as usize) + (ps as usize)
        } else if let Some(ec) = args.get("endChar").and_then(|v| v.as_u64()) {
            ec as usize
        } else if let Some(mc) = args.get("maxChars").and_then(|v| v.as_u64()) {
            start + mc as usize
        } else {
            start + 8000
        };
        end.max(start).min(total)
    };
    let ret_end = window_end.min(start.saturating_add(cap));
    (total, start, ret_end, start > 0 || ret_end < total)
}

/// 返却スライスの終端文字位置を `slice_text` と同じ規則で算出し、続きがあれば `Some(next_start)`。
/// highlight 装飾で膨らむ `sliced.len()` に依存しないため `startChar=next_start` で継続取得できる。
/// `cap`＝ハンドラが出力へ課す文字数上限（無ければ `usize::MAX`）。`full`＝full 指定。
fn fetch_next_start_char(
    text: &str,
    args: &serde_json::Value,
    full: bool,
    cap: usize,
) -> Option<u64> {
    let (total, start, ret_end, _) = fetch_page_bounds(text, args, full, cap);
    if ret_end > start && ret_end < total {
        Some(ret_end as u64)
    } else {
        None
    }
}

/// Combined info handler for info({section:"all"}): version + usage + system_prompt
fn handle_info_all(id: serde_json::Value) -> serde_json::Value {
    let version_resp = handle_call(
        id.clone(),
        &json!({"name": "buddha_version", "arguments": {}}),
    );
    let usage_resp = handle_call(
        id.clone(),
        &json!({"name": "buddha_usage", "arguments": {}}),
    );
    let prompt_resp = handle_call(
        id.clone(),
        &json!({"name": "buddha_system_prompt", "arguments": {}}),
    );

    let version_text = version_resp
        .pointer("/result/content/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let usage_text = usage_resp
        .pointer("/result/content/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let prompt_text = prompt_resp
        .pointer("/result/content/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let combined = format!(
        "=== Version ===\n{}\n\n=== Usage Guide ===\n{}\n\n=== System Prompt ===\n{}",
        version_text, usage_text, prompt_text
    );

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{"type": "text", "text": combined}],
            "_meta": {"source": "info_all"}
        }
    })
}

/// 近傍ヒット（best_match_* の結果）から not-found 応答用の候補 JSON を組み立てる。
/// 各候補は {source, id, title, score, fetch:{tool, args}} 形式。
/// `use_stem` が true の場合、fetch 可能な id にファイル stem を用いる（tipitaka 等）。
/// それ以外は index の entry.id（buddha_resolve の fetch と同じ慣習）を用いる。
fn fetch_candidates_from_hits(
    source: &str,
    hits: &[ScoredHit],
    use_stem: bool,
) -> Vec<serde_json::Value> {
    hits.iter()
        .map(|h| {
            let cid = if use_stem {
                Path::new(&h.entry.path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&h.entry.id)
                    .to_string()
            } else {
                h.entry.id.clone()
            };
            json!({
                "source": source,
                "id": &cid,
                "title": &h.entry.title,
                "score": h.score,
                "fetch": {"tool": format!("{}_fetch", source), "args": {"id": &cid}}
            })
        })
        .collect()
}

/// fetch 系ハンドラの「見つからない」応答を、エージェントが自己修復できる形で組み立てる。
/// 戻り値は tools/call の `result` 部分（jsonrpc エンベロープは呼び出し側で付与する）。
/// unified モードでは呼び出し口の `rewrite_meta_suggestions` が
/// `_meta.candidates[].fetch` と `_meta.suggestions[]` を unified ツール名へ書き換える。
fn fetch_not_found_response(
    source: &str,
    query: &str,
    mut candidates: Vec<serde_json::Value>,
) -> serde_json::Value {
    if source != "tipitaka" && buddha_core::detect_source(query).is_some() {
        candidates.clear();
    }
    let mut lines = vec![format!("not found: '{}' in {}.", query, source)];
    if !candidates.is_empty() {
        lines.push("Nearest candidates:".to_string());
        for c in candidates.iter() {
            let cid = c.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let ctitle = c.get("title").and_then(|v| v.as_str()).unwrap_or("");
            lines.push(format!("- {}  {}", cid, ctitle));
        }
    }
    let candidate_hint = if candidates.is_empty() {
        ""
    } else {
        "Run one of _meta.candidates[].fetch, or "
    };
    lines.push(format!(
        "{}retry with resolve({{query:\"{}\"}}) / title_search({{source:\"{}\", query:\"{}\"}}).",
        candidate_hint, query, source, query
    ));
    json!({
        "content": [{"type": "text", "text": lines.join("\n")}],
        "isError": true,
        "_meta": {
            "error": "not_found",
            "source": source,
            "query": query,
            "candidates": candidates,
            "suggestions": [
                {"tool": "buddha_resolve", "args": {"query": query}}
            ]
        }
    })
}

fn metadata_only_work_search_action(tool: &str, title: &str) -> serde_json::Value {
    json!({
        "tool":tool,
        "args":{"query":title,"maxResults":5,"maxMatchesPerFile":3},
        "reason":"metadata-only"
    })
}

fn line_context_error(
    xml: &str,
    args: &serde_json::Value,
    numbered: bool,
) -> Option<serde_json::Value> {
    let line = args.get("lineNumber")?.as_u64()? as usize;
    let (valid, range) = if numbered {
        let lines = buddha_core::extract_shinzen_lines(xml);
        if lines.is_empty() {
            return Some(
                json!({"category":"not_found", "code":"NOT_FOUND", "field":"lineNumber", "retryable":false, "message":"No numbered lines found"}),
            );
        }
        let min = lines.iter().map(|item| item.number).min().unwrap();
        let max = lines.iter().map(|item| item.number).max().unwrap();
        (
            lines.iter().any(|item| item.number == line),
            format!("{min}..={max}"),
        )
    } else {
        let total = xml.lines().count();
        (line > 0 && line <= total, format!("1..={total}"))
    };
    if valid {
        None
    } else {
        Some(
            json!({"category":"invalid_argument", "code":"INVALID_ARGUMENT", "field":"lineNumber", "retryable":false, "message":format!("Line {line} is outside valid range {range} or absent")}),
        )
    }
}

fn empty_line_context_error(
    text: &str,
    extraction_method: &str,
    numbered: bool,
) -> Option<serde_json::Value> {
    if !extraction_method.contains("line-context") {
        return None;
    }
    let has_text = if numbered {
        text.lines().any(|line| {
            line.split_once(']')
                .map(|(_, body)| !body.trim().is_empty())
                .unwrap_or(false)
        })
    } else {
        !text.trim().is_empty()
    };
    if has_text {
        None
    } else {
        Some(
            json!({"category":"not_found", "code":"NOT_FOUND", "field":"lineNumber", "retryable":false, "message":"Line context not found"}),
        )
    }
}

fn line_error_response(id: serde_json::Value, error: serde_json::Value) -> serde_json::Value {
    json!({"jsonrpc":"2.0", "id":id, "result":{"isError":true, "content":[{"type":"text", "text":error["message"]}], "_meta":{"error":error}}})
}

fn handle_call(id: serde_json::Value, params: &serde_json::Value) -> serde_json::Value {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let source = if matches!(name, "search" | "pipeline") {
        args.get("source").and_then(|v| v.as_str()).unwrap_or("")
    } else {
        name.strip_suffix("_search")
            .or_else(|| name.strip_suffix("_pipeline"))
            .unwrap_or("")
    };
    let indic = matches!(
        source,
        "tipitaka" | "gretil" | "sarit" | "muktabodha" | "research"
    );
    let loose = args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false);
    if indic
        && loose
        && args
            .get("query")
            .and_then(|v| v.as_str())
            .is_some_and(buddha_core::text_utils::indic_query_is_regex)
    {
        let error = json!({"category":"invalid_argument", "code":"INVALID_ARGUMENT", "field":"loose", "retryable":false, "message":"loose cannot be combined with a regex query"});
        return line_error_response(id, error);
    }
    let mut response = handle_call_inner(id, params);
    if matches!(
        source,
        "cbeta"
            | "tipitaka"
            | "gretil"
            | "sarit"
            | "muktabodha"
            | "shinzen"
            | "shoku_shinzen"
            | "research"
    ) && response
        .pointer("/result/isError")
        .and_then(|v| v.as_bool())
        != Some(true)
    {
        if let Some(query) = args.get("query").and_then(|v| v.as_str()) {
            let is_regex = buddha_core::text_utils::looks_like_user_regex(query)
                || (query.contains('|')
                    && !matches!(source, "cbeta" | "shinzen" | "shoku_shinzen"));
            if let Some(result) = response.get_mut("result").and_then(|v| v.as_object_mut()) {
                let meta = result.entry("_meta").or_insert_with(|| json!({}));
                meta["queryMode"] = json!(if indic && loose {
                    "loose"
                } else if is_regex {
                    "regex"
                } else {
                    "phrase"
                });
                if indic
                    && !loose
                    && !is_regex
                    && query.is_ascii()
                    && meta
                        .get("totalFilesMatched")
                        .or_else(|| meta.get("totalFiles"))
                        .and_then(|v| v.as_u64())
                        == Some(0)
                {
                    let mut retry_args = args.clone();
                    retry_args["loose"] = json!(true);
                    meta["hint"] =
                        json!("No matches. Retry with loose:true to ignore diacritics and case.");
                    meta["nextActions"] = json!([{"tool":name, "args":retry_args}]);
                }
                if is_regex {
                    if meta.get("warnings").is_none() {
                        meta["warnings"] = json!([]);
                    }
                    if let Some(warnings) = meta.get_mut("warnings").and_then(|v| v.as_array_mut())
                    {
                        warnings.push(json!("Regex matches do not cross lines. Remove regex symbols to search as a phrase."));
                    }
                }
                if is_regex {
                    let warning = "Regex matches do not cross lines. Remove regex symbols to search as a phrase.";
                    if let Some(text) = result
                        .get_mut("content")
                        .and_then(|v| v.get_mut(0))
                        .and_then(|v| v.get_mut("text"))
                    {
                        if let Some(original) = text.as_str() {
                            *text = json!(format!("Warning: {warning}\n{original}"));
                        }
                    }
                }
            }
        }
    }
    response
}

fn handle_call_inner(id: serde_json::Value, params: &serde_json::Value) -> serde_json::Value {
    let name_raw = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args_raw = params.get("arguments").cloned().unwrap_or(json!({}));

    let local_search = matches!(
        name_raw,
        "cbeta_search"
            | "tipitaka_search"
            | "gretil_search"
            | "sarit_search"
            | "muktabodha_search"
            | "research_search"
            | "shinzen_search"
            | "shoku_shinzen_search"
    ) || (name_raw == "search"
        && matches!(
            args_raw.get("source").and_then(|v| v.as_str()),
            None | Some(
                "all"
                    | "cbeta"
                    | "tipitaka"
                    | "gretil"
                    | "sarit"
                    | "muktabodha"
                    | "shinzen"
                    | "shoku_shinzen"
                    | "research"
            )
        ));
    if let Some(query) = args_raw
        .get("query")
        .and_then(|v| v.as_str())
        .filter(|q| local_search && buddha_core::text_utils::looks_like_user_regex(q))
    {
        if let Err(error) = regex::Regex::new(query) {
            let message = format!("Invalid regex: {error}");
            let error = json!({"category":"invalid_argument", "code":"INVALID_ARGUMENT", "field":"query", "retryable":false, "message":message});
            return json!({"jsonrpc":"2.0", "id":id, "result":{"isError":true, "content":[{"type":"text", "text":message}], "_meta":{"error":error}, "structuredContent":{"status":"error", "error":error}}});
        }
    }

    if crate::unified::is_unified_mode()
        && (crate::unified::is_unified_tool(name_raw) || name_raw == "tibetan_search")
    {
        if let Some(response) = crate::unified::validate_unified_call(&id, name_raw, &args_raw) {
            return response;
        }
    }

    // Cross-corpus operations use the same implementation as CLI, without index writes.
    if name_raw == "verify"
        || (name_raw == "fetch" && args_raw.get("ids").is_some())
        || (name_raw == "search"
            && args_raw
                .get("source")
                .and_then(|v| v.as_str())
                .is_none_or(|s| s == "all" || s == "local"))
    {
        let source = args_raw.get("source").and_then(|v| v.as_str());
        let number = |key: &str, default: usize| {
            args_raw
                .get(key)
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(default)
        };
        let value = match name_raw {
            "verify" => buddha_core::operations::verify_with_options(
                args_raw["id"].as_str().unwrap_or(""),
                args_raw["quote"].as_str().unwrap_or(""),
                args_raw.get("lb").and_then(|v| v.as_str()),
                args_raw
                    .get("lineNumber")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                source,
                args_raw
                    .get("includeNotes")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            ),
            "fetch" => {
                let ids = args_raw["ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect::<Vec<_>>();
                buddha_core::operations::fetch_many_with_options(
                    &ids,
                    source,
                    number("maxChars", 2000),
                    &buddha_core::operations::FetchOptions {
                        lb: args_raw["lb"].as_str().map(str::to_owned),
                        line_number: args_raw["lineNumber"].as_u64().map(|n| n as usize),
                        context_before: number("contextBefore", number("contextLines", 2)),
                        context_after: number("contextAfter", number("contextLines", 5)),
                        start_char: number("startChar", 0),
                    },
                )
            }
            _ => Ok(buddha_core::operations::search_all(
                args_raw["query"].as_str().unwrap_or(""),
                source == Some("all"),
                number("maxResults", 20),
                number("offset", 0),
                args_raw["loose"].as_bool().unwrap_or(false),
                number("maxMatchesPerFile", 5),
            )),
        };
        let mut response = buddha_core::operations::response(id, value);
        response["result"]["structuredContent"]["tool"] = json!(name_raw);
        return response;
    }

    // Unified dispatch: translate unified tool names to legacy names
    let (name, args) = if crate::unified::is_unified_mode()
        && crate::unified::is_unified_tool(name_raw)
    {
        let (legacy_name, legacy_args) = crate::unified::dispatch_unified(name_raw, &args_raw);
        // Handle _error from dispatch
        if legacy_name == "_error" {
            let msg = legacy_args
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("dispatch error");
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "content": [{"type":"text","text": msg}], "isError": true }
            });
        }
        // Handle _fetch_detect_failed: source could not be inferred from the id.
        // Probe the local GRETIL/SARIT/MUKTABODHA corpora by file existence only
        // (no network, no index build, no corpus clone) to recover bare file stems.
        if legacy_name == "_fetch_detect_failed" {
            let probe_id = legacy_args
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut hits: Vec<&'static str> = Vec::new();
            if resolve_gretil_path_direct(&probe_id).is_some() {
                hits.push("gretil");
            }
            if resolve_sarit_path_direct(&probe_id).is_some() {
                hits.push("sarit");
            }
            if resolve_muktabodha_path_direct(&probe_id).is_some() {
                hits.push("muktabodha");
            }
            if resolve_research_path_direct(&probe_id).is_some() {
                hits.push("research");
            }
            match hits.as_slice() {
                // Exactly one corpus owns this stem → re-dispatch to its legacy fetch
                // and annotate the response so the caller knows how source was resolved.
                [detected] => {
                    let detected: &str = detected;
                    let legacy_fetch = match detected {
                        "gretil" => "gretil_fetch",
                        "sarit" => "sarit_fetch",
                        "research" => "research_fetch",
                        _ => "muktabodha_fetch",
                    };
                    let inner_params = json!({"name": legacy_fetch, "arguments": legacy_args});
                    let mut resp = handle_call(id, &inner_params);
                    if let Some(result_obj) = resp.get_mut("result").and_then(|r| r.as_object_mut())
                    {
                        let meta = result_obj.entry("_meta").or_insert_with(|| json!({}));
                        if let Some(m) = meta.as_object_mut() {
                            m.insert("sourceDetectedBy".to_string(), json!("file-probe"));
                            m.insert("detectedSource".to_string(), json!(detected));
                        }
                    }
                    return resp;
                }
                // No corpus owns it → not-found, steer toward resolve / explicit source.
                [] => {
                    let mut result = fetch_not_found_response("auto", &probe_id, vec![]);
                    let msg = format!(
                            "Could not detect source for id '{}'. Use resolve({{query:\"{}\"}}) or specify source explicitly (cbeta, tipitaka, gretil, sarit, muktabodha, shinzen, shoku_shinzen, sat, jozen).",
                            probe_id, probe_id
                        );
                    if let Some(first) = result
                        .get_mut("content")
                        .and_then(|c| c.as_array_mut())
                        .and_then(|a| a.first_mut())
                    {
                        first["text"] = json!(msg);
                    }
                    return json!({"jsonrpc":"2.0","id": id, "result": result});
                }
                // Multiple corpora own it → ambiguous, require explicit source.
                _ => {
                    let candidates: Vec<serde_json::Value> = hits
                        .iter()
                        .map(|s| {
                            json!({
                                "source": s,
                                "id": probe_id,
                                "fetch": {"tool": format!("{}_fetch", s), "args": {"id": probe_id}}
                            })
                        })
                        .collect();
                    let msg = format!(
                        "id '{}' exists in multiple corpora: {}. Specify source explicitly.",
                        probe_id,
                        hits.join(", ")
                    );
                    return json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": msg}],
                            "isError": true,
                            "_meta": {
                                "error": "ambiguous_source",
                                "query": probe_id,
                                "candidates": candidates
                            }
                        }
                    });
                }
            }
        }
        // Handle _info_all (combined info)
        if legacy_name == "_info_all" {
            let mut resp = handle_info_all(id);
            crate::unified::rewrite_meta_suggestions(&mut resp);
            return resp;
        }
        (legacy_name, legacy_args)
    } else {
        (name_raw.to_string(), args_raw)
    };
    let name = name.as_str();
    let local_root = if name.starts_with("cbeta_") {
        Some(cbeta_root())
    } else if name.starts_with("tipitaka_") {
        Some(tipitaka_root())
    } else if name.starts_with("gretil_") {
        Some(gretil_root())
    } else if name.starts_with("sarit_") {
        Some(sarit_root())
    } else if name.starts_with("muktabodha_") {
        Some(muktabodha_root())
    } else if name.starts_with("research_") {
        Some(research_root())
    } else {
        None
    };
    if let Some(root) = local_root.filter(|root| !root.exists()) {
        let message = format!(
            "Corpus not installed: {}. Run buddha init or install the corpus.",
            root.display()
        );
        return json!({"jsonrpc":"2.0", "id":id, "result": {"content":[{"type":"text", "text":message}], "isError":true, "_meta":{"available":false,"error":{"category":"data_unavailable","code":"corpus_not_installed","field":"source","retryable":false}}}});
    }

    match name {
        "buddha_version" => {
            let data_status = json!({
                "cbeta": cbeta_root().exists(),
                "tipitaka": tipitaka_root().exists(),
                "gretil": gretil_root().exists(),
                "sarit": sarit_root().exists(),
                "muktabodha": muktabodha_root().exists(),
                "shinzen": shinzen_library_available(),
                "research": research_root().exists(),
            });
            let version_info = json!({
                "version": VERSION,
                "name": "buddha-mcp",
                "description": "MCP server for Buddhist scripture retrieval (CBETA, Tipitaka, GRETIL, SARIT, MUKTABODHA, SHINZEN, SAT, JOZEN, Tibetan online search)",
                "homepage": "https://github.com/sinryo/buddha-cli",
                "data_available": data_status,
                "data_path": buddha_home().to_string_lossy(),
                "optimizations": [
                    "ripgrep-based regex search",
                    "ignore-based parallel file walking",
                    "memory-mapped I/O",
                    "LTO enabled"
                ],
                "features": [
                    "CBETA Chinese Buddhist Canon (大正藏)",
                    "Tipitaka Pāli Canon (パーリ聖典)",
                    "GRETIL Sanskrit Texts (梵語文献)",
                    "SARIT TEI P5 corpus",
                    "MUKTABODHA Sanskrit library (IAST)",
                    "SHINZEN 真言宗全書 local TEI corpus",
                    "SHOKU_SHINZEN 続真言宗全書 local TEI corpus",
                    "SAT Database search",
                    "Jodo Shu Zensho (浄土宗全書) search/fetch (online)",
                    "Tibetan online full-text search (BUDA/BDRC, Adarshah)"
                ]
            });
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{"type": "text", "text": serde_json::to_string_pretty(&version_info).unwrap_or_default()}],
                    "_meta": version_info
                }
            });
        }
        "buddha_usage" => {
            let guide = r#"Buddha usage guide:

## FASTEST: Direct ID access (no search needed!)

### CBETA (Chinese Buddhist Canon)
If you know the Taisho number, use fetch with id directly:
- T0001 = 長阿含經 (Dirghagama)
- T0099 = 雜阿含經 (Samyuktagama)
- T0125 = 增壹阿含經 (Ekottaragama)
- T0262 = 妙法蓮華經 (Lotus Sutra)
- T0235 = 金剛般若波羅蜜經 (Diamond Sutra)
- T0251 = 般若波羅蜜多心經 (Heart Sutra)
- T0945 = 大佛頂首楞嚴經 (Shurangama Sutra)
- T2076 = 景德傳燈錄

Example: fetch({id: "T0262"}) - instant! (source auto-detected)

### Tipitaka (Pāli Canon)
Use Nikāya codes directly with fetch:
- DN = Dīghanikāya (長部) - e.g., DN1, DN2
- MN = Majjhimanikāya (中部) - e.g., MN1, MN2
- SN = Saṃyuttanikāya (相応部) - e.g., SN1
- AN = Aṅguttaranikāya (増支部) - e.g., AN1
- KN = Khuddakanikāya (小部)

Examples:
- fetch({id: "DN1"}) - Brahmajāla Sutta (梵網経)
- fetch({id: "MN1"}) - Mūlapariyāya Sutta
- fetch({id: "s0101m.mul"}) - Direct file access

### GRETIL (Sanskrit TEI)
Use file stem directly with fetch:
- saddharmapuNDarIka = 法華經 (Lotus Sutra)
- vajracchedikA = 金剛般若經 (Diamond Sutra)
- prajJApAramitAhRdayasUtra = 般若心經 (Heart Sutra)
- azvaghoSa-buddhacarita = 佛所行讚 (Buddhacarita)
- laGkAvatArasUtra = 楞伽經 (Lankavatara Sutra)
- mahAparinirvANasUtra = 大般涅槃經 (Mahaparinirvana Sutra)

Examples:
- fetch({source: "gretil", id: "saddharmapuNDarIka"}) - Lotus Sutra Sanskrit
- fetch({source: "gretil", id: "vajracchedikA"}) - Diamond Sutra Sanskrit
- fetch({source: "gretil", id: "sa_azvaghoSa-buddhacarita"}) - with sa_ prefix also works

### SARIT (TEI P5)
Use file stem directly with fetch:
- fetch({source: "sarit", id: "asvaghosa-buddhacarita"})

### MUKTABODHA (Sanskrit library; local files)
Use file stem directly with fetch:
- fetch({source: "muktabodha", id: "<file-stem>"})

### SHINZEN (真言宗全書, local TEI)
To find a WORK (title/author), use work_catalog FIRST:
- work_catalog({source: "shinzen", query: "即身成佛"})  # returns SZW work ids with page ranges
- fetch({id: "SZW0001"})  # opens the work's first page (source auto-detected)
- fetch({id: "SZ09p0243"})  # direct page access
- search({source: "shinzen", query: "法身偈"})  # passage-level full-text search
For citations prefer _meta.preferredCitation (e.g. 頼瑜『即身成佛義顯得鈔』、真言宗全書 第13巻 047頁).
confidence=metadata-only means the work is citable but its page range is unresolved; use search instead of fetch.

### SHOKU_SHINZEN (続真言宗全書, local TEI)
- work_catalog({source: "shoku_shinzen", query: "<title-or-author>"}) returns SKZW work ids and nextActions.
- fetch({id: "SKZW0001", maxChars: 2000}) opens a resolved work; fetch({id: "SKZ02p0128"}) opens a page.
- confidence=metadata-only is bibliographic only: execute its search nextAction instead of fetching the SKZW id.
- Prefer preferredCitation from search/fetch results.

## Online sources (no local data needed)

### SAT Database (online)
Flow: search({source:"sat"}) -> fetch with useid
- search({source: "sat", query: "法華経", exact: true})
- fetch({useid: "..."})  # use startid/useid from search results

### Jodo Shu Zensho (浄土宗全書, online)
Flow: search({source:"jozen"}) -> fetch with lineno
- search({source: "jozen", query: "薬師"})
- fetch({lineno: "J01_0200B19"})

### Tibetan full-text search (online)
- tibetan_search({query: "བདེ་བ", sources: ["buda","adarshah"], exact: true})
  - Tibetan Unicode or EWTS/Wylie accepted (best-effort auto-conversion)

## If corpus/ID is unknown
- Use resolve({query: "法華経"}) first, then follow the recommended fetch calls.

## Standard flow (when ID unknown)
1. Use search({source, query}) -> read _meta.fetchSuggestions
2. Call fetch with {id, lineNumber, contextBefore:1, contextAfter:3, highlight:"検索語", format:"plain"}
3. IMPORTANT: Always include 'highlight' parameter with the search term!
4. Use pipeline only for multi-file summary; set autoFetch=false by default

## Troubleshooting: If lineNumber doesn't work
- ALWAYS pass 'highlight' param with search term for verification
- Use larger contextBefore/contextAfter (e.g., 10-20 lines)
- For very long texts, use part/juan parameter instead (CBETA): cbeta_fetch({id:"T0279", part:"001"})
"#;
            return json!({
                "jsonrpc":"2.0",
                "id": id,
                "result": { "content": [{"type":"text","text": guide}], "_meta": {"source": "buddha_usage"} }
            });
        }
        "buddha_system_prompt" => {
            let prompt = include_str!("../../docs/buddha_system_prompt.txt");
            return json!({
                "jsonrpc":"2.0",
                "id": id,
                "result": { "content": [{"type":"text","text": prompt}], "_meta": {"source": "buddha_system_prompt"} }
            });
        }
        "buddha_profile" => {
            let tool = args
                .get("tool")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let call_args = args.get("arguments").cloned().unwrap_or(json!({}));
            let iterations = args
                .get("iterations")
                .and_then(|v| v.as_u64())
                .unwrap_or(10)
                .clamp(1, 10_000) as usize;
            let warmup = args
                .get("warmup")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .clamp(0, 10_000) as usize;
            let include_samples = args
                .get("includeSamples")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            if tool.is_empty() || tool == "buddha_profile" {
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "invalid tool"}], "_meta": {"tool": tool, "ok": false} }});
            }

            let params = json!({"name": tool, "arguments": call_args});

            // Warmup (ignore timings)
            for _ in 0..warmup {
                let _ = handle_call(json!(0), &params);
            }

            let mut samples_ms: Vec<f64> = Vec::with_capacity(iterations);
            for i in 0..iterations {
                let t0 = Instant::now();
                let _ = handle_call(json!(i as u64), &params);
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                samples_ms.push(dt);
            }

            let mut sorted = samples_ms.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mean_ms = if samples_ms.is_empty() {
                0.0
            } else {
                samples_ms.iter().sum::<f64>() / (samples_ms.len() as f64)
            };
            let pct = |p: f64| -> f64 {
                if sorted.is_empty() {
                    return 0.0;
                }
                let n = sorted.len();
                let idx = ((p * (n as f64 - 1.0)).round() as usize).min(n - 1);
                sorted[idx]
            };
            let min_ms = *sorted.first().unwrap_or(&0.0);
            let max_ms = *sorted.last().unwrap_or(&0.0);
            let p50 = pct(0.50);
            let p90 = pct(0.90);
            let p95 = pct(0.95);
            let p99 = pct(0.99);

            let summary = format!(
                "buddha_profile tool={}\niterations={} warmup={}\nmin={:.3}ms p50={:.3}ms mean={:.3}ms p90={:.3}ms p95={:.3}ms p99={:.3}ms max={:.3}ms\n",
                tool, iterations, warmup, min_ms, p50, mean_ms, p90, p95, p99, max_ms
            );

            let meta = json!({
                "tool": tool,
                "iterations": iterations,
                "warmup": warmup,
                "minMs": min_ms,
                "p50Ms": p50,
                "meanMs": mean_ms,
                "p90Ms": p90,
                "p95Ms": p95,
                "p99Ms": p99,
                "maxMs": max_ms,
                "samplesMs": if include_samples { Some(samples_ms) } else { None::<Vec<f64>> }
            });

            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "buddha_resolve" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if q.is_empty() {
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "query is empty"}], "_meta": {"query": q, "count": 0, "candidates": []} }});
            }

            let sources: Vec<String> = args
                .get("sources")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| {
                    vec![
                        "cbeta".to_string(),
                        "tipitaka".to_string(),
                        "gretil".to_string(),
                        "sarit".to_string(),
                        "muktabodha".to_string(),
                        "shinzen".to_string(),
                        "shoku_shinzen".to_string(),
                        "research".to_string(),
                    ]
                });
            let limit_per_source = args
                .get("limitPerSource")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let limit_total = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let prefer_source = args
                .get("preferSource")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let min_score = args.get("minScore").and_then(|v| v.as_f64()).unwrap_or(0.1) as f32;

            let mut cands_scored: Vec<(f32, serde_json::Value)> = Vec::new();

            // Direct ID detection (fast path)
            let mut direct_id_mode = false;
            let q_nospace = q.split_whitespace().collect::<String>();
            let q_upper = q_nospace.to_ascii_uppercase();
            // CBETA: T + 1-4 digits
            if sources.iter().any(|s| s == "cbeta") && q_upper.starts_with('T') {
                let digits: String = q_upper
                    .chars()
                    .skip(1)
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if !digits.is_empty() {
                    if let Ok(n) = digits.parse::<u32>() {
                        let id_norm = format!("T{:04}", n);
                        let bias = if prefer_source.as_deref() == Some("cbeta") {
                            0.02
                        } else {
                            0.0
                        };
                        let mut cand = json!({
                                "source": "cbeta",
                                "id": id_norm,
                                "title": null,
                                "score": 1.0,
                                "fetch": {"tool": "cbeta_fetch", "args": {"id": format!("T{:04}", n)}},
                                "resolvedBy": "direct-id"
                        });
                        if buddha_core::path_resolver::resolve_cbeta_path_direct(&id_norm).is_none()
                        {
                            cand.as_object_mut().unwrap().remove("fetch");
                            cand["score"] = json!(0.0);
                            cand["resolvedBy"] = json!("unavailable-id");
                            cand["note"] = json!(buddha_core::path_resolver::cbeta_missing_hint(&id_norm).unwrap_or_else(|| "Not in local CBETA; try SAT or a title search, and work_catalog for Shingon works.".to_string()));
                            cand["next"] = json!({"tool":"sat_search","args":{"query":id_norm}});
                        }
                        cands_scored.push((1.20 + bias, cand));
                        direct_id_mode = true;
                    }
                }
            }
            // SHINZEN work-catalog direct ID (SZW + digits). Must be checked before the
            // page-ID (SZ…P…) branch since "SZW…" also starts with "SZ".
            if sources.iter().any(|s| s == "shinzen") && q_upper.starts_with("SZW") {
                let catalog = load_or_build_shinzen_work_catalog();
                if let Some(entry) = find_shinzen_work_by_id(catalog, &q_upper) {
                    let bias = if prefer_source.as_deref() == Some("shinzen") {
                        0.02
                    } else {
                        0.0
                    };
                    let mut cand = json!({
                        "source": "shinzen",
                        "id": &entry.id,
                        "title": &entry.title,
                        "author": &entry.author,
                        "score": 1.0,
                        "rangeCitation": &entry.range.citation,
                        "confidence": &entry.confidence,
                        "resolvedBy": "direct-id"
                    });
                    if shinzen_work_start_fetch_id(entry).is_some() {
                        cand["fetch"] = json!({"tool": "shinzen_fetch", "args": {"id": &entry.id}});
                    } else {
                        cand["note"] = json!(
                            "page range unresolved; work is citable but has no fetchable pages"
                        );
                        cand["next"] =
                            json!({"tool": "shinzen_search", "args": {"query": &entry.title}});
                    }
                    cands_scored.push((1.20 + bias, cand));
                    direct_id_mode = true;
                }
            }
            if sources.iter().any(|s| s == "shoku_shinzen") && q_upper.starts_with("SKZW") {
                let catalog = load_or_build_shoku_shinzen_work_catalog();
                if let Some(entry) = find_shinzen_work_by_id(catalog, &q_upper) {
                    let bias = if prefer_source.as_deref() == Some("shoku_shinzen") {
                        0.02
                    } else {
                        0.0
                    };
                    let mut candidate = json!({
                        "source":"shoku_shinzen",
                        "id":entry.id,
                        "title":entry.title,
                        "author":entry.author,
                        "score":1.0,
                        "rangeCitation":entry.range.citation,
                        "confidence":entry.confidence,
                        "resolvedBy":"direct-id"
                    });
                    if shinzen_work_start_fetch_id(entry).is_some() {
                        candidate["fetch"] =
                            json!({"tool":"shoku_shinzen_fetch","args":{"id":entry.id}});
                    } else {
                        candidate["note"] = json!(
                            "page range unresolved; work is citable but has no fetchable pages"
                        );
                        candidate["next"] = json!({
                            "tool":"shoku_shinzen_search",
                            "args":{"query":entry.title}
                        });
                    }
                    cands_scored.push((1.20 + bias, candidate));
                    direct_id_mode = true;
                }
            }
            if sources.iter().any(|s| s == "shinzen")
                && q_upper.starts_with("SZ")
                && !q_upper.starts_with("SZW")
            {
                let rest = &q_upper[2..];
                if let Some((volume, page)) = rest.split_once('P') {
                    if !volume.is_empty()
                        && !page.is_empty()
                        && volume.chars().all(|c| c.is_ascii_digit())
                        && page.chars().all(|c| c.is_ascii_digit())
                    {
                        let id_norm =
                            format!("SZ{}p{:0>4}", volume, page.parse::<usize>().unwrap_or(0));
                        let bias = if prefer_source.as_deref() == Some("shinzen") {
                            0.02
                        } else {
                            0.0
                        };
                        let cand = json!({
                            "source": "shinzen",
                            "id": id_norm,
                            "title": null,
                            "score": 1.0,
                            "fetch": {"tool": "shinzen_fetch", "args": {"id": id_norm}},
                            "resolvedBy": "direct-id"
                        });
                        cands_scored.push((1.20 + bias, cand));
                        direct_id_mode = true;
                    }
                }
            }
            if sources.iter().any(|s| s == "shoku_shinzen")
                && q_upper.starts_with("SKZ")
                && !q_upper.starts_with("SKZW")
            {
                let rest = &q_upper[3..];
                if let Some((volume, page)) = rest.split_once('P') {
                    if !volume.is_empty()
                        && !page.is_empty()
                        && volume.chars().all(|c| c.is_ascii_digit())
                        && page.chars().all(|c| c.is_ascii_digit())
                    {
                        let id_norm =
                            format!("SKZ{}p{:0>4}", volume, page.parse::<usize>().unwrap_or(0));
                        let bias = if prefer_source.as_deref() == Some("shoku_shinzen") {
                            0.02
                        } else {
                            0.0
                        };
                        let candidate = json!({
                            "source":"shoku_shinzen",
                            "id":id_norm,
                            "title":null,
                            "score":1.0,
                            "fetch":{"tool":"shoku_shinzen_fetch","args":{"id":id_norm}},
                            "resolvedBy":"direct-id"
                        });
                        cands_scored.push((1.20 + bias, candidate));
                        direct_id_mode = true;
                    }
                }
            }
            // Tipitaka: DN/MN/SN/AN/KN + digits
            if sources.iter().any(|s| s == "tipitaka") {
                for pref in ["DN", "MN", "SN", "AN", "KN"] {
                    if q_upper.starts_with(pref) {
                        let rest = q_upper[pref.len()..].to_string();
                        let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
                        if !digits.is_empty() {
                            if let Ok(n) = digits.parse::<u32>() {
                                let id_norm = format!("{}{}", pref, n);
                                let bias = if prefer_source.as_deref() == Some("tipitaka") {
                                    0.02
                                } else {
                                    0.0
                                };
                                let cand = json!({
                                    "source": "tipitaka",
                                    "id": id_norm,
                                    "title": null,
                                    "score": 1.0,
                                    "fetch": {"tool": "tipitaka_fetch", "args": {"id": format!("{}{}", pref, n)}},
                                    "resolvedBy": "direct-id"
                                });
                                cands_scored.push((1.20 + bias, cand));
                                direct_id_mode = true;
                            }
                        }
                    }
                }
            }
            // Tipitaka file stem hint
            if sources.iter().any(|s| s == "tipitaka")
                && q_nospace.contains(".mul")
                && !q_nospace.contains(' ')
            {
                let stem = q_nospace.clone();
                let bias = if prefer_source.as_deref() == Some("tipitaka") {
                    0.02
                } else {
                    0.0
                };
                let cand = json!({
                    "source": "tipitaka",
                    "id": stem,
                    "title": null,
                    "score": 1.0,
                    "fetch": {"tool": "tipitaka_fetch", "args": {"id": q_nospace}},
                    "resolvedBy": "direct-id"
                });
                cands_scored.push((1.20 + bias, cand));
                direct_id_mode = true;
            }

            // Cheap cross-corpus aliases (no index load).
            cands_scored.extend(resolve_crosswalk_candidates(
                q,
                &sources,
                prefer_source.as_deref(),
            ));

            // Common scripture names (法華経, 大日経, 十住心論 …) that title indexes miss.
            if !direct_id_mode {
                for c in buddha_core::common_titles::common_title_matches(q) {
                    let cand = if c.local {
                        json!({"source":"cbeta","id":c.id,"title":c.title,"score":1.0,
                            "fetch":{"tool":"cbeta_fetch","args":{"id":c.id}},"resolvedBy":"common-name"})
                    } else {
                        json!({"source":"sat","id":c.id,"title":c.title,"score":1.0,
                            "fetch":{"tool":"sat_search","args":{"query":c.title}},
                            "note":"Taishō vols. 56–84 are not in local CBETA: read via SAT, or SHINZEN for Shingon works",
                            "resolvedBy":"common-name"})
                    };
                    cands_scored.push((1.15, cand));
                }
            }

            // Title index resolution (CPU only). Parallelize across corpora to reduce tail latency.
            if !direct_id_mode {
                let prefer = prefer_source.as_deref();
                let do_cbeta = sources.iter().any(|s| s == "cbeta");
                let do_tipitaka = sources.iter().any(|s| s == "tipitaka");
                let do_gretil = sources.iter().any(|s| s == "gretil");
                let do_sarit = sources.iter().any(|s| s == "sarit");
                let do_muktabodha = sources.iter().any(|s| s == "muktabodha");
                let do_shinzen = sources.iter().any(|s| s == "shinzen");
                let do_shoku_shinzen = sources.iter().any(|s| s == "shoku_shinzen");
                let do_research = sources.iter().any(|s| s == "research");
                let jobs = (do_cbeta as usize)
                    + (do_tipitaka as usize)
                    + (do_gretil as usize)
                    + (do_sarit as usize)
                    + (do_muktabodha as usize)
                    + (do_shinzen as usize)
                    + (do_shoku_shinzen as usize)
                    + (do_research as usize);
                if jobs >= 2 {
                    std::thread::scope(|scope| {
                        let h_cbeta = if do_cbeta {
                            Some(scope.spawn(|| {
                                resolve_title_candidates_cbeta(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                )
                            }))
                        } else {
                            None
                        };
                        let h_tipitaka = if do_tipitaka {
                            Some(scope.spawn(|| {
                                resolve_title_candidates_tipitaka(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                )
                            }))
                        } else {
                            None
                        };
                        let h_gretil = if do_gretil {
                            Some(scope.spawn(|| {
                                resolve_title_candidates_gretil(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                )
                            }))
                        } else {
                            None
                        };
                        let h_sarit = if do_sarit {
                            Some(scope.spawn(|| {
                                resolve_title_candidates_sarit(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                )
                            }))
                        } else {
                            None
                        };
                        let h_muktabodha = if do_muktabodha {
                            Some(scope.spawn(|| {
                                resolve_title_candidates_muktabodha(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                )
                            }))
                        } else {
                            None
                        };
                        let h_shinzen = if do_shinzen {
                            Some(scope.spawn(|| {
                                let mut c = resolve_title_candidates_shinzen(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                );
                                // 作品カタログ候補はページ index 候補より上に出す（+0.05）。
                                for (s, v) in resolve_work_candidates_shinzen(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                ) {
                                    c.push((s + 0.05, v));
                                }
                                c
                            }))
                        } else {
                            None
                        };
                        let h_shoku_shinzen = if do_shoku_shinzen {
                            Some(scope.spawn(|| {
                                let mut candidates = resolve_title_candidates_shoku_shinzen(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                );
                                for (score, value) in resolve_work_candidates_shoku_shinzen(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                ) {
                                    candidates.push((score + 0.05, value));
                                }
                                candidates
                            }))
                        } else {
                            None
                        };
                        let h_research = if do_research {
                            Some(scope.spawn(|| {
                                resolve_title_candidates_research(
                                    q,
                                    limit_per_source,
                                    min_score,
                                    prefer,
                                )
                            }))
                        } else {
                            None
                        };
                        if let Some(h) = h_cbeta {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                        if let Some(h) = h_tipitaka {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                        if let Some(h) = h_gretil {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                        if let Some(h) = h_sarit {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                        if let Some(h) = h_muktabodha {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                        if let Some(h) = h_shinzen {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                        if let Some(h) = h_shoku_shinzen {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                        if let Some(h) = h_research {
                            cands_scored.extend(h.join().unwrap_or_default());
                        }
                    });
                } else {
                    if do_cbeta {
                        cands_scored.extend(resolve_title_candidates_cbeta(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                    }
                    if do_tipitaka {
                        cands_scored.extend(resolve_title_candidates_tipitaka(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                    }
                    if do_gretil {
                        cands_scored.extend(resolve_title_candidates_gretil(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                    }
                    if do_sarit {
                        cands_scored.extend(resolve_title_candidates_sarit(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                    }
                    if do_muktabodha {
                        cands_scored.extend(resolve_title_candidates_muktabodha(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                    }
                    if do_shinzen {
                        cands_scored.extend(resolve_title_candidates_shinzen(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                        // 作品カタログ候補はページ index 候補より上に出す（+0.05）。
                        for (s, v) in
                            resolve_work_candidates_shinzen(q, limit_per_source, min_score, prefer)
                        {
                            cands_scored.push((s + 0.05, v));
                        }
                    }
                    if do_shoku_shinzen {
                        cands_scored.extend(resolve_title_candidates_shoku_shinzen(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                        for (score, value) in resolve_work_candidates_shoku_shinzen(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ) {
                            cands_scored.push((score + 0.05, value));
                        }
                    }
                    if do_research {
                        cands_scored.extend(resolve_title_candidates_research(
                            q,
                            limit_per_source,
                            min_score,
                            prefer,
                        ));
                    }
                }
            }

            for (_, candidate) in &mut cands_scored {
                buddha_core::operations::check_direct_candidate(candidate);
            }
            buddha_core::operations::rank_resolve_candidates(&mut cands_scored, q);
            let mut candidates: Vec<serde_json::Value> = Vec::new();
            let mut seen: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            for (_s, v) in cands_scored.into_iter() {
                let src = v
                    .get("source")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let cid = v
                    .get("id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                if src.is_empty() || cid.is_empty() {
                    continue;
                }
                if seen.insert((src, cid)) {
                    candidates.push(v);
                }
                if candidates.len() >= limit_total {
                    break;
                }
            }
            let pick = candidates.first().cloned();

            let mut summary = format!("Candidates for '{}':\n", q);
            for (i, c) in candidates.iter().enumerate() {
                let src = c.get("source").and_then(|v| v.as_str()).unwrap_or("");
                let cid = c.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let title = c.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let sc = c.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if title.is_empty() {
                    summary.push_str(&format!("{}. [{}] {} (score {:.3})\n", i + 1, src, cid, sc));
                } else {
                    summary.push_str(&format!(
                        "{}. [{}] {}  {} (score {:.3})\n",
                        i + 1,
                        src,
                        cid,
                        title,
                        sc
                    ));
                }
            }
            if candidates.is_empty() {
                summary.push_str("0 candidates\n");
            }

            let meta = json!({
                "query": q,
                "sources": sources,
                "count": candidates.len(),
                "candidates": candidates,
                "pick": pick
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "cbeta_title_search" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_cbeta_index();
            let hits = best_match(idx, &q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| {
                    let tr = h
                        .entry
                        .meta
                        .as_ref()
                        .and_then(|m| m.get("translator"))
                        .map(|s| s.as_str())
                        .unwrap_or("");
                    if tr.is_empty() {
                        format!("{}. {}  {}", i + 1, h.entry.id, h.entry.title)
                    } else {
                        format!("{}. {}  {}  [{}]", i + 1, h.entry.id, h.entry.title, tr)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits
                .iter()
                .map(|h| {
                    let meta = h.entry.meta.as_ref();
                    let author = meta.and_then(|m| m.get("author").cloned());
                    let translator = meta.and_then(|m| m.get("translator").cloned());
                    json!({
                        "id": h.entry.id,
                        "title": h.entry.title,
                        "path": h.entry.path,
                        "score": h.score,
                        "author": author,
                        "translator": translator,
                        "meta": {
                            "author": meta.and_then(|m| m.get("author").cloned()),
                            "editor": meta.and_then(|m| m.get("editor").cloned()),
                            "translator": meta.and_then(|m| m.get("translator").cloned()),
                            "publisher": meta.and_then(|m| m.get("publisher").cloned()),
                            "date": meta.and_then(|m| m.get("date").cloned()),
                            "idno": meta.and_then(|m| m.get("idno").cloned()),
                            "canon": meta.and_then(|m| m.get("canon").cloned()),
                            "nnum": meta.and_then(|m| m.get("nnum").cloned()),
                            "juanCount": meta.and_then(|m| m.get("juanCount").cloned()),
                            "headsPreview": meta.and_then(|m| m.get("headsPreview").cloned()),
                            "respAll": meta.and_then(|m| m.get("respAll").cloned()),
                        }
                    })
                })
                .collect();
            let meta = json!({
                "count": results.len(),
                "results": results
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "cbeta_fetch" => {
            let mut matched_id: Option<String> = None;
            let mut matched_title: Option<String> = None;
            let mut matched_score: Option<f32> = None;
            let mut path: PathBuf = PathBuf::new();
            // 高速化: IDが指定されている場合は直接パス解決を試み、インデックスのロードを回避
            if let Some(id) = args.get("id").and_then(|v| v.as_str()) {
                // まず直接パス解決を試みる（インデックス不要、高速）
                if let Some(direct_path) = buddha_core::path_resolver::resolve_cbeta_path_direct(id)
                {
                    matched_id = Some(id.to_string());
                    path = direct_path;
                    // タイトルは後でインデックスから取得（オプショナル、遅延ロード）
                } else {
                    // フォールバック: インデックスから検索
                    let idx = load_or_build_cbeta_index();
                    if let Some(hit) = idx.iter().find(|e| e.id == id) {
                        matched_id = Some(hit.id.clone());
                        matched_title = Some(hit.title.clone());
                        path = PathBuf::from(&hit.path);
                    } else {
                        // 最終フォールバック: WalkDir検索
                        path = resolve_cbeta_path_by_id(id).unwrap_or_else(|| PathBuf::from(""));
                        matched_id = Some(id.to_string());
                    }
                }
            } else if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                let idx = load_or_build_cbeta_index();
                if let Some(hit) = best_match(idx, q, 1).into_iter().next() {
                    matched_id = Some(hit.entry.id.clone());
                    matched_title = Some(hit.entry.title.clone());
                    matched_score = Some(hit.score);
                    path = PathBuf::from(&hit.entry.path);
                }
            }
            // path 未解決（存在しない Taisho 番号など）で空文字列本文を返してしまうのを防ぐ。
            if path.as_os_str().is_empty() || !path.exists() {
                let q = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("query").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let idx = load_or_build_cbeta_index();
                let candidates =
                    fetch_candidates_from_hits("cbeta", &best_match(idx, &q, 3), false);
                return json!({"jsonrpc":"2.0","id": id, "result": fetch_not_found_response("cbeta", &q, candidates)});
            }
            let xml_arc = cbeta_xml_cached(&path);
            let xml = xml_arc.as_str();
            if let Some(error) = line_context_error(&xml, &args, false) {
                return line_error_response(id, error);
            }
            // includeNotes support
            let include_notes = args
                .get("includeNotes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_plain = args
                .get("format")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("plain"))
                .unwrap_or(false);

            // Effective highlight pattern (also used for focusHighlight).
            let hl_in = args
                .get("highlight")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let mut hl_use_re = args
                .get("highlightRegex")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut hl_pat: Option<String> = None;
            if let Some(h0) = &hl_in {
                let looks_like = h0.chars().any(|c| ".+*?[](){}|\\".contains(c));
                if looks_like && !hl_use_re {
                    hl_use_re = true;
                    hl_pat = Some(h0.clone());
                } else if h0.chars().any(|c| c.is_whitespace()) && !looks_like && !hl_use_re {
                    hl_use_re = true;
                    hl_pat = Some(plain_highlight_pattern(h0));
                } else if !hl_use_re && !looks_like {
                    // Expand variants and escape as regex for CBETA by default.
                    hl_use_re = true;
                    hl_pat = Some(plain_highlight_pattern(h0));
                } else {
                    hl_pat = Some(h0.clone());
                }
            }

            let mut gaiji: Option<Arc<std::collections::HashMap<String, String>>> = None;
            let mut ensure_gaiji = || {
                if gaiji.is_none() {
                    gaiji = Some(cbeta_gaiji_cached(&path, xml));
                }
            };

            let mut context_raw = None;
            // lineNumber/lb/part/head指定時の処理
            let (mut text, mut extraction_method, part_matched) = if let Some(lb) = args
                .get("lb")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                let context_before = args
                    .get("contextBefore")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(2),
                    ) as usize;
                let context_after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                    args.get("contextLines")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(5),
                ) as usize;
                let pat = format!(r#"<lb\b[^>]*\bn\s*=\s*["']{}["']"#, regex::escape(&lb));
                if let Ok(re) = Regex::new(&pat) {
                    if let Some(m) = re.find(&xml) {
                        let xml_line = xml[..m.start()].lines().count() + 1;
                        if is_plain {
                            ensure_gaiji();
                            let raw = extract_text_around_line_asymmetric(
                                &xml,
                                xml_line,
                                context_before,
                                context_after,
                            );
                            context_raw = Some(raw.clone());
                            let context_text = extract_cbeta_plain_from_snippet(
                                &raw,
                                gaiji.as_ref().unwrap(),
                                include_notes,
                            );
                            (
                                context_text,
                                format!(
                                    "plain-lb-context-{}-{}-{}",
                                    lb, context_before, context_after
                                ),
                                false,
                            )
                        } else {
                            let raw = extract_text_around_line_asymmetric(
                                &xml,
                                xml_line,
                                context_before,
                                context_after,
                            );
                            context_raw = Some(raw.clone());
                            let context_text = extract_text_opts(&raw, include_notes);
                            (
                                context_text,
                                format!("lb-context-{}-{}-{}", lb, context_before, context_after),
                                false,
                            )
                        }
                    } else {
                        if is_plain {
                            ensure_gaiji();
                            let t = extract_cbeta_plain_from_snippet(
                                &xml,
                                gaiji.as_ref().unwrap(),
                                include_notes,
                            );
                            (t, "plain-full".to_string(), false)
                        } else {
                            (
                                extract_text_opts(&xml, include_notes),
                                "full".to_string(),
                                false,
                            )
                        }
                    }
                } else {
                    if is_plain {
                        ensure_gaiji();
                        let t = extract_cbeta_plain_from_snippet(
                            &xml,
                            gaiji.as_ref().unwrap(),
                            include_notes,
                        );
                        (t, "plain-full".to_string(), false)
                    } else {
                        (
                            extract_text_opts(&xml, include_notes),
                            "full".to_string(),
                            false,
                        )
                    }
                }
            } else if let Some(line_num) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                // 新しいパラメータを優先、fallbackで古いパラメータを使用
                let context_before = args
                    .get("contextBefore")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(2),
                    ) as usize;
                let context_after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                    args.get("contextLines")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(5),
                ) as usize;
                if is_plain {
                    ensure_gaiji();
                    let raw = extract_text_around_line_asymmetric(
                        &xml,
                        line_num as usize,
                        context_before,
                        context_after,
                    );
                    context_raw = Some(raw.clone());
                    let context_text = extract_cbeta_plain_from_snippet(
                        &raw,
                        gaiji.as_ref().unwrap(),
                        include_notes,
                    );
                    (
                        context_text,
                        format!(
                            "plain-line-context-{}-{}-{}",
                            line_num, context_before, context_after
                        ),
                        false,
                    )
                } else {
                    let raw = extract_text_around_line_asymmetric(
                        &xml,
                        line_num as usize,
                        context_before,
                        context_after,
                    );
                    context_raw = Some(raw.clone());
                    let context_text = extract_text_opts(&raw, include_notes);
                    (
                        context_text,
                        format!(
                            "line-context-{}-{}-{}",
                            line_num, context_before, context_after
                        ),
                        false,
                    )
                }
            } else if let Some(part) = cbeta_part_arg(&args) {
                if is_plain {
                    if let Some(sec) = extract_cbeta_juan_plain(&xml, &part, include_notes) {
                        (sec, "plain-cbeta-juan".to_string(), true)
                    } else {
                        ensure_gaiji();
                        let t = extract_cbeta_plain_from_snippet(
                            &xml,
                            gaiji.as_ref().unwrap(),
                            include_notes,
                        );
                        (t, "plain-full".to_string(), false)
                    }
                } else if let Some(sec) = extract_cbeta_juan(&xml, &part) {
                    (sec, "cbeta-juan".to_string(), true)
                } else {
                    (
                        extract_text_opts(&xml, include_notes),
                        "full".to_string(),
                        false,
                    )
                }
            } else if let Some(hq) = args.get("headQuery").and_then(|v| v.as_str()) {
                if is_plain {
                    if let Some((start, end)) = section_by_head_bounds(&xml, None, Some(hq)) {
                        ensure_gaiji();
                        let sec_xml = &xml[start..end];
                        let t = extract_cbeta_plain_from_snippet(
                            sec_xml,
                            gaiji.as_ref().unwrap(),
                            include_notes,
                        );
                        (t, "plain-head-query".to_string(), false)
                    } else {
                        ensure_gaiji();
                        let t = extract_cbeta_plain_from_snippet(
                            &xml,
                            gaiji.as_ref().unwrap(),
                            include_notes,
                        );
                        (t, "plain-full".to_string(), false)
                    }
                } else {
                    (
                        extract_section_by_head(&xml, None, Some(hq), include_notes)
                            .unwrap_or_else(|| extract_text_opts(&xml, include_notes)),
                        "head-query".to_string(),
                        false,
                    )
                }
            } else if let Some(hi) = args.get("headIndex").and_then(|v| v.as_u64()) {
                if is_plain {
                    if let Some((start, end)) =
                        section_by_head_bounds(&xml, Some(hi as usize), None)
                    {
                        ensure_gaiji();
                        let sec_xml = &xml[start..end];
                        let t = extract_cbeta_plain_from_snippet(
                            sec_xml,
                            gaiji.as_ref().unwrap(),
                            include_notes,
                        );
                        (t, "plain-head-index".to_string(), false)
                    } else {
                        ensure_gaiji();
                        let t = extract_cbeta_plain_from_snippet(
                            &xml,
                            gaiji.as_ref().unwrap(),
                            include_notes,
                        );
                        (t, "plain-full".to_string(), false)
                    }
                } else {
                    (
                        extract_section_by_head(&xml, Some(hi as usize), None, include_notes)
                            .unwrap_or_else(|| extract_text_opts(&xml, include_notes)),
                        "head-index".to_string(),
                        false,
                    )
                }
            } else {
                if is_plain {
                    ensure_gaiji();
                    let t = extract_cbeta_plain_from_snippet(
                        &xml,
                        gaiji.as_ref().unwrap(),
                        include_notes,
                    );
                    (t, "plain-full".to_string(), false)
                } else {
                    (
                        extract_text_opts(&xml, include_notes),
                        "full".to_string(),
                        false,
                    )
                }
            };

            if let Some(error) = empty_line_context_error(&text, &extraction_method, false) {
                return line_error_response(id, error);
            }
            // If highlight is provided but lb/lineNumber isn't, focus output around the first match.
            // This avoids "start of text only" when the match is far from the beginning.
            let full_flag = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut focused_meta: Option<serde_json::Value> = None;
            if should_focus_highlight(&args) {
                if let Some(pat) = hl_pat.as_deref() {
                    let before = args
                        .get("contextBefore")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(
                            args.get("contextLines")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(5),
                        ) as usize;
                    let after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(20),
                    ) as usize;
                    let span = if hl_use_re {
                        Regex::new(pat)
                            .ok()
                            .and_then(|re| re.find(&text).map(|m| (m.start(), m.end())))
                    } else {
                        text.find(pat).map(|sb| (sb, sb + pat.len()))
                    };
                    if let Some((sb, _eb)) = span {
                        let line_no = text[..sb].lines().count() + 1;
                        let ctx = buddha_core::extract_text_around_line_asymmetric(
                            &text, line_no, before, after,
                        );
                        if !ctx.trim().is_empty() {
                            focused_meta = Some(json!({
                                "pattern": pat,
                                "patternIsRegex": hl_use_re,
                                "line": line_no,
                                "contextBefore": before,
                                "contextAfter": after
                            }));
                            text = ctx;
                            extraction_method =
                                format!("highlight-context-{}-{}-{}", line_no, before, after);
                        }
                    }
                }
            }

            let mut sliced = if full_flag {
                text.clone()
            } else {
                slice_text(&text, &args)
            };
            // Optional highlight across sliced text
            let mut highlight_count = 0usize;
            let mut highlight_positions: Vec<serde_json::Value> = Vec::new();
            if let Some(hpat) = hl_pat.as_deref().or_else(|| hl_in.as_deref()) {
                let use_re = hl_use_re;
                let hpre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(">>> ");
                let hsuf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(" <<<");
                let original = sliced.clone();
                if use_re {
                    if let Ok(re) = regex::Regex::new(hpat) {
                        for m in re.find_iter(&original) {
                            let sb = m.start();
                            let eb = m.end();
                            let sc = original[..sb].chars().count();
                            let ec = sc + original[sb..eb].chars().count();
                            highlight_positions.push(json!({"startChar": sc, "endChar": ec}));
                        }
                        let mut count = 0usize;
                        let replaced = re.replace_all(&sliced, |caps: &regex::Captures| {
                            count += 1;
                            format!("{}{}{}", hpre, &caps[0], hsuf)
                        });
                        sliced = replaced.into_owned();
                        highlight_count = count;
                    }
                } else if !hpat.is_empty() {
                    let mut i = 0usize;
                    while let Some(pos) = original[i..].find(hpat) {
                        let abs = i + pos;
                        let sc = original[..abs].chars().count();
                        let ec = sc + hpat.chars().count();
                        highlight_positions.push(json!({"startChar": sc, "endChar": ec}));
                        i = abs + hpat.len();
                    }
                    let mut out = String::with_capacity(sliced.len());
                    let mut j = 0usize;
                    while let Some(pos) = sliced[j..].find(hpat) {
                        let abs = j + pos;
                        out.push_str(&sliced[j..abs]);
                        out.push_str(hpre);
                        out.push_str(hpat);
                        out.push_str(hsuf);
                        j = abs + hpat.len();
                        highlight_count += 1;
                    }
                    out.push_str(&sliced[j..]);
                    sliced = out;
                }
            }
            let heads = cbeta_heads_cached(&path, xml);
            let hl = args
                .get("headingsLimit")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            // enforce output cap
            let cap = default_max_chars();
            if sliced.chars().count() > cap {
                sliced = sliced.chars().take(cap).collect();
            }
            let (total_chars, returned_start, returned_end, truncated) =
                fetch_page_bounds(&text, &args, full_flag, cap);
            let mut meta = json!({
                "totalLength": total_chars,
                "returnedStart": returned_start,
                "returnedEnd": returned_end,
                "truncated": truncated,
                "sourcePath": path.to_string_lossy(),
                "format": if is_plain { "plain" } else { "default" },
                "extractionMethod": extraction_method,
                "partMatched": part_matched,
                "headingsTotal": heads.len(),
                "headingsPreview": heads.iter().take(hl).cloned().collect::<Vec<_>>(),
                "matchedId": matched_id,
                "matchedTitle": matched_title,
                "matchedScore": matched_score,
                "focused": focused_meta,
                "highlighted": if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions": if highlight_positions.is_empty() { None::<Vec<serde_json::Value>> } else { Some(highlight_positions) },
            });
            if let Some(title) = buddha_core::cbeta_title_from_header(&path) {
                meta["title"] = json!(title);
            }
            let (fallback_citation, source_url) =
                local_source_link("cbeta", matched_id.as_deref(), &path);
            let range = context_raw.as_deref().and_then(|raw| {
                buddha_core::operations::cbeta_range_for_slice(
                    raw,
                    &text,
                    returned_start,
                    returned_end,
                    |prefix| {
                        if is_plain {
                            extract_cbeta_plain_from_snippet(
                                prefix,
                                &cbeta_gaiji_cached(&path, xml),
                                include_notes,
                            )
                        } else {
                            extract_text_opts(prefix, include_notes)
                        }
                    },
                )
            });
            let mut citation = fallback_citation;
            if let Some((start, end)) = range {
                meta["lbStart"] = json!(start);
                meta["lbEnd"] = json!(end);
                if let Some(file_id) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|id| id.starts_with('T'))
                {
                    let end_arg = if start == end {
                        None
                    } else {
                        Some(end.as_str())
                    };
                    citation = buddha_core::cbeta_citation(file_id, &start, end_arg).or(citation);
                }
            }
            if let Some(c) = citation {
                meta["citation"] = json!(c);
            }
            if let Some(u) = source_url {
                meta["sourceUrl"] = json!(u);
            }
            if let Some(ns) = fetch_next_start_char(&text, &args, full_flag, default_max_chars()) {
                meta["nextStartChar"] = json!(ns);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "tipitaka_title_search" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_tipitaka_index();
            let hits = best_match_tipitaka(idx, q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| {
                    let stem = Path::new(&h.entry.path)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&h.entry.id);
                    format!("{}. {}  {}", i + 1, stem, h.entry.title)
                })
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits
                .iter()
                .map(|h| {
                    let stem = Path::new(&h.entry.path)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&h.entry.id)
                        .to_string();
                    json!({
                        "id": stem,
                        "title": h.entry.title,
                        "path": h.entry.path,
                        "score": h.score,
                        "meta": h.entry.meta
                    })
                })
                .collect();
            let meta = json!({ "count": results.len(), "results": results });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "tipitaka_fetch" => {
            let mut matched_id: Option<String> = None;
            let mut matched_title: Option<String> = None;
            let mut matched_score: Option<f32> = None;
            // 高速化: IDが指定されている場合は直接パス解決を試み、インデックスのロードを回避
            let mut path: PathBuf = if let Some(id) = args.get("id").and_then(|v| v.as_str()) {
                // まず直接パス解決を試みる（インデックス不要、高速）
                if let Some(direct_path) =
                    buddha_core::path_resolver::resolve_tipitaka_path_direct(id)
                {
                    matched_id = Path::new(&direct_path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned());
                    direct_path
                } else {
                    // フォールバック: インデックスから検索
                    let idx = load_or_build_tipitaka_index();
                    if let Some(p) = resolve_tipitaka_by_id(&idx, id) {
                        matched_id = Path::new(&p)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned());
                        if let Some(e) = idx.iter().find(|e| e.path == p.to_string_lossy()) {
                            matched_title = Some(e.title.clone());
                        }
                        p
                    } else {
                        PathBuf::new()
                    }
                }
            } else if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                let idx = load_or_build_tipitaka_index();
                if let Some(hit) = best_match_tipitaka(idx, q, 1).into_iter().next() {
                    matched_title = Some(hit.entry.title.clone());
                    matched_score = Some(hit.score);
                    matched_id = Path::new(&hit.entry.path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned());
                    PathBuf::from(&hit.entry.path)
                } else {
                    PathBuf::new()
                }
            } else {
                PathBuf::new()
            };

            // まだ見つからない場合は、厳密に `<id>.xml` を探す
            if path.as_os_str().is_empty() || !path.exists() {
                let fname = format!(
                    "{}.xml",
                    args.get("id").and_then(|v| v.as_str()).unwrap_or_default()
                );
                if let Some(p) = find_exact_file_by_name(&tipitaka_root(), &fname) {
                    path = p;
                }
            }
            // 見つからない場合は自己修復可能な not-found 応答を返す（空本文で続行しない）。
            if path.as_os_str().is_empty() || !path.exists() {
                let q = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("query").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let idx = load_or_build_tipitaka_index();
                let nearby = buddha_core::path_resolver::tipitaka_nearby_ids(&q);
                let candidates = if nearby.is_empty() {
                    fetch_candidates_from_hits("tipitaka", &best_match_tipitaka(idx, &q, 3), true)
                } else {
                    nearby.into_iter().map(|id| json!({"id":id,"fetch":{"tool":"tipitaka_fetch","args":{"id":id}}})).collect()
                };
                return json!({"jsonrpc":"2.0","id": id, "result": fetch_not_found_response("tipitaka", &q, candidates)});
            }
            // If we matched a TOC file (e.g., s0404m1.mul.toc.xml), try to open the first content part (e.g., s0404m1.mul0.xml)
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.ends_with(".toc.xml") {
                    if let Some(stem) = Path::new(name).file_stem().and_then(|s| s.to_str()) {
                        let base = stem.trim_end_matches(".toc");
                        // Prefer base0.xml, then any base*.xml (non-TOC)
                        let dir: PathBuf = path
                            .parent()
                            .map(|p| p.to_path_buf())
                            .unwrap_or_else(|| tipitaka_root());
                        let mut candidate: Option<PathBuf> = None;
                        let base0 = dir.join(format!("{}0.xml", base));
                        if base0.exists() {
                            candidate = Some(base0);
                        }
                        if candidate.is_none() {
                            // Scan directory for base*.xml excluding *.toc.xml
                            if let Ok(read_dir) = fs::read_dir(&dir) {
                                for entry in read_dir.flatten() {
                                    let p = entry.path();
                                    if p.extension().and_then(|s| s.to_str()) == Some("xml") {
                                        if let Some(stem2) = p.file_stem().and_then(|s| s.to_str())
                                        {
                                            if stem2.starts_with(base) && !stem2.ends_with(".toc") {
                                                candidate = Some(p.clone());
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(c) = candidate {
                            path = c;
                        }
                    }
                }
            }
            // 読み取り時にエンコーディング問題で空になるのを避けるため、バイト読み + UTF-8(代替) に変更
            let mut cur_path = path.clone();
            let mut xml = fs::read(&cur_path)
                .map(|b| decode_xml_bytes(&b))
                .unwrap_or_default();
            if let Some(error) = line_context_error(&xml, &args, false) {
                return line_error_response(id, error);
            }
            let (mut text, mut extraction_method) =
                if let Some(line_num) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                    // 新しいパラメータを優先、fallbackで古いパラメータを使用
                    let context_before = args
                        .get("contextBefore")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(
                            args.get("contextLines")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(2),
                        ) as usize;
                    let context_after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(5),
                    ) as usize;
                    let context_text = buddha_core::extract_xml_around_line_asymmetric(
                        &xml,
                        line_num as usize,
                        context_before,
                        context_after,
                    );
                    (
                        context_text,
                        format!(
                            "line-context-{}-{}-{}",
                            line_num, context_before, context_after
                        ),
                    )
                } else if let Some(hq) = args.get("headQuery").and_then(|v| v.as_str()) {
                    (
                        extract_section_by_head(&xml, None, Some(hq), false)
                            .unwrap_or_else(|| extract_text(&xml)),
                        "head-query".to_string(),
                    )
                } else if let Some(hi) = args.get("headIndex").and_then(|v| v.as_u64()) {
                    (
                        extract_section_by_head(&xml, Some(hi as usize), None, false)
                            .unwrap_or_else(|| extract_text(&xml)),
                        "head-index".to_string(),
                    )
                } else {
                    (extract_text(&xml), "full".to_string())
                };
            if let Some(error) = empty_line_context_error(&text, &extraction_method, false) {
                return line_error_response(id, error);
            }
            // フォールバックA：抽出が空で、同ベースの連番ファイルがある場合は最小番号を開く
            if text.trim().is_empty() {
                if let Some(stem) = cur_path.file_stem().and_then(|s| s.to_str()) {
                    let ends_with_digit = stem
                        .chars()
                        .last()
                        .map(|c| c.is_ascii_digit())
                        .unwrap_or(false);
                    if !ends_with_digit {
                        if let Some(candidate) = find_tipitaka_content_for_base(stem) {
                            if candidate != cur_path {
                                cur_path = candidate.clone();
                                xml = fs::read(&candidate)
                                    .map(|b| decode_xml_bytes(&b))
                                    .unwrap_or_default();
                                let (t2, m2) = if let Some(hq) =
                                    args.get("headQuery").and_then(|v| v.as_str())
                                {
                                    (
                                        extract_section_by_head(&xml, None, Some(hq), false)
                                            .unwrap_or_else(|| extract_text(&xml)),
                                        "head-query+base-fallback".to_string(),
                                    )
                                } else if let Some(hi) =
                                    args.get("headIndex").and_then(|v| v.as_u64())
                                {
                                    (
                                        extract_section_by_head(
                                            &xml,
                                            Some(hi as usize),
                                            None,
                                            false,
                                        )
                                        .unwrap_or_else(|| extract_text(&xml)),
                                        "head-index+base-fallback".to_string(),
                                    )
                                } else {
                                    (extract_text(&xml), "full+base-fallback".to_string())
                                };
                                text = t2;
                                extraction_method = m2;
                            }
                        }
                    }
                }
            }
            // フォールバックB：それでも空ならタグ除去の素朴処理
            if text.trim().is_empty() && !xml.trim().is_empty() {
                if let Ok(re) = regex::Regex::new(r"<[^>]+>") {
                    let t = re.replace_all(&xml, " ");
                    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !t.trim().is_empty() {
                        text = t;
                        extraction_method = "plain-strip-tags".to_string();
                    }
                }
            }
            let mut sliced = slice_text(&text, &args);
            // enforce output cap
            let cap = default_max_chars();
            if sliced.chars().count() > cap {
                sliced = sliced.chars().take(cap).collect();
            }
            // Optional highlight for Tipitaka
            let hl_in = args.get("highlight").and_then(|v| v.as_str());
            let mut hl_regex = args
                .get("highlightRegex")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let hpre = args
                .get("highlightPrefix")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::var("BUDDHA_HL_PREFIX").ok())
                .or_else(|| std::env::var("DAIZO_HL_PREFIX").ok())
                .unwrap_or_else(|| ">>> ".to_string());
            let hsuf = args
                .get("highlightSuffix")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::var("BUDDHA_HL_SUFFIX").ok())
                .or_else(|| std::env::var("DAIZO_HL_SUFFIX").ok())
                .unwrap_or_else(|| " <<<".to_string());
            let mut highlight_positions: Vec<serde_json::Value> = Vec::new();
            let mut highlight_count = 0usize;
            if let Some(hpat0) = hl_in {
                let looks_like_regex = hpat0.chars().any(|c| ".+*?[](){}|\\".contains(c));
                let hpat =
                    if hpat0.chars().any(|c| c.is_whitespace()) && !looks_like_regex && !hl_regex {
                        hl_regex = true;
                        to_whitespace_fuzzy_literal(hpat0)
                    } else {
                        hpat0.to_string()
                    };
                if hl_regex {
                    if let Ok(re) = Regex::new(&hpat) {
                        for m in re.find_iter(&sliced) {
                            let sb = m.start();
                            let eb = m.end();
                            let sc = sliced[..sb].chars().count();
                            let ec = sc + sliced[sb..eb].chars().count();
                            highlight_positions.push(json!({"startChar": sc, "endChar": ec}));
                        }
                        let mut count = 0usize;
                        let replaced = re.replace_all(&sliced, |caps: &regex::Captures| {
                            count += 1;
                            format!("{}{}{}", hpre, &caps[0], hsuf)
                        });
                        sliced = replaced.into_owned();
                        highlight_count = count;
                    }
                } else if !hpat.is_empty() {
                    let mut i = 0usize;
                    while let Some(pos) = sliced[i..].find(&hpat) {
                        let abs = i + pos;
                        let sc = sliced[..abs].chars().count();
                        let ec = sc + hpat.chars().count();
                        highlight_positions.push(json!({"startChar": sc, "endChar": ec}));
                        i = abs + hpat.len();
                    }
                    let mut out = String::with_capacity(sliced.len());
                    let mut j = 0usize;
                    while let Some(pos) = sliced[j..].find(&hpat) {
                        let abs = j + pos;
                        out.push_str(&sliced[j..abs]);
                        out.push_str(&hpre);
                        out.push_str(&hpat);
                        out.push_str(&hsuf);
                        j = abs + hpat.len();
                        highlight_count += 1;
                    }
                    out.push_str(&sliced[j..]);
                    sliced = out;
                }
            }
            let heads = list_heads_generic(&xml);
            let hl = args
                .get("headingsLimit")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let (total_chars, returned_start, returned_end, truncated) =
                fetch_page_bounds(&text, &args, false, cap);
            let mut meta = json!({
                "totalLength": total_chars,
                "returnedStart": returned_start,
                "returnedEnd": returned_end,
                "truncated": truncated,
                "sourcePath": cur_path.to_string_lossy(),
                "extractionMethod": extraction_method,
                "headingsTotal": heads.len(),
                "headingsPreview": heads.into_iter().take(hl).collect::<Vec<_>>(),
                "matchedId": matched_id,
                "matchedTitle": matched_title,
                "matchedScore": matched_score,
                "biblio": tipitaka_biblio(&xml),
                "highlighted": if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions": if highlight_positions.is_empty() { None::<Vec<serde_json::Value>> } else { Some(highlight_positions) },
            });
            let (citation, source_url) =
                local_source_link("tipitaka", matched_id.as_deref(), &cur_path);
            if let Some(c) = citation {
                meta["citation"] = json!(c);
            }
            if let Some(u) = source_url {
                meta["sourceUrl"] = json!(u);
            }
            if let Some(ns) = fetch_next_start_char(&text, &args, false, default_max_chars()) {
                meta["nextStartChar"] = json!(ns);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "sat_search" => {
            let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let rows = args.get("rows").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
            let offs = args.get("offs").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(true);
            let titles_only = args
                .get("titlesOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let fields_requested = args
                .get("fields")
                .and_then(|v| v.as_str())
                .unwrap_or("id,fascnm,startid,endid");
            // sat_search formatting and suggestions rely on title + useid.
            let fields_used = sat_wrap7_ensure_fields(
                fields_requested,
                &["id", "fascnm", "fascnum", "startid", "endid", "body"],
            );
            let fq_raw: Vec<String> = args
                .get("fq")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let fq = buddha_core::normalize_sat_fq_list(
                &fq_raw,
                args.get("vol").and_then(|v| v.as_str()),
                args.get("work").and_then(|v| v.as_str()),
            );
            let qt = q.trim();
            let q_param = if exact && !qt.is_empty() {
                if qt.starts_with('\"') && qt.ends_with('\"') && qt.len() >= 2 {
                    qt.to_string()
                } else {
                    format!("\"{}\"", qt)
                }
            } else {
                qt.to_string()
            };
            if let Some(jsonv) = sat_wrap7_search_json(&q_param, rows, offs, &fields_used, &fq) {
                let docs_raw = jsonv
                    .get("response")
                    .and_then(|r| r.get("docs"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let count = jsonv
                    .get("response")
                    .and_then(|r| r.get("numFound"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let mut docs_enriched: Vec<serde_json::Value> = Vec::new();
                for d in docs_raw.iter() {
                    if let Some(obj) = d.as_object() {
                        let mut o = obj.clone();
                        let useid = o
                            .get("startid")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if let Some(tn) = sat_tnumber_from_startid(&useid) {
                            o.entry("tNumber".to_string())
                                .or_insert_with(|| serde_json::Value::String(tn));
                        }
                        docs_enriched.push(serde_json::Value::Object(o));
                    } else {
                        docs_enriched.push(d.clone());
                    }
                }

                let hint_top = hint_top(5);
                let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
                for d in docs_enriched.iter().take(hint_top) {
                    let useid = d
                        .get("startid")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    if !useid.is_empty() {
                        fetch_suggestions.push(json!({
                            "tool": "sat_detail",
                            "args": { "useid": useid }
                        }));
                    }
                }

                let meta_base = json!({
                    "count": count,
                    "results": docs_enriched,
                    "fetchSuggestions": fetch_suggestions,
                    "titlesOnly": titles_only,
                    "q": qt,
                    "qSent": q_param,
                    "exact": exact,
                    "flRequested": fields_requested,
                    "flUsed": fields_used,
                    "fq": fq
                });
                let auto = args
                    .get("autoFetch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if auto {
                    let docs = jsonv
                        .get("response")
                        .and_then(|r| r.get("docs"))
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    if docs.is_empty() {
                        let summary = "0 results".to_string();
                        return json!({ "jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta_base }});
                    }
                    let mut best_i = 0usize;
                    let mut best_sc = -1f32;
                    for (i, d) in docs.iter().enumerate() {
                        let title = d.get("fascnm").and_then(|v| v.as_str()).unwrap_or("");
                        let sc = title_score(title, q);
                        if sc > best_sc {
                            best_sc = sc;
                            best_i = i;
                        }
                    }
                    let chosen = &docs[best_i];
                    let useid = chosen.get("startid").and_then(|v| v.as_str()).unwrap_or("");
                    let url = sat_detail_build_url(useid);
                    let t = sat_fetch(&url);
                    let start =
                        args.get("startChar").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let maxc = args
                        .get("maxChars")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(8000) as usize;
                    let (sliced, total_chars, returned_start, returned_end) =
                        slice_text_bounds(&t, start, maxc);
                    let mut meta = meta_base;
                    meta["chosen"] = chosen.clone();
                    meta["titleScore"] = json!(best_sc);
                    meta["sourceUrl"] = json!(url);
                    meta["returnedStart"] = json!(returned_start as u64);
                    meta["returnedEnd"] = json!(returned_end as u64);
                    meta["totalLength"] = json!(total_chars as u64);
                    meta["truncated"] = json!(returned_end < total_chars);
                    meta["extractionMethod"] = json!("sat-detail-extract");
                    return json!({ "jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced }], "_meta": meta }});
                } else {
                    let docs = meta_base["results"].as_array().cloned().unwrap_or_default();
                    let summary = buddha_core::operations::online_search_text(
                        "sat",
                        &docs,
                        count as usize,
                        offs,
                        0,
                    );
                    return json!({ "jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta_base }});
                }
            } else {
                let Some(hits) = sat_search_results(q, rows, offs, exact, titles_only) else {
                    // An outage must not look like a zero-hit search.
                    return json!({"jsonrpc":"2.0","id": id, "result": {
                        "content": [{"type":"text","text": "SAT unreachable: network error or timeout contacting 21dzk.l.u-tokyo.ac.jp; this is not a zero-hit result"}],
                        "isError": true,
                        "_meta": {"source": "sat", "error": {"category":"transient","code":"upstream_unavailable","field":null,"retryable":true}}
                    }});
                };
                let meta =
                    json!({ "count": hits.len(), "results": hits, "titlesOnly": titles_only });
                let docs = meta["results"].as_array().cloned().unwrap_or_default();
                let summary =
                    buddha_core::operations::online_search_text("sat", &docs, docs.len(), offs, 0);
                return json!({ "jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
            }
        }
        "sat_fetch" => {
            // Prefer building URL from useid (startid). Fallback to direct url.
            let url = if let Some(uid) = args.get("useid").and_then(|v| v.as_str()) {
                sat_detail_build_url(uid)
            } else {
                args.get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let start = args.get("startChar").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let maxc = args
                .get("maxChars")
                .and_then(|v| v.as_u64())
                .unwrap_or(8000) as usize;
            let t = sat_fetch(&url);
            let (sliced, total_chars, returned_start, returned_end) =
                slice_text_bounds(&t, start, maxc);
            let meta = json!({
                "totalLength": total_chars as u64,
                "returnedStart": returned_start as u64,
                "returnedEnd": returned_end as u64,
                "truncated": returned_end < total_chars,
                "sourceUrl": url,
                "extractionMethod": "sat-detail-extract"
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "sat_detail" => {
            let useid = args.get("useid").and_then(|v| v.as_str()).unwrap_or("");
            // Fixed params per observation: mode=detail, ob=1, mode2=2. useid is the key.
            let url = format!("https://21dzk.l.u-tokyo.ac.jp/SAT2018/satdb2018pre.php?mode=detail&ob=1&mode2=2&useid={}", urlencoding::encode(useid));
            let start = args.get("startChar").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let maxc = args
                .get("maxChars")
                .and_then(|v| v.as_u64())
                .unwrap_or(8000) as usize;
            let t = sat_fetch(&url);
            let (sliced, total_chars, returned_start, returned_end) =
                slice_text_bounds(&t, start, maxc);
            let meta = json!({
                "totalLength": total_chars as u64,
                "returnedStart": returned_start as u64,
                "returnedEnd": returned_end as u64,
                "truncated": returned_end < total_chars,
                "sourceUrl": url,
                "extractionMethod": "sat-detail-extract"
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "tibetan_search" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if q.is_empty() {
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "query is empty"}], "_meta": {"query": q, "count": 0, "results": []} }});
            }
            let sources: Vec<String> = args
                .get("sources")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| vec!["adarshah".to_string(), "buda".to_string()]);
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(true);
            let max_snippet_chars = args
                .get("maxSnippetChars")
                .and_then(|v| v.as_u64())
                .unwrap_or(240) as usize;
            let wildcard = args
                .get("wildcard")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let mut variants: Vec<String> = vec![q.clone()];
            if let Some(u) = ewts_to_unicode_best_effort(&q) {
                if !variants.iter().any(|x| x == &u) {
                    variants.push(u);
                }
            }

            let mut results: Vec<serde_json::Value> = Vec::new();
            let warnings: Vec<String> = Vec::new();

            for src in sources.iter() {
                match src.as_str() {
                    "adarshah" => {
                        for vq in variants.iter() {
                            let mut r =
                                adarshah_search_fulltext(vq, wildcard, limit, max_snippet_chars);
                            results.append(&mut r);
                        }
                    }
                    "buda" => {
                        for vq in variants.iter() {
                            let mut r = buda_search_fulltext(vq, exact, limit, max_snippet_chars);
                            results.append(&mut r);
                        }
                    }
                    _ => {}
                }
            }

            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut uniq: Vec<serde_json::Value> = Vec::new();
            for r in results.into_iter() {
                let key = r
                    .get("url")
                    .and_then(|u| u.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| serde_json::to_string(&r).unwrap_or_default());
                if seen.insert(key) {
                    uniq.push(r);
                }
                if uniq.len() >= limit {
                    break;
                }
            }

            let mut summary = format!("Tibetan search for '{}'\n", q);
            if uniq.is_empty() {
                summary.push_str("0 results\n");
            } else {
                for (i, r) in uniq.iter().enumerate() {
                    let src = r.get("source").and_then(|v| v.as_str()).unwrap_or("");
                    let title = r.get("title").and_then(|v| v.as_str()).unwrap_or("");
                    let snip = r.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
                    let url = r.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    if !title.is_empty() {
                        summary.push_str(&format!("{}. [{}] {}  {}\n", i + 1, src, title, url));
                    } else {
                        summary.push_str(&format!("{}. [{}] {}\n", i + 1, src, url));
                    }
                    if !snip.is_empty() {
                        summary.push_str(&format!("   {}\n", snip.replace('\n', " ")));
                    }
                }
            }

            let meta = json!({
                "query": q,
                "variants": variants,
                "sources": sources,
                "exact": exact,
                "maxSnippetChars": max_snippet_chars,
                "warnings": if warnings.is_empty() { None::<Vec<String>> } else { Some(warnings) },
                "count": uniq.len(),
                "results": uniq
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "sat_pipeline" => {
            let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let exact = args.get("exact").and_then(|v| v.as_bool()).unwrap_or(true);
            let rows = args.get("rows").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let offs = args.get("offs").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let fields_requested = args
                .get("fields")
                .and_then(|v| v.as_str())
                .unwrap_or("id,fascnm,startid,endid,body");
            // sat_pipeline selection relies on `body` and fetching relies on `startid`.
            // Ensure required fields are present even if the user customizes `fields`.
            let fields_used = sat_wrap7_ensure_fields(
                fields_requested,
                &["id", "fascnm", "startid", "endid", "body"],
            );
            let fq_raw: Vec<String> = args
                .get("fq")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let fq = buddha_core::normalize_sat_fq_list(
                &fq_raw,
                args.get("vol").and_then(|v| v.as_str()),
                args.get("work").and_then(|v| v.as_str()),
            );
            let start_char_opt = args
                .get("startChar")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let start_char_provided = start_char_opt.is_some();
            let start_requested = start_char_opt.unwrap_or(0);
            let maxc = args
                .get("maxChars")
                .and_then(|v| v.as_u64())
                .unwrap_or(8000) as usize;
            let qt = q.trim();
            let q_param = if exact && !qt.is_empty() {
                if qt.starts_with('"') && qt.ends_with('"') && qt.len() >= 2 {
                    qt.to_string()
                } else {
                    format!("\"{}\"", qt)
                }
            } else {
                qt.to_string()
            };
            if let Some(jsonv) = sat_wrap7_search_json(&q_param, rows, offs, &fields_used, &fq) {
                let docs = jsonv
                    .get("response")
                    .and_then(|r| r.get("docs"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if docs.is_empty() {
                    return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "no results"}], "_meta": {"count": 0} }});
                }
                let (best_i, chosen_by, best_sc) = sat_pick_best_doc(&docs, qt);
                let chosen = &docs[best_i];
                let useid = chosen.get("startid").and_then(|v| v.as_str()).unwrap_or("");
                let url = sat_detail_build_url(useid);
                let t = sat_fetch(&url);
                let q_focus = qt
                    .trim()
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(qt)
                    .trim();
                let mut focus = json!({"enabled": false});
                let start_eff = if start_char_provided || q_focus.is_empty() {
                    start_requested
                } else {
                    let pat = ws_cjk_variant_fuzzy_regex_literal(q_focus);
                    let pos = find_highlight_positions(&t, &pat, true).into_iter().next();
                    if let Some(p0) = pos {
                        let s = p0.start_char.saturating_sub(50);
                        focus = json!({
                            "enabled": true,
                            "query": q_focus,
                            "pattern": pat,
                            "matchStartChar": p0.start_char as u64,
                            "matchEndChar": p0.end_char as u64,
                            "startChar": s as u64
                        });
                        s
                    } else {
                        start_requested
                    }
                };
                let (sliced, total_chars, returned_start, returned_end) =
                    slice_text_bounds(&t, start_eff, maxc);
                let count = jsonv
                    .get("response")
                    .and_then(|r| r.get("numFound"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let meta = json!({
                    "totalLength": total_chars as u64,
                    "returnedStart": returned_start as u64,
                    "returnedEnd": returned_end as u64,
                    "truncated": returned_end < total_chars,
                    "sourceUrl": url,
                    "extractionMethod": "sat-detail-extract",
                    "search": {"q": qt, "qSent": q_param, "exact": exact, "rows": rows, "offs": offs, "flRequested": fields_requested, "flUsed": fields_used, "fq": fq, "count": count},
                    "chosen": chosen,
                    "chosenBy": chosen_by,
                    "titleScore": best_sc,
                    "focus": focus,
                    "startCharRequested": start_requested as u64
                });
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
            } else {
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "no results"}], "_meta": {"count": 0} }});
            }
        }
        "jozen_search" => {
            let q_raw0 = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = q_raw0.trim().to_string();
            let page = args.get("page").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
            let page = page.max(1);
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_results = std::cmp::min(max_results, 50);
            let max_snippet_chars = args
                .get("maxSnippetChars")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(default_snippet_len());

            if q.is_empty() {
                let meta = json!({
                    "source": "jozen",
                    "query": q,
                    "page": page,
                    "pageSize": 50,
                    "totalCount": 0,
                    "totalPages": 0,
                    "results": [],
                    "fetchSuggestions": []
                });
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "0 results"}], "_meta": meta }});
            }

            let Some(html) = jozen_search_html(&q, page) else {
                let meta = json!({
                    "source": "jozen",
                    "query": q,
                    "page": page,
                    "results": [],
                    "error": "fetch failed"
                });
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "0 results"}], "_meta": meta }});
            };

            let parsed = jozen_parse_search_html(&html, &q, max_results, max_snippet_chars);
            let hint_top = hint_top(3);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            for r in parsed.results.iter().take(hint_top) {
                if !r.lineno.is_empty() {
                    fetch_suggestions.push(json!({
                        "tool": "jozen_fetch",
                        "args": {"lineno": r.lineno.clone()}
                    }));
                }
            }

            let total = parsed.total_count.unwrap_or(parsed.results.len());
            let docs = serde_json::to_value(&parsed.results).unwrap_or_default();
            let summary = buddha_core::operations::online_search_text(
                "jozen",
                docs.as_array().unwrap(),
                total,
                0,
                page,
            );
            let meta = json!({
                "source": "jozen",
                "query": q,
                "page": page,
                "pageSize": parsed.page_size.unwrap_or(50),
                "displayedCount": parsed.displayed_count,
                "totalCount": parsed.total_count.unwrap_or(0),
                "totalPages": parsed.total_pages.unwrap_or(0),
                "results": parsed.results,
                "fetchSuggestions": fetch_suggestions
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "jozen_fetch" => {
            let lineno0 = args.get("lineno").and_then(|v| v.as_str()).unwrap_or("");
            let lineno = lineno0.trim().to_string();
            if lineno.is_empty() {
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": "lineno is empty"}], "_meta": {"source":"jozen"} }});
            }
            let start = args.get("startChar").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let maxc = args
                .get("maxChars")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(default_max_chars());

            let source_url = jozen_detail_url(&lineno);
            let Some(html) = jozen_detail_html(&lineno) else {
                let meta = json!({
                    "source": "jozen",
                    "lineno": lineno,
                    "sourceUrl": source_url,
                    "error": "fetch failed"
                });
                return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": ""}], "_meta": meta }});
            };
            let detail = jozen_extract_detail(&html, &source_url);
            let (sliced, total_chars, returned_start, returned_end) =
                slice_text_bounds(&detail.content, start, maxc);
            let meta = json!({
                "source": "jozen",
                "sourceUrl": detail.source_url,
                "workHeader": detail.work_header,
                "textno": detail.textno,
                "pagePrev": detail.page_prev,
                "pageNext": detail.page_next,
                "lineCount": detail.line_ids.len(),
                "lineIds": detail.line_ids,
                "totalLength": total_chars as u64,
                "returnedStart": returned_start as u64,
                "returnedEnd": returned_end as u64,
                "truncated": returned_end < total_chars,
                "extractionMethod": "jozen-detail-extract"
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "cbeta_search" => {
            let q_raw0 = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q_raw = q_raw0.trim();
            let looks_like_regex = q_raw.chars().any(|c| ".+*?[](){}|\\".contains(c));
            let (q, q_display, hl_pat, hl_regex) = if looks_like_regex {
                (
                    q_raw.to_string(),
                    q_raw.to_string(),
                    q_raw.to_string(),
                    true,
                )
            } else {
                // fetch compiles a literal highlight itself (plain_highlight_pattern), so the
                // next action carries the short query instead of the expanded regex.
                let qv = ws_cjk_variant_fuzzy_regex_literal(q_raw);
                (qv, q_raw.to_string(), q_raw.to_string(), false)
            };
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;

            let order = args
                .get("sort")
                .and_then(|v| v.as_str())
                .and_then(|v| v.parse::<GrepOrder>().ok())
                .unwrap_or(GrepOrder::Canon);

            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) = cbeta_grep_ordered_page(
                &cbeta_root(),
                &cbeta_match_pattern(q_raw, &q),
                offset,
                max_results,
                max_matches_per_file,
                order,
            );

            let mut summary = format!(
                "Found {} of {} files with matches for '{}':\n\n",
                results.len(),
                total_matched,
                q_display
            );
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                summary.push_str(&format!(
                    "   {} matches, {}\n",
                    result.total_matches,
                    result
                        .fetch_hints
                        .total_content_size
                        .as_deref()
                        .unwrap_or("unknown size")
                ));

                for (j, m) in result.matches.iter().enumerate().take(2) {
                    let location = m
                        .lb
                        .clone()
                        .or_else(|| cbeta_extract_lb_from_line_near(&m.context, Some(&m.highlight)))
                        .map(|lb| format!("lb {}", lb))
                        .or_else(|| m.line_number.map(|line| format!("line {}", line)))
                        .unwrap_or_else(|| "location unknown".to_string());
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        location,
                        search_snippet(&m.context)
                            .chars()
                            .take(100)
                            .collect::<String>()
                    ));
                }
                if result.matches.len() > 2 {
                    summary.push_str(&format!(
                        "   ... and {} more matches\n",
                        result.matches.len() - 2
                    ));
                }

                if !result.fetch_hints.recommended_parts.is_empty() {
                    summary.push_str(&format!(
                        "   Recommended parts: {}\n",
                        result.fetch_hints.recommended_parts.join(", ")
                    ));
                }
                summary.push('\n');
            }

            // Lightweight next-call hints for AI clients (low token cost)
            let hint_top = hint_top(3);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            for r in results.iter().take(hint_top) {
                if let Some(m) = r.matches.first() {
                    let anchor = if m.highlight.trim().is_empty() {
                        None
                    } else {
                        Some(m.highlight.as_str())
                    };
                    if let Some(lb) =
                        m.lb.clone()
                            .or_else(|| cbeta_extract_lb_from_line_near(&m.context, anchor))
                    {
                        fetch_suggestions.push(json!({
                            "tool": "cbeta_fetch",
                            "args": {"id": r.file_id, "lb": lb, "contextBefore": 2, "contextAfter": 5, "highlight": hl_pat, "highlightRegex": hl_regex, "format": "plain"},
                            "mode": "low-cost"
                        }));
                    } else if let Some(ln) = m.line_number {
                        fetch_suggestions.push(json!({
                            "tool": "cbeta_fetch",
                            "args": {"id": r.file_id, "lineNumber": ln, "contextBefore": 2, "contextAfter": 5, "highlight": hl_pat, "highlightRegex": hl_regex, "format": "plain"},
                            "mode": "low-cost"
                        }));
                    }
                }
            }

            // Enrich structured results with CBETA lb (more stable than XML line numbers).
            // Keep the original `results` structs for summary rendering; only mutate JSON for `_meta`.
            let mut results_meta = serde_json::to_value(&results).unwrap_or(json!([]));
            if let Some(arr) = results_meta.as_array_mut() {
                for r in arr.iter_mut() {
                    if let Some(ms) = r.get_mut("matches").and_then(|v| v.as_array_mut()) {
                        for m in ms.iter_mut() {
                            if m.get("lb").is_some() {
                                continue;
                            }
                            let ctx = m.get("context").and_then(|v| v.as_str()).unwrap_or("");
                            if let Some(lb) = cbeta_extract_lb_from_line(ctx) {
                                m["lb"] = json!(lb);
                            }
                        }
                    }
                }
            }
            let mut meta = json!({
                "queryRaw": q_display,
                "searchPattern": q,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results_meta,
                "hint": "Use cbeta_fetch (id + lineNumber) for low-cost context; cbeta_pipeline with autoFetch=false to summarize",
                "fetchSuggestions": fetch_suggestions,
                "truncatedByMaxResults": offset.saturating_add(results.len()) < total_matched
            });
            // Optional pipeline hint (kept minimal)
            meta["pipelineHint"] = json!({
                "tool": "cbeta_pipeline",
                "args": {"query": q_display, "autoFetch": false, "maxResults": 5, "maxMatchesPerFile": 1, "includeHighlightSnippet": false, "includeMatchLine": true }
            });

            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "cbeta_pipeline" => {
            let q_raw0 = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q_raw = q_raw0.trim();
            let looks_like_regex_q = q_raw.chars().any(|c| ".+*?[](){}|\\".contains(c));
            let q = if looks_like_regex_q {
                q_raw.to_string()
            } else {
                ws_cjk_variant_fuzzy_regex_literal(q_raw)
            };
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let context_before = args
                .get("contextBefore")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as usize;
            let context_after = args
                .get("contextAfter")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let mut auto_fetch = args
                .get("autoFetch")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let force_no_auto = std::env::var("BUDDHA_FORCE_NO_AUTO")
                .or_else(|_| std::env::var("DAIZO_FORCE_NO_AUTO"))
                .ok()
                .as_deref()
                == Some("1");
            let auto_fetch_files = args
                .get("autoFetchFiles")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize)
                .unwrap_or_else(|| if auto_fetch { default_auto_files() } else { 0 });
            let auto_fetch_matches = args
                .get("autoFetchMatches")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize);
            let include_match_line = args
                .get("includeMatchLine")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let include_highlight_snippet = args
                .get("includeHighlightSnippet")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let min_snippet_len = args
                .get("minSnippetLen")
                .and_then(|v| v.as_u64())
                .map(|x| x as usize)
                .unwrap_or(default_snippet_len());
            // highlight/snippet markers with env fallbacks
            let hl_in = args.get("highlight").and_then(|v| v.as_str());
            let mut hl_regex = args
                .get("highlightRegex")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let hl_pat: Option<String> = hl_in.map(|p| {
                let looks_like_regex_hl = p.chars().any(|c| ".+*?[](){}|\\".contains(c));
                if !hl_regex && !looks_like_regex_hl {
                    // Expand variants + whitespace and escape as regex by default for CBETA.
                    hl_regex = true;
                    plain_highlight_pattern(p)
                } else {
                    p.to_string()
                }
            });
            let hl_pre = args
                .get("highlightPrefix")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::var("BUDDHA_HL_PREFIX").ok())
                .or_else(|| std::env::var("DAIZO_HL_PREFIX").ok())
                .unwrap_or_else(|| ">>> ".to_string());
            let hl_suf = args
                .get("highlightSuffix")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::var("BUDDHA_HL_SUFFIX").ok())
                .or_else(|| std::env::var("DAIZO_HL_SUFFIX").ok())
                .unwrap_or_else(|| " <<<".to_string());
            let snip_pre = args
                .get("snippetPrefix")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::var("BUDDHA_SNIPPET_PREFIX").ok())
                .or_else(|| std::env::var("DAIZO_SNIPPET_PREFIX").ok())
                .unwrap_or_else(|| ">>> ".to_string());
            let snip_suf = args
                .get("snippetSuffix")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| std::env::var("BUDDHA_SNIPPET_SUFFIX").ok())
                .or_else(|| std::env::var("DAIZO_SNIPPET_SUFFIX").ok())
                .unwrap_or_else(String::new);
            let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            let include_notes = args
                .get("includeNotes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) = cbeta_grep_ordered_page(
                &cbeta_root(),
                &cbeta_match_pattern(q_raw, &q),
                offset,
                max_results,
                max_matches_per_file,
                GrepOrder::Canon,
            );

            // Build summary and suggestions
            let mut summary = format!(
                "Found {} files with matches for '{}':\n\n",
                results.len(),
                q_raw
            );
            let mut suggestions: Vec<serde_json::Value> = Vec::new();
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                summary.push_str(&format!("   {} matches\n", result.total_matches));
                for (j, m) in result.matches.iter().enumerate().take(2) {
                    let location = m
                        .lb
                        .clone()
                        .or_else(|| cbeta_extract_lb_from_line_near(&m.context, Some(&m.highlight)))
                        .map(|lb| format!("lb {}", lb))
                        .or_else(|| m.line_number.map(|line| format!("line {}", line)))
                        .unwrap_or_else(|| "location unknown".to_string());
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        location,
                        search_snippet(&m.context)
                            .chars()
                            .take(100)
                            .collect::<String>()
                    ));
                }
                if let Some(m) = result.matches.first() {
                    let anchor = if m.highlight.trim().is_empty() {
                        None
                    } else {
                        Some(m.highlight.as_str())
                    };
                    if let Some(lb) =
                        m.lb.clone()
                            .or_else(|| cbeta_extract_lb_from_line_near(&m.context, anchor))
                    {
                        let sug_hl = hl_pat.clone().unwrap_or_else(|| q.to_string());
                        let sug_hl_regex = if hl_pat.is_some() { hl_regex } else { true };
                        suggestions.push(json!({
                            "tool": "cbeta_fetch",
                            "args": {"id": result.file_id, "lb": lb, "contextBefore": context_before, "contextAfter": context_after, "highlight": sug_hl, "highlightRegex": sug_hl_regex}
                        }));
                    } else if let Some(ln) = m.line_number {
                        let sug_hl = hl_pat.clone().unwrap_or_else(|| q.to_string());
                        let sug_hl_regex = if hl_pat.is_some() {
                            hl_regex
                        } else {
                            q.chars().any(|c| ".+*?[](){}|\\".contains(c))
                                || q.chars().any(|c| c.is_whitespace())
                        };
                        suggestions.push(json!({
                            "tool": "cbeta_fetch",
                            "args": {"id": result.file_id, "lineNumber": ln, "contextBefore": context_before, "contextAfter": context_after, "highlight": sug_hl, "highlightRegex": sug_hl_regex}
                        }));
                    }
                }
                summary.push('\n');
            }

            let mut content_items: Vec<serde_json::Value> =
                vec![json!({"type":"text","text": summary})];
            let mut meta = json!({
                "searchPattern": q,
                "queryRaw": q_raw,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results,
                "fetchSuggestions": suggestions
            });
            if force_no_auto && auto_fetch {
                auto_fetch = false;
                meta["autoFetchOverridden"] = json!(true);
            }

            if auto_fetch && auto_fetch_files > 0 {
                let take_files = std::cmp::min(auto_fetch_files, results.len());
                let mut fetched: Vec<serde_json::Value> = Vec::new();
                for r in results.iter().take(take_files) {
                    let xml = fs::read_to_string(&r.file_path).unwrap_or_default();
                    if full {
                        let text = if include_notes {
                            extract_text_opts(&xml, true)
                        } else {
                            extract_text(&xml)
                        };
                        let cap = default_max_chars();
                        let sliced: String = text.chars().take(cap).collect();
                        content_items.push(json!({"type":"text","text": sliced}));
                        fetched.push(json!({"id": r.file_id, "full": true, "returnedChars": sliced.chars().count()}));
                    } else {
                        let mut combined = String::new();
                        let mut count = 0usize;
                        let mut highlight_counts: Vec<usize> = Vec::new();
                        let mut file_highlights: Vec<Vec<serde_json::Value>> = Vec::new();
                        let mut per_file_limit = auto_fetch_matches.unwrap_or(max_matches_per_file);
                        if include_highlight_snippet {
                            per_file_limit = per_file_limit.min(default_auto_matches());
                        }
                        for m in r.matches.iter().take(per_file_limit) {
                            if let Some(ln) = m.line_number {
                                let mut ctx = buddha_core::extract_xml_around_line_asymmetric(
                                    &xml,
                                    ln,
                                    context_before,
                                    context_after,
                                );
                                if !include_match_line {
                                    // best-effort: remove central line (position = context_before)
                                    let mut lines: Vec<&str> = ctx.lines().collect();
                                    if context_before < lines.len() {
                                        lines.remove(context_before);
                                    }
                                    ctx = lines.join("\n");
                                }
                                if !ctx.trim().is_empty() {
                                    if !combined.is_empty() {
                                        combined.push_str("\n\n---\n\n");
                                    }
                                    // Prefer compact snippet; avoid dumping full context unless explicitly requested
                                    if include_highlight_snippet
                                        && !m.highlight.trim().is_empty()
                                        && m.highlight.trim().chars().count() >= min_snippet_len
                                    {
                                        combined.push_str(&format!(
                                            "{}{}{}",
                                            snip_pre,
                                            m.highlight.trim(),
                                            snip_suf
                                        ));
                                    }
                                    // optional in-context highlighting and positions per context
                                    let mut chigh: Vec<serde_json::Value> = Vec::new();
                                    if let Some(pats) = hl_pat.as_deref() {
                                        if hl_regex {
                                            if let Ok(re) = regex::Regex::new(pats) {
                                                for mm in re.find_iter(&ctx) {
                                                    let sb = mm.start();
                                                    let eb = mm.end();
                                                    let sc = ctx[..sb].chars().count();
                                                    let ec = sc + ctx[sb..eb].chars().count();
                                                    chigh.push(
                                                        json!({"startChar": sc, "endChar": ec}),
                                                    );
                                                }
                                                ctx = re
                                                    .replace_all(&ctx, |caps: &regex::Captures| {
                                                        format!("{}{}{}", hl_pre, &caps[0], hl_suf)
                                                    })
                                                    .into_owned();
                                            }
                                        } else if !pats.is_empty() {
                                            let mut i = 0usize;
                                            while let Some(pos) = ctx[i..].find(pats) {
                                                let abs = i + pos;
                                                let sc = ctx[..abs].chars().count();
                                                let ec = sc + pats.chars().count();
                                                chigh.push(json!({"startChar": sc, "endChar": ec}));
                                                i = abs + pats.len();
                                            }
                                            let mut out = String::with_capacity(ctx.len());
                                            let mut j = 0usize;
                                            while let Some(pos) = ctx[j..].find(pats) {
                                                let abs = j + pos;
                                                out.push_str(&ctx[j..abs]);
                                                out.push_str(&hl_pre);
                                                out.push_str(pats);
                                                out.push_str(&hl_suf);
                                                j = abs + pats.len();
                                            }
                                            out.push_str(&ctx[j..]);
                                            ctx = out;
                                        }
                                    }
                                    if !include_highlight_snippet {
                                        combined.push_str(&format!(
                                            "# {} (line {})\n\n{}",
                                            r.file_id, ln, ctx
                                        ));
                                    }
                                    highlight_counts.push(chigh.len());
                                    file_highlights.push(chigh);
                                    count += 1;
                                }
                            }
                        }
                        if !combined.is_empty() {
                            content_items.push(json!({"type":"text","text": combined}));
                            let mut fobj = json!({
                                "id": r.file_id,
                                "full": false,
                                "contexts": count,
                                "contextBefore": context_before,
                                "contextAfter": context_after,
                                "includeMatchLine": include_match_line,
                            });
                            if highlight_counts.iter().any(|&c| c > 0) {
                                fobj["highlightCounts"] = json!(highlight_counts);
                            }
                            fobj["highlightPositions"] = json!(file_highlights);
                            fetched.push(fobj);
                        }
                    }
                }
                if !fetched.is_empty() {
                    meta["autoFetched"] = json!(fetched);
                }
            }

            // Compatibility: some clients only display the first content item.
            // Inline all text content into a single item so autoFetch is always visible.
            if content_items.len() > 1 {
                let mut joined = String::new();
                for item in content_items.iter() {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        if !joined.is_empty() {
                            joined.push_str("\n\n");
                        }
                        joined.push_str(t);
                    }
                }
                content_items = vec![json!({"type":"text","text": joined})];
            }

            return json!({"jsonrpc":"2.0","id": id, "result": { "content": content_items, "_meta": meta }});
        }
        "gretil_title_search" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_gretil_index();
            let hits = best_match_gretil(idx, &q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| format!("{}. {}  {}", i + 1, h.entry.id, h.entry.title))
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits
                .iter()
                .map(|h| {
                    json!({
                        "id": h.entry.id,
                        "title": h.entry.title,
                        "path": h.entry.path,
                        "score": h.score
                    })
                })
                .collect();
            let meta = json!({ "count": results.len(), "results": results });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "gretil_fetch" => {
            let mut matched_id: Option<String> = None;
            let mut matched_title: Option<String> = None;
            let mut matched_score: Option<f32> = None;
            let mut path: PathBuf = PathBuf::new();
            if let Some(id_str) = args.get("id").and_then(|v| v.as_str()) {
                // 直接パス解決を最初に試行（インデックスロード不要で最速）
                if let Some(p) = buddha_core::path_resolver::resolve_gretil_path_direct(id_str) {
                    path = p.clone();
                    matched_id = Some(id_str.to_string());
                    // タイトルはキャッシュがあれば取得（なくても問題なし）
                    if let Some(idx) = GRETIL_INDEX_CACHE.get() {
                        if let Some(e) = idx.iter().find(|e| Path::new(&e.path) == &p) {
                            matched_title = Some(e.title.clone());
                        }
                    }
                } else {
                    // フォールバック: インデックスベースの解決
                    let idx = load_or_build_gretil_index();
                    if let Some(p) = buddha_core::path_resolver::resolve_gretil_by_id(&idx, id_str)
                    {
                        matched_id = Path::new(&p)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned());
                        if let Some(e) = idx.iter().find(|e| e.path == p.to_string_lossy()) {
                            matched_title = Some(e.title.clone());
                        }
                        path = p;
                    }
                }
            } else if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                let idx = load_or_build_gretil_index();
                if let Some(hit) = best_match_gretil(idx, q, 1).into_iter().next() {
                    matched_title = Some(hit.entry.title.clone());
                    matched_score = Some(hit.score);
                    matched_id = Path::new(&hit.entry.path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned());
                    path = PathBuf::from(&hit.entry.path);
                }
            }
            if path.as_os_str().is_empty() {
                // 自己修復可能な not-found: 近傍タイトルを候補として返す（失敗分岐でのみ index ロード）。
                let q = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("query").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let idx = load_or_build_gretil_index();
                let candidates =
                    fetch_candidates_from_hits("gretil", &best_match_gretil(idx, &q, 3), false);
                return json!({"jsonrpc":"2.0","id": id, "result": fetch_not_found_response("gretil", &q, candidates)});
            }
            let xml = fs::read_to_string(&path).unwrap_or_default();
            if let Some(error) = line_context_error(&xml, &args, false) {
                return line_error_response(id, error);
            }
            let include_notes = args
                .get("includeNotes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let (text, extraction_method) =
                if let Some(line_num) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                    let before = args
                        .get("contextBefore")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(
                            args.get("contextLines")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(10),
                        ) as usize;
                    let after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(100),
                    ) as usize;
                    let context_text = buddha_core::extract_xml_around_line_asymmetric(
                        &xml,
                        line_num as usize,
                        before,
                        after,
                    );
                    (
                        context_text,
                        format!("line-context-{}-{}-{}", line_num, before, after),
                    )
                } else if let Some(hq) = args.get("headQuery").and_then(|v| v.as_str()) {
                    (
                        extract_section_by_head(&xml, None, Some(hq), include_notes)
                            .unwrap_or_else(|| extract_text_opts(&xml, include_notes)),
                        "head-query".to_string(),
                    )
                } else if let Some(hi) = args.get("headIndex").and_then(|v| v.as_u64()) {
                    (
                        extract_section_by_head(&xml, Some(hi as usize), None, include_notes)
                            .unwrap_or_else(|| extract_text_opts(&xml, include_notes)),
                        "head-index".to_string(),
                    )
                } else {
                    (extract_text_opts(&xml, include_notes), "full".to_string())
                };
            if let Some(error) = empty_line_context_error(&text, &extraction_method, false) {
                return line_error_response(id, error);
            }
            let full_flag = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut sliced = if full_flag {
                text.clone()
            } else {
                slice_text(&text, &args)
            };
            let mut highlight_count = 0usize;
            let mut highlight_positions: Vec<serde_json::Value> = Vec::new();
            if let Some(hpat) = args.get("highlight").and_then(|v| v.as_str()) {
                let use_re = args
                    .get("highlightRegex")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let hpre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(">>> ");
                let hsuf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(" <<<");
                let original = sliced.clone();
                if use_re {
                    if let Ok(re) = regex::Regex::new(hpat) {
                        for m in re.find_iter(&original) {
                            let sb = m.start();
                            let eb = m.end();
                            let sc = original[..sb].chars().count();
                            let ec = sc + original[sb..eb].chars().count();
                            highlight_positions.push(json!({"startChar": sc, "endChar": ec}));
                        }
                        let mut count = 0usize;
                        let replaced = re.replace_all(&sliced, |caps: &regex::Captures| {
                            count += 1;
                            format!("{}{}{}", hpre, &caps[0], hsuf)
                        });
                        sliced = replaced.into_owned();
                        highlight_count = count;
                    }
                } else if !hpat.is_empty() {
                    let mut i = 0usize;
                    while let Some(pos) = original[i..].find(hpat) {
                        let abs = i + pos;
                        let sc = original[..abs].chars().count();
                        let ec = sc + hpat.chars().count();
                        highlight_positions.push(json!({"startChar": sc, "endChar": ec}));
                        i = abs + hpat.len();
                    }
                    let mut out = String::with_capacity(sliced.len());
                    let mut j = 0usize;
                    while let Some(pos) = sliced[j..].find(hpat) {
                        let abs = j + pos;
                        out.push_str(&sliced[j..abs]);
                        out.push_str(hpre);
                        out.push_str(hpat);
                        out.push_str(hsuf);
                        j = abs + hpat.len();
                        highlight_count += 1;
                    }
                    out.push_str(&sliced[j..]);
                    sliced = out;
                }
            }
            // cap output
            let cap = default_max_chars();
            if sliced.chars().count() > cap {
                sliced = sliced.chars().take(cap).collect();
            }
            let heads = list_heads_generic(&xml);
            let hl = args
                .get("headingsLimit")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let (total_chars, returned_start, returned_end, truncated) =
                fetch_page_bounds(&text, &args, full_flag, cap);
            let mut meta = json!({
                "totalLength": total_chars,
                "returnedStart": returned_start,
                "returnedEnd": returned_end,
                "truncated": truncated,
                "sourcePath": path.to_string_lossy(),
                "extractionMethod": extraction_method,
                "headingsTotal": heads.len(),
                "headingsPreview": heads.into_iter().take(hl).collect::<Vec<_>>(),
                "matchedId": matched_id,
                "matchedTitle": matched_title,
                "matchedScore": matched_score,
                "highlighted": if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions": if highlight_positions.is_empty() { None::<Vec<serde_json::Value>> } else { Some(highlight_positions) },
            });
            let (citation, source_url) = local_source_link("gretil", matched_id.as_deref(), &path);
            if let Some(c) = citation {
                meta["citation"] = json!(c);
            }
            if let Some(u) = source_url {
                meta["sourceUrl"] = json!(u);
            }
            if let Some(ns) = fetch_next_start_char(&text, &args, full_flag, default_max_chars()) {
                meta["nextStartChar"] = json!(ns);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "gretil_search" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let results = gretil_grep(&gretil_root(), &q, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            let mut summary = format!(
                "Found {} files with matches for '{}':\n\n",
                results.len(),
                q_raw
            );
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                summary.push_str(&format!(
                    "   {} matches, {}\n",
                    result.total_matches,
                    result
                        .fetch_hints
                        .total_content_size
                        .as_deref()
                        .unwrap_or("unknown size")
                ));
                for (j, m) in result.matches.iter().enumerate().take(2) {
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        m.line_number
                            .map(|line| format!("line {}", line))
                            .unwrap_or_else(|| "location unknown".to_string()),
                        search_snippet(&m.context)
                            .chars()
                            .take(100)
                            .collect::<String>()
                    ));
                }
                if result.matches.len() > 2 {
                    summary.push_str(&format!(
                        "   ... and {} more matches\n",
                        result.matches.len() - 2
                    ));
                }
                summary.push('\n');
            }
            // Lightweight next-call hints (low token) for GRETIL
            let hint_top = hint_top(3);
            let hl_regex = buddha_core::text_utils::indic_query_is_regex(q_raw) || (q != q_raw);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            for r in results.iter().take(hint_top) {
                if let Some(m) = r.matches.first() {
                    if let Some(ln) = m.line_number {
                        fetch_suggestions.push(json!({
                        "tool": "gretil_fetch",
                        "args": {"id": r.file_id, "lineNumber": ln, "contextBefore": 2, "contextAfter": 5, "highlight": q, "highlightRegex": hl_regex},
                        "mode": "low-cost"
                    }));
                    }
                }
            }
            let mut meta = json!({
                "searchPattern": q,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results,
                "hint": "Use gretil_fetch (id + lineNumber) for low-cost context; gretil_pipeline with autoFetch=false to summarize",
                "fetchSuggestions": fetch_suggestions
            });
            meta["pipelineHint"] = json!({
                "tool": "gretil_pipeline",
                "args": {"query": q, "autoFetch": false, "maxResults": 5, "maxMatchesPerFile": 1, "includeMatchLine": true }
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "gretil_pipeline" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let context_before = args
                .get("contextBefore")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as usize;
            let context_after = args
                .get("contextAfter")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let include_match_line = args
                .get("includeMatchLine")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let results = gretil_grep(&gretil_root(), &q, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            let mut content_items: Vec<serde_json::Value> = Vec::new();
            let mut meta = json!({ "searchPattern": q, "totalFiles": results.len(), "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results });
            let summary = format!("Found {} files with matches for '{}'", results.len(), q_raw);
            content_items.push(json!({"type":"text","text": summary}));
            let force_no_auto = std::env::var("BUDDHA_FORCE_NO_AUTO")
                .or_else(|_| std::env::var("DAIZO_FORCE_NO_AUTO"))
                .ok()
                .as_deref()
                == Some("1");
            let mut auto_fetch = args
                .get("autoFetch")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if force_no_auto && auto_fetch {
                auto_fetch = false;
                meta["autoFetchOverridden"] = json!(true);
            }
            if auto_fetch {
                let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
                let include_notes = args
                    .get("includeNotes")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let tf = args
                    .get("autoFetchFiles")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1) as usize;
                let tf = tf.min(results.len());
                let mut fetched: Vec<serde_json::Value> = Vec::new();
                let hl_pre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_HL_PREFIX").ok())
                    .or_else(|| std::env::var("DAIZO_HL_PREFIX").ok())
                    .unwrap_or_else(|| ">>> ".to_string());
                let hl_suf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_HL_SUFFIX").ok())
                    .or_else(|| std::env::var("DAIZO_HL_SUFFIX").ok())
                    .unwrap_or_else(|| " <<<".to_string());
                let sn_pre = args
                    .get("snippetPrefix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_SNIPPET_PREFIX").ok())
                    .or_else(|| std::env::var("DAIZO_SNIPPET_PREFIX").ok())
                    .unwrap_or_else(|| ">>> ".to_string());
                let sn_suf = args
                    .get("snippetSuffix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_SNIPPET_SUFFIX").ok())
                    .or_else(|| std::env::var("DAIZO_SNIPPET_SUFFIX").ok())
                    .unwrap_or_else(|| "".to_string());
                let mut file_highlights_all: Vec<Vec<serde_json::Value>> = Vec::new();
                for r in results.iter().take(tf) {
                    let per_file_limit = args
                        .get("autoFetchMatches")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(max_matches_per_file as u64)
                        as usize;
                    let xml = fs::read_to_string(&r.file_path).unwrap_or_default();
                    if full {
                        let text = extract_text_opts(&xml, include_notes);
                        content_items.push(json!({"type":"text","text": text}));
                        fetched.push(json!({"id": r.file_id, "full": true}));
                    } else {
                        let mut combined = String::new();
                        let mut highlight_counts: Vec<usize> = Vec::new();
                        let mut file_highlights: Vec<serde_json::Value> = Vec::new();
                        for m in r.matches.iter().take(per_file_limit) {
                            if let Some(ln) = m.line_number {
                                let mut ctx = buddha_core::extract_xml_around_line_asymmetric(
                                    &xml,
                                    ln,
                                    context_before,
                                    context_after,
                                );
                                let mut chigh: Vec<serde_json::Value> = Vec::new();
                                if let Some(pat) = args.get("highlight").and_then(|v| v.as_str()) {
                                    let explicit_regex = args
                                        .get("highlightRegex")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false);
                                    let hlr = true;
                                    let pat = if explicit_regex {
                                        pat.to_owned()
                                    } else {
                                        buddha_core::text_utils::indic_query_pattern(
                                            pat,
                                            args.get("loose")
                                                .and_then(|v| v.as_bool())
                                                .unwrap_or(false),
                                        )
                                    };
                                    if hlr {
                                        if let Ok(re) = regex::Regex::new(&pat) {
                                            for mm in re.find_iter(&ctx) {
                                                let sb = mm.start();
                                                let eb = mm.end();
                                                let sc = ctx[..sb].chars().count();
                                                let ec = sc + ctx[sb..eb].chars().count();
                                                chigh.push(json!({"startChar": sc, "endChar": ec}));
                                            }
                                            let mut ct = 0usize;
                                            let rep =
                                                re.replace_all(&ctx, |caps: &regex::Captures| {
                                                    ct += 1;
                                                    format!("{}{}{}", hl_pre, &caps[0], hl_suf)
                                                });
                                            ctx = rep.into_owned();
                                            highlight_counts.push(ct);
                                        }
                                    } else if !pat.is_empty() {
                                        let mut i = 0usize;
                                        while let Some(pos) = ctx[i..].find(&pat) {
                                            let abs = i + pos;
                                            let sc = ctx[..abs].chars().count();
                                            let ec = sc + pat.chars().count();
                                            chigh.push(json!({"startChar": sc, "endChar": ec}));
                                            i = abs + pat.len();
                                        }
                                        let mut out = String::with_capacity(ctx.len());
                                        let mut j = 0usize;
                                        let mut ct = 0usize;
                                        while let Some(pos) = ctx[j..].find(&pat) {
                                            let abs = j + pos;
                                            out.push_str(&ctx[j..abs]);
                                            out.push_str(&hl_pre);
                                            out.push_str(&pat);
                                            out.push_str(&hl_suf);
                                            j = abs + pat.len();
                                            ct += 1;
                                        }
                                        out.push_str(&ctx[j..]);
                                        ctx = out;
                                        highlight_counts.push(ct);
                                    }
                                }
                                if args
                                    .get("includeHighlightSnippet")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(true)
                                {
                                    let min_len = args
                                        .get("minSnippetLen")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0)
                                        as usize;
                                    let snip = ctx
                                        .chars()
                                        .take(std::cmp::max(min_len, 120))
                                        .collect::<String>();
                                    combined.push_str(&format!("{}{}{}\n", &sn_pre, snip, &sn_suf));
                                } else {
                                    combined.push_str(&format!(
                                        "# {}{}\n\n{}",
                                        r.file_id,
                                        if include_match_line {
                                            format!(" (line {})", ln)
                                        } else {
                                            String::new()
                                        },
                                        ctx
                                    ));
                                }
                                file_highlights.push(json!(chigh));
                            }
                        }
                        if !combined.is_empty() {
                            content_items.push(json!({"type":"text","text": combined}));
                            let mut fobj = json!({"id": r.file_id, "full": false, "contextBefore": context_before, "contextAfter": context_after, "includeMatchLine": include_match_line});
                            if highlight_counts.iter().any(|&c| c > 0) {
                                fobj["highlightCounts"] = json!(highlight_counts);
                            }
                            fobj["highlightPositions"] = json!(file_highlights);
                            fetched.push(fobj);
                        }
                        file_highlights_all.push(file_highlights);
                    }
                }
                if !fetched.is_empty() {
                    meta["autoFetched"] = json!(fetched);
                }
            }
            // Compatibility: inline all text items so autoFetch is visible in clients that only show the first item.
            if content_items.len() > 1 {
                let mut joined = String::new();
                for item in content_items.iter() {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        if !joined.is_empty() {
                            joined.push_str("\n\n");
                        }
                        joined.push_str(t);
                    }
                }
                content_items = vec![json!({"type":"text","text": joined})];
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": content_items, "_meta": meta }});
        }
        "shinzen_title_search" => {
            if !shinzen_library_available() {
                return shinzen_missing_response(id);
            }
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_shinzen_index();
            let hits = best_match_sarit(idx, &q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| format!("{}. {}  {}", i + 1, h.entry.id, h.entry.title))
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits
                .iter()
                .map(|h| {
                    json!({
                        "id": h.entry.id,
                        "title": h.entry.title,
                        "path": h.entry.path,
                        "score": h.score,
                        "meta": h.entry.meta
                    })
                })
                .collect();
            let meta = json!({ "count": results.len(), "results": results });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "shinzen_work_catalog" => {
            if !shinzen_library_available() {
                return shinzen_missing_response(id);
            }
            let query = args.get("query").and_then(|v| v.as_str());
            let volume = args.get("volume").and_then(|v| v.as_str());
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
            let catalog = load_or_build_shinzen_work_catalog();
            let results = search_shinzen_work_catalog(catalog, query, volume, limit);
            let mut summary = results
                .iter()
                .enumerate()
                .map(|(i, entry)| {
                    let author = entry.author.as_deref().unwrap_or("author unknown");
                    let suffix = if entry.confidence == "metadata-only" {
                        " (page range unresolved; bibliography only)"
                    } else {
                        ""
                    };
                    format!(
                        "{}. {} {}『{}』 {} [{}]{}",
                        i + 1,
                        entry.id,
                        author,
                        entry.title,
                        entry.range.citation,
                        entry.confidence,
                        suffix
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            // Suggest opening the first page of up to 3 works whose start id is fetchable.
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            for entry in results.iter() {
                if fetch_suggestions.len() >= 3 {
                    break;
                }
                if let Some(start_id) = shinzen_work_start_fetch_id(entry) {
                    fetch_suggestions.push(json!({
                        "tool": "shinzen_fetch",
                        "args": {"id": start_id, "maxChars": 2000},
                        "mode": "work-start",
                        "workId": entry.id,
                        "citation": entry.range.citation,
                    }));
                }
            }
            let mut next_actions = results
                .iter()
                .take(5)
                .map(|entry| {
                    if let Some(start_id) = shinzen_work_start_fetch_id(entry) {
                        json!({
                            "tool":"shinzen_fetch",
                            "args":{"id":entry.id,"maxChars":2000},
                            "resolvedPageId":start_id,
                            "citation":entry.range.citation,
                            "reason":"work-start"
                        })
                    } else {
                        json!({
                            "tool":"shinzen_search",
                            "args":{"query":entry.title,"maxResults":5,"maxMatchesPerFile":3},
                            "reason":"metadata-only"
                        })
                    }
                })
                .collect::<Vec<_>>();
            if results.is_empty() {
                let (text, actions) = catalog_empty_result("shinzen", query);
                summary = text;
                next_actions.extend(actions);
            }
            let result_views = results
                .iter()
                .map(|entry| shinzen_work_agent_view(entry))
                .collect::<Vec<_>>();
            let meta = json!({
                "count": results.len(),
                "totalCatalogEntries": catalog.entries.len(),
                "results": result_views,
                "warnings": catalog.warnings,
                "fetchSuggestions": fetch_suggestions,
                "nextActions": next_actions,
                "hint": "fetchSuggestions open each work's first page. For passages inside a work, use shinzen_search. confidence=metadata-only entries are citable (title/author verified) but their page range is unresolved — use shinzen_search with the title instead.",
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "shinzen_fetch" => {
            if !shinzen_library_available() {
                return shinzen_missing_response(id);
            }
            // Own a mutable copy so we can rewrite a work-catalog id (SZW...) to a fetchable page id.
            let mut args = args;
            let mut resolved_from_work: Option<String> = None;
            if let Some(raw_id) = args.get("id").and_then(|v| v.as_str()) {
                let trimmed = raw_id.trim().to_string();
                if trimmed.to_ascii_uppercase().starts_with("SZW") {
                    let catalog = load_or_build_shinzen_work_catalog();
                    if let Some(entry) = find_shinzen_work_by_id(catalog, &trimmed) {
                        if let Some(start_id) = shinzen_work_start_fetch_id(entry) {
                            // Rewrite the id to the fetchable page id and continue the normal flow.
                            let start_id = start_id.to_string();
                            resolved_from_work = Some(entry.id.clone());
                            args["id"] = json!(start_id);
                        } else {
                            // metadata-only work: no resolved page range, but still citable.
                            let author = entry.author.as_deref().unwrap_or("author unknown");
                            let text = format!(
                                "This work ({}: {}, {}) has an unresolved page range but valid bibliography. Search its text with search({{source:\"shinzen\", query:\"{}\"}}).",
                                author, entry.title, entry.range.citation, entry.title
                            );
                            let meta = json!({
                                "workId": entry.id,
                                "work": shinzen_work_agent_view(entry),
                                "nextActions": [metadata_only_work_search_action("shinzen_search", &entry.title)],
                                "hint": "This work has a verified bibliography but its page range is unresolved. Use shinzen_search with the title to locate passages.",
                                "available": true,
                            });
                            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": text}], "_meta": meta }});
                        }
                    }
                    // entry not found: fall through to the normal not-found path (unchanged).
                }
            }
            let (path, matched_id_hint) = resolve_shinzen_path_mcp(&args);
            if path.as_os_str().is_empty() || !path.exists() {
                // 自己修復可能な not-found: 近傍ページ（SZ..p..）を候補として返す。
                // SZW ガードの metadata-only 正常応答は上で return 済みなので、ここは真の未発見のみ。
                let q = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("query").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let idx = load_or_build_shinzen_index();
                let candidates =
                    fetch_candidates_from_hits("shinzen", &best_match_sarit(idx, &q, 3), false);
                return json!({"jsonrpc":"2.0","id": id, "result": fetch_not_found_response("shinzen", &q, candidates)});
            }

            let xml = fs::read_to_string(&path).unwrap_or_default();
            if let Some(error) = line_context_error(&xml, &args, true) {
                return line_error_response(id, error);
            }
            let format = args
                .get("format")
                .and_then(|v| v.as_str())
                .unwrap_or("plain");
            let (text, extraction_method) = if format == "tei" {
                (xml.clone(), "tei".to_string())
            } else if let Some(line_num) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                let before = args
                    .get("contextBefore")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(10),
                    ) as usize;
                let after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                    args.get("contextLines")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(100),
                ) as usize;
                (
                    extract_shinzen_context(&xml, line_num as usize, before, after),
                    format!("line-context-{}-{}-{}", line_num, before, after),
                )
            } else {
                (extract_shinzen_text(&xml), "full".to_string())
            };

            if let Some(error) = empty_line_context_error(&text, &extraction_method, true) {
                return line_error_response(id, error);
            }
            let full_flag = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut sliced = if full_flag {
                text.clone()
            } else {
                slice_text(&text, &args)
            };
            let returned_len = sliced.chars().count();

            let mut highlight_count = 0usize;
            let mut highlight_positions: Vec<serde_json::Value> = Vec::new();
            if let Some(hpat) = args.get("highlight").and_then(|v| v.as_str()) {
                let use_re = args
                    .get("highlightRegex")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let hpre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(">>> ");
                let hsuf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(" <<<");
                let (decorated, count, positions) =
                    buddha_core::text_utils::highlight_text(&sliced, hpat, use_re, hpre, hsuf);
                sliced = decorated;
                highlight_count = count;
                highlight_positions = positions
                    .into_iter()
                    .map(|p| json!({"startChar": p.start_char, "endChar": p.end_char}))
                    .collect();
            }

            let idx = load_or_build_shinzen_index();
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let matched = matched_id_hint
                .as_deref()
                .and_then(|needle| idx.iter().find(|entry| entry.id == needle))
                .or_else(|| {
                    idx.iter()
                        .find(|entry| entry.path == canonical.to_string_lossy())
                });
            let mut biblio =
                resolve_shinzen_bibliography_for_path(&shinzen_kunten_tei_root(), &path);
            let work = biblio.as_ref().and_then(|b| {
                find_shinzen_work_for_bibliography(load_or_build_shinzen_work_catalog(), b)
            });
            if let (Some(b), Some(w)) = (biblio.as_mut(), work.as_ref()) {
                buddha_core::apply_shinzen_catalog_bibliography(b, w);
            }
            let total_chars = text.chars().count();
            let requested_start = args
                .get("page")
                .and_then(|value| value.as_u64())
                .and_then(|page| {
                    args.get("pageSize")
                        .and_then(|value| value.as_u64())
                        .map(|size| page.saturating_mul(size))
                })
                .or_else(|| args.get("startChar").and_then(|value| value.as_u64()))
                .unwrap_or(0) as usize;
            let returned_start = if full_flag {
                0
            } else {
                requested_start.min(total_chars)
            };
            let returned_end = if full_flag {
                total_chars
            } else {
                returned_start.saturating_add(returned_len).min(total_chars)
            };
            let work_view = work.as_ref().map(shinzen_work_agent_view);
            let vol_m = matched
                .and_then(|entry| entry.meta.as_ref())
                .and_then(|m| m.get("volume"))
                .cloned()
                .or_else(|| biblio.as_ref().map(|b| b.volume.clone()));
            let page_m = matched
                .and_then(|entry| entry.meta.as_ref())
                .and_then(|m| m.get("page"))
                .cloned()
                .or_else(|| biblio.as_ref().map(|b| b.page.clone()));
            let raw_img = matched
                .and_then(|entry| entry.meta.as_ref())
                .and_then(|m| m.get("imagePath"))
                .cloned()
                .or_else(|| extract_shinzen_graphic_url(&xml));
            let (sz_img_path, sz_img_avail) =
                buddha_core::path_resolver::resolve_shinzen_page_image(
                    raw_img.as_deref(),
                    vol_m.as_deref(),
                    page_m.as_deref(),
                    false,
                );
            let mut meta = json!({
                "totalLength": total_chars,
                "returnedStart": returned_start,
                "returnedEnd": returned_end,
                "truncated": returned_start > 0 || returned_end < total_chars,
                "sourcePath": path.to_string_lossy(),
                "extractionMethod": extraction_method,
                "matchedId": matched.map(|entry| entry.id.clone()).or(matched_id_hint),
                "matchedTitle": matched.map(|entry| entry.title.clone()),
                "biblio": biblio,
                "work": work_view,
                "preferredCitation": biblio.as_ref().map(|b| shinzen_preferred_citation(b, work.as_ref())),
                "resolvedFromWork": resolved_from_work,
                "volume": vol_m,
                "page": page_m,
                "imagePath": sz_img_path,
                "imageAvailable": sz_img_avail,
                "lineNumber": args.get("lineNumber").and_then(|v| v.as_u64()),
                "highlighted": if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions": if !highlight_positions.is_empty() { Some(highlight_positions) } else { None::<Vec<serde_json::Value>> },
            });
            if let Some(ns) = fetch_next_start_char(&text, &args, full_flag, usize::MAX) {
                meta["nextStartChar"] = json!(ns);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "shinzen_search" => {
            if !shinzen_library_available() {
                return shinzen_missing_response(id);
            }
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = q_raw.to_string();
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let results = shinzen_grep(
                &shinzen_kunten_tei_root(),
                &q,
                usize::MAX,
                max_matches_per_file,
            );
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (mut results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            buddha_core::apply_shinzen_work_titles(
                &mut results,
                load_or_build_shinzen_work_catalog(),
                false,
            );
            let mut summary = format!(
                "Found {} files with matches for '{}':\n\n",
                results.len(),
                q_raw
            );
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                for (j, m) in result.matches.iter().enumerate().take(2) {
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        m.line_number
                            .map(|line| format!("line {}", line))
                            .unwrap_or_else(|| "location unknown".to_string()),
                        search_snippet(&m.context)
                    ));
                }
                summary.push('\n');
            }
            // Work catalog is loaded once; skip work enrichment entirely if unavailable.
            let catalog = load_or_build_shinzen_work_catalog();
            let catalog_ok = !catalog.entries.is_empty();
            // Lightweight next-call hints for AI clients (same env + default as cbeta_search).
            let hint_top = hint_top(3);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            for r in results.iter().take(hint_top) {
                if let Some(ln) = r.matches.iter().find_map(|m| m.line_number) {
                    let citation = r.biblio.as_ref().map(|b| b.citation.clone());
                    let work_id = if catalog_ok {
                        r.biblio
                            .as_ref()
                            .and_then(|b| find_shinzen_work_for_page(catalog, &b.volume, &b.page))
                            .map(|w| w.id)
                    } else {
                        None
                    };
                    fetch_suggestions.push(json!({
                        "tool": "shinzen_fetch",
                        "args": {"id": r.file_id, "lineNumber": ln, "contextBefore": 2, "contextAfter": 5, "highlight": q},
                        "mode": "low-cost",
                        "citation": citation,
                        "workId": work_id
                    }));
                }
            }
            // Enrich structured results with a lightweight work reference for _meta only.
            let mut results_meta = serde_json::to_value(&results).unwrap_or(json!([]));
            if catalog_ok {
                if let Some(arr) = results_meta.as_array_mut() {
                    for (r, rv) in results.iter().zip(arr.iter_mut()) {
                        if let Some(b) = r.biblio.as_ref() {
                            if let Some(w) = find_shinzen_work_for_page(catalog, &b.volume, &b.page)
                            {
                                rv["work"] = json!({
                                    "id": w.id,
                                    "title": w.title,
                                    "author": w.author,
                                    "rangeCitation": w.range.citation,
                                    "confidence": w.confidence
                                });
                            }
                        }
                    }
                }
            }
            let mut meta = json!({
                "searchPattern": q,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results_meta,
                "hint": "Use shinzen_fetch (id + lineNumber) for low-cost context; shinzen_pipeline with autoFetch=false to summarize. To find a WORK by title/author, use shinzen_work_catalog.",
                "fetchSuggestions": fetch_suggestions
            });
            meta["pipelineHint"] = json!({
                "tool": "shinzen_pipeline",
                "args": {"query": q, "autoFetch": false, "maxResults": 5, "maxMatchesPerFile": 1}
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "shinzen_pipeline" => {
            if !shinzen_library_available() {
                return shinzen_missing_response(id);
            }
            let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let results = shinzen_grep(
                &shinzen_kunten_tei_root(),
                q,
                usize::MAX,
                max_matches_per_file,
            );
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (mut results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            buddha_core::apply_shinzen_work_titles(
                &mut results,
                load_or_build_shinzen_work_catalog(),
                false,
            );
            let summary = format!("Found {} files with matches for '{}'", results.len(), q);
            let meta = json!({"searchPattern": q, "totalFiles": results.len(), "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results});
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "sarit_title_search" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_sarit_index();
            let hits = best_match_sarit(idx, &q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| format!("{}. {}  {}", i + 1, h.entry.id, h.entry.title))
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits
                .iter()
                .map(|h| {
                    json!({
                        "id": h.entry.id,
                        "title": h.entry.title,
                        "path": h.entry.path,
                        "score": h.score,
                        "meta": h.entry.meta
                    })
                })
                .collect();
            let meta = json!({ "count": results.len(), "results": results });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "shoku_shinzen_title_search" => {
            if !shoku_shinzen_library_available() {
                return shoku_shinzen_missing_response(id);
            }
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_shoku_shinzen_index();
            let hits = best_match_sarit(idx, &q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| format!("{}. {}  {}", i + 1, h.entry.id, h.entry.title))
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits.iter().map(|h| json!({
                "id": h.entry.id, "title": h.entry.title, "path": h.entry.path, "score": h.score, "meta": h.entry.meta
            })).collect();
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": json!({ "count": results.len(), "results": results }) }});
        }
        "shoku_shinzen_work_catalog" => {
            if !shoku_shinzen_library_available() {
                return shoku_shinzen_missing_response(id);
            }
            let query = args.get("query").and_then(|value| value.as_str());
            let volume = args.get("volume").and_then(|value| value.as_str());
            let limit = args
                .get("limit")
                .and_then(|value| value.as_u64())
                .unwrap_or(20) as usize;
            let catalog = load_or_build_shoku_shinzen_work_catalog();
            let results = search_shinzen_work_catalog(catalog, query, volume, limit);
            let mut summary = results
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let author = entry.author.as_deref().unwrap_or("author unknown");
                    let suffix = if entry.confidence == "metadata-only" {
                        " (page range unresolved; bibliography only)"
                    } else {
                        ""
                    };
                    format!(
                        "{}. {} {}『{}』 {} [{}]{}",
                        index + 1,
                        entry.id,
                        author,
                        entry.title,
                        entry.range.citation,
                        entry.confidence,
                        suffix
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut next_actions = results
                .iter()
                .take(5)
                .map(|entry| {
                    if let Some(start_id) = shinzen_work_start_fetch_id(entry) {
                        json!({
                            "tool":"shoku_shinzen_fetch",
                            "args":{"id":entry.id,"maxChars":2000},
                            "resolvedPageId":start_id,
                            "citation":entry.range.citation,
                            "reason":"work-start"
                        })
                    } else {
                        json!({
                            "tool":"shoku_shinzen_search",
                            "args":{"query":entry.title,"maxResults":5,"maxMatchesPerFile":3},
                            "reason":"metadata-only"
                        })
                    }
                })
                .collect::<Vec<_>>();
            if results.is_empty() {
                let (text, actions) = catalog_empty_result("shoku_shinzen", query);
                summary = text;
                next_actions.extend(actions);
            }
            let fetch_suggestions = next_actions
                .iter()
                .filter(|action| action["reason"] == "work-start")
                .cloned()
                .collect::<Vec<_>>();
            let result_views = results
                .iter()
                .map(|entry| shinzen_work_agent_view(entry))
                .collect::<Vec<_>>();
            let meta = json!({
                "count":results.len(),
                "totalCatalogEntries":catalog.entries.len(),
                "results":result_views,
                "warnings":catalog.warnings,
                "nextActions":next_actions,
                "fetchSuggestions":fetch_suggestions,
                "hint":"Execute a returned nextAction. metadata-only entries are bibliographic evidence, not fetchable body text."
            });
            return json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":summary}],"_meta":meta}});
        }
        "shoku_shinzen_search" => {
            if !shoku_shinzen_library_available() {
                return shoku_shinzen_missing_response(id);
            }
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let per = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let results = shoku_shinzen_grep(&shoku_shinzen_kunten_tei_root(), &q, usize::MAX, per);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (mut results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            buddha_core::apply_shinzen_work_titles(
                &mut results,
                load_or_build_shoku_shinzen_work_catalog(),
                true,
            );
            let summary = results
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    format!(
                        "{}. {} ({})  ({} matches)",
                        i + 1,
                        r.title,
                        r.file_id,
                        r.matches.len()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let fetch_suggestions: Vec<serde_json::Value> = results.iter()
                .filter_map(|r| r.matches.first().and_then(|m| m.line_number)
                    .map(|ln| json!({"tool":"shoku_shinzen_fetch","args":{"id":r.file_id,"lineNumber":ln,"contextBefore":1,"contextAfter":3,"highlight":q},"mode":"low-cost"})))
                .take(3).collect();
            let catalog = load_or_build_shoku_shinzen_work_catalog();
            let mut results_meta = serde_json::to_value(&results).unwrap_or_else(|_| json!([]));
            if let Some(values) = results_meta.as_array_mut() {
                for (result, value) in results.iter().zip(values.iter_mut()) {
                    if let Some(biblio) = result.biblio.as_ref() {
                        let work =
                            find_shinzen_work_for_page(catalog, &biblio.volume, &biblio.page);
                        value["preferredCitation"] = json!(shoku_shinzen_preferred_citation(
                            &biblio.volume,
                            &biblio.page,
                            work.as_ref(),
                        ));
                        value["work"] = json!(work.as_ref().map(shinzen_work_agent_view));
                    }
                }
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": json!({
                "count": results.len(), "totalFiles": results.len(), "maxMatchesPerFile": per, "offset": offset, "totalFilesMatched": total_matched, "results": results_meta, "fetchSuggestions": fetch_suggestions,
                "hint": "Use shoku_shinzen_fetch with id + lineNumber for context."
            }) }});
        }
        "shoku_shinzen_fetch" => {
            if !shoku_shinzen_library_available() {
                return shoku_shinzen_missing_response(id);
            }
            let mut args = args;
            let mut resolved_from_work: Option<String> = None;
            let mut resolved_work = None;
            if let Some(raw_id) = args.get("id").and_then(|value| value.as_str()) {
                let raw_id = raw_id.trim().to_ascii_uppercase();
                if raw_id.starts_with("SKZW") {
                    let catalog = load_or_build_shoku_shinzen_work_catalog();
                    if let Some(entry) = find_shinzen_work_by_id(catalog, &raw_id) {
                        if let Some(start_id) = shinzen_work_start_fetch_id(entry) {
                            resolved_from_work = Some(entry.id.clone());
                            resolved_work = Some(entry.clone());
                            args["id"] = json!(start_id);
                        } else {
                            let text = format!(
                                "{} is a bibliographic entry with an unresolved page range. Follow the returned nextAction to find its text.",
                                entry.id
                            );
                            let next_actions = vec![metadata_only_work_search_action(
                                "shoku_shinzen_search",
                                &entry.title,
                            )];
                            let meta = json!({
                                "workId":entry.id,
                                "work":shinzen_work_agent_view(entry),
                                "available":true,
                                "nextActions":next_actions,
                                "hint":"Bibliography is usable, but body pages are unresolved. Do not invent or fetch body text from this work ID."
                            });
                            return json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"_meta":meta}});
                        }
                    }
                }
            }

            let (path, matched_id) = resolve_shoku_shinzen_path_mcp(&args);
            if path.as_os_str().is_empty() || !path.exists() {
                let query = args
                    .get("id")
                    .and_then(|value| value.as_str())
                    .or_else(|| args.get("query").and_then(|value| value.as_str()))
                    .unwrap_or("")
                    .to_string();
                let candidates = fetch_candidates_from_hits(
                    "shoku_shinzen",
                    &best_match_sarit(load_or_build_shoku_shinzen_index(), &query, 3),
                    false,
                );
                return json!({"jsonrpc":"2.0","id":id,"result":fetch_not_found_response("shoku_shinzen",&query,candidates)});
            }
            let xml = fs::read_to_string(&path).unwrap_or_default();
            if let Some(error) = line_context_error(&xml, &args, true) {
                return line_error_response(id, error);
            }
            let format = args
                .get("format")
                .and_then(|value| value.as_str())
                .unwrap_or("plain");
            let page_id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(buddha_core::parse_shoku_page_id);
            let corrections = buddha_core::load_shoku_corrections(
                &buddha_core::path_resolver::shoku_shinzen_root(),
            );
            let (text, extraction_method, corrections_applied) = if format == "tei" {
                (xml.clone(), "tei".to_string(), 0usize)
            } else if let Some(ln) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                let before = args
                    .get("contextBefore")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1) as usize;
                let after = args
                    .get("contextAfter")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(3) as usize;
                let lines = buddha_core::extract_shinzen_lines(&xml);
                let corrected = buddha_core::apply_shoku_page_corrections(
                    &lines,
                    page_id.as_deref().unwrap_or(""),
                    &corrections,
                );
                let applied = lines
                    .iter()
                    .zip(corrected.iter())
                    .filter(|(line, corrected)| line.text.as_str() != corrected.as_str())
                    .count();
                let target = lines
                    .iter()
                    .position(|line| line.number == ln as usize)
                    .unwrap_or_else(|| (ln as usize).min(lines.len().saturating_sub(1)));
                let start = target.saturating_sub(before);
                let end = (target + after + 1).min(lines.len());
                let context = lines[start..end]
                    .iter()
                    .zip(corrected[start..end].iter())
                    .map(|(line, text)| format!("[{}] {}", line.number, text))
                    .collect::<Vec<_>>()
                    .join("\n");
                (
                    context,
                    format!("line-context-{}-{}-{}", ln, before, after),
                    applied,
                )
            } else {
                let lines = buddha_core::extract_shinzen_lines(&xml);
                let corrected = buddha_core::apply_shoku_page_corrections(
                    &lines,
                    page_id.as_deref().unwrap_or(""),
                    &corrections,
                );
                let applied = lines
                    .iter()
                    .zip(corrected.iter())
                    .filter(|(line, corrected)| line.text.as_str() != corrected.as_str())
                    .count();
                (corrected.join("\n"), "full".to_string(), applied)
            };

            if let Some(error) = empty_line_context_error(&text, &extraction_method, true) {
                return line_error_response(id, error);
            }
            let full_flag = args
                .get("full")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let mut sliced = if full_flag {
                text.clone()
            } else {
                slice_text(&text, &args)
            };
            let total_chars = text.chars().count();
            let returned_chars = sliced.chars().count();
            let requested_start = args
                .get("page")
                .and_then(|value| value.as_u64())
                .and_then(|page| {
                    args.get("pageSize")
                        .and_then(|value| value.as_u64())
                        .map(|size| page.saturating_mul(size))
                })
                .or_else(|| args.get("startChar").and_then(|value| value.as_u64()))
                .unwrap_or(0) as usize;
            let returned_start = if full_flag {
                0
            } else {
                requested_start.min(total_chars)
            };
            let returned_end = if full_flag {
                total_chars
            } else {
                returned_start
                    .saturating_add(returned_chars)
                    .min(total_chars)
            };

            let mut highlight_count = 0usize;
            let mut highlight_positions = Vec::new();
            if let Some(pattern) = args.get("highlight").and_then(|value| value.as_str()) {
                let (decorated, count, positions) = buddha_core::text_utils::highlight_text(
                    &sliced,
                    pattern,
                    args.get("highlightRegex")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false),
                    args.get("highlightPrefix")
                        .and_then(|value| value.as_str())
                        .unwrap_or(">>> "),
                    args.get("highlightSuffix")
                        .and_then(|value| value.as_str())
                        .unwrap_or(" <<<"),
                );
                sliced = decorated;
                highlight_count = count;
                highlight_positions = positions
                    .into_iter()
                    .map(|position| json!({"startChar":position.start_char,"endChar":position.end_char}))
                    .collect::<Vec<_>>();
            }
            let idx = load_or_build_shoku_shinzen_index();
            let entry = matched_id
                .as_deref()
                .and_then(|needle| idx.iter().find(|e| e.id == needle))
                .or_else(|| {
                    let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    idx.iter().find(|e| e.path == canonical.to_string_lossy())
                });
            let volume = entry
                .and_then(|value| value.meta.as_ref())
                .and_then(|meta| meta.get("volume"))
                .cloned();
            let page = entry
                .and_then(|value| value.meta.as_ref())
                .and_then(|meta| meta.get("page"))
                .cloned();
            let volume_str = volume.as_deref();
            let page_str = page.as_deref();
            let work = resolved_work.or_else(|| match (volume_str, page_str) {
                (Some(volume), Some(page)) => find_shinzen_work_for_page(
                    load_or_build_shoku_shinzen_work_catalog(),
                    volume,
                    page,
                ),
                _ => None,
            });
            let preferred_citation = match (volume_str, page_str) {
                (Some(volume), Some(page)) => Some(shoku_shinzen_preferred_citation(
                    volume,
                    page,
                    work.as_ref(),
                )),
                _ => None,
            };
            let work_view = work.as_ref().map(shinzen_work_agent_view);
            let raw_skz_img = extract_shinzen_graphic_url(&xml);
            let (skz_img_path, skz_img_avail) =
                buddha_core::path_resolver::resolve_shinzen_page_image(
                    raw_skz_img.as_deref(),
                    volume_str,
                    page_str,
                    true,
                );
            let mut meta = json!({
                "totalLength":total_chars,
                "returnedStart":returned_start,
                "returnedEnd":returned_end,
                "truncated":returned_start > 0 || returned_end < total_chars,
                "matchedId": entry.map(|e| e.id.clone()).or(matched_id),
                "matchedTitle": entry.map(|e| e.title.clone()),
                "sourcePath": path.to_string_lossy(),
                "extractionMethod":extraction_method,
                "imagePath": skz_img_path,
                "imageAvailable": skz_img_avail,
                "lineNumber": args.get("lineNumber").and_then(|v| v.as_u64()),
                "volume":volume,
                "page":page,
                "work":work_view,
                "preferredCitation":preferred_citation,
                "resolvedFromWork":resolved_from_work,
                "correctionsApplied":corrections_applied,
                "highlighted":if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions":if highlight_positions.is_empty() { None::<Vec<serde_json::Value>> } else { Some(highlight_positions) },
            });
            if returned_end < total_chars {
                meta["nextStartChar"] = json!(returned_end);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced }], "_meta": meta }});
        }
        "shoku_shinzen_pipeline" => {
            if !shoku_shinzen_library_available() {
                return shoku_shinzen_missing_response(id);
            }
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let per = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let results = shoku_shinzen_grep(&shoku_shinzen_kunten_tei_root(), &q, usize::MAX, per);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (mut results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            buddha_core::apply_shinzen_work_titles(
                &mut results,
                load_or_build_shoku_shinzen_work_catalog(),
                true,
            );
            let summary = results
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    format!(
                        "{}. {} ({})  ({} matches)",
                        i + 1,
                        r.title,
                        r.file_id,
                        r.matches.len()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let fetch_suggestions: Vec<serde_json::Value> = results.iter()
                .filter_map(|r| r.matches.first().and_then(|m| m.line_number)
                    .map(|ln| json!({"tool":"shoku_shinzen_fetch","args":{"id":r.file_id,"lineNumber":ln,"contextBefore":1,"contextAfter":3,"highlight":q},"mode":"low-cost"})))
                .take(3).collect();
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": json!({ "count": results.len(), "maxMatchesPerFile": per, "offset": offset, "totalFilesMatched": total_matched, "results": results, "fetchSuggestions": fetch_suggestions }) }});
        }
        "sarit_fetch" => {
            let mut matched_id: Option<String> = None;
            let mut matched_title: Option<String> = None;
            let mut matched_score: Option<f32> = None;
            let mut path: PathBuf = PathBuf::new();

            if let Some(id_str) = args.get("id").and_then(|v| v.as_str()) {
                if let Some(p) = resolve_sarit_path_direct(id_str) {
                    path = p.clone();
                    matched_id = Some(id_str.to_string());
                    if let Some(idx) = SARIT_INDEX_CACHE.get() {
                        if let Some(e) = idx.iter().find(|e| Path::new(&e.path) == &p) {
                            matched_title = Some(e.title.clone());
                        }
                    }
                } else {
                    let idx = load_or_build_sarit_index();
                    if let Some(p) = resolve_sarit_by_id(&idx, id_str) {
                        matched_id = Some(
                            Path::new(&p)
                                .file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_else(|| id_str.to_string()),
                        );
                        if let Some(e) = idx.iter().find(|e| Path::new(&e.path) == &p) {
                            matched_title = Some(e.title.clone());
                        }
                        path = p;
                    }
                }
            } else if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                let idx = load_or_build_sarit_index();
                if let Some(hit) = best_match_sarit(idx, q, 1).into_iter().next() {
                    matched_title = Some(hit.entry.title.clone());
                    matched_score = Some(hit.score);
                    matched_id = Some(hit.entry.id.clone());
                    path = PathBuf::from(&hit.entry.path);
                }
            }

            if path.as_os_str().is_empty() {
                // 自己修復可能な not-found: 近傍タイトルを候補として返す（失敗分岐でのみ index ロード）。
                let q = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("query").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let idx = load_or_build_sarit_index();
                let candidates =
                    fetch_candidates_from_hits("sarit", &best_match_sarit(idx, &q, 3), false);
                return json!({"jsonrpc":"2.0","id": id, "result": fetch_not_found_response("sarit", &q, candidates)});
            }

            let xml = fs::read_to_string(&path).unwrap_or_default();
            if let Some(error) = line_context_error(&xml, &args, false) {
                return line_error_response(id, error);
            }
            let include_notes = args
                .get("includeNotes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let (text, extraction_method) =
                if let Some(line_num) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                    let before = args
                        .get("contextBefore")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(
                            args.get("contextLines")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(10),
                        ) as usize;
                    let after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(100),
                    ) as usize;
                    let context_text = buddha_core::extract_xml_around_line_asymmetric(
                        &xml,
                        line_num as usize,
                        before,
                        after,
                    );
                    (
                        context_text,
                        format!("line-context-{}-{}-{}", line_num, before, after),
                    )
                } else if let Some(hq) = args.get("headQuery").and_then(|v| v.as_str()) {
                    (
                        extract_section_by_head(&xml, None, Some(hq), include_notes)
                            .unwrap_or_else(|| extract_text_opts(&xml, include_notes)),
                        "head-query".to_string(),
                    )
                } else if let Some(hi) = args.get("headIndex").and_then(|v| v.as_u64()) {
                    (
                        extract_section_by_head(&xml, Some(hi as usize), None, include_notes)
                            .unwrap_or_else(|| extract_text_opts(&xml, include_notes)),
                        "head-index".to_string(),
                    )
                } else {
                    (extract_text_opts(&xml, include_notes), "full".to_string())
                };

            if let Some(error) = empty_line_context_error(&text, &extraction_method, false) {
                return line_error_response(id, error);
            }
            let full_flag = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut sliced = if full_flag {
                text.clone()
            } else {
                slice_text(&text, &args)
            };

            let mut highlight_count = 0usize;
            let mut highlight_positions: Vec<serde_json::Value> = Vec::new();
            if let Some(hpat) = args.get("highlight").and_then(|v| v.as_str()) {
                let use_re = args
                    .get("highlightRegex")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let hpre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(">>> ");
                let hsuf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(" <<<");
                let original = sliced.clone();
                if use_re {
                    if let Ok(re) = regex::Regex::new(hpat) {
                        for m in re.find_iter(&original) {
                            let sb = m.start();
                            let eb = m.end();
                            let sc = original[..sb].chars().count();
                            let ec = sc + original[sb..eb].chars().count();
                            highlight_positions.push(json!({"startChar": sc, "endChar": ec}));
                        }
                        let rep = re.replace_all(&sliced, |caps: &regex::Captures| {
                            highlight_count += 1;
                            format!("{}{}{}", hpre, &caps[0], hsuf)
                        });
                        sliced = rep.into_owned();
                    }
                } else if !hpat.is_empty() {
                    let (decorated, count, positions) =
                        buddha_core::text_utils::highlight_text(&sliced, hpat, false, hpre, hsuf);
                    sliced = decorated;
                    highlight_count = count;
                    highlight_positions = positions
                        .into_iter()
                        .map(|p| json!({"startChar": p.start_char, "endChar": p.end_char}))
                        .collect();
                }
            }

            let heads = list_heads_generic(&xml);
            let headings_limit = args
                .get("headingsLimit")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let (total_chars, returned_start, returned_end, truncated) =
                fetch_page_bounds(&text, &args, full_flag, usize::MAX);
            let mut meta = json!({
                "totalLength": total_chars,
                "returnedStart": returned_start,
                "returnedEnd": returned_end,
                "truncated": truncated,
                "sourcePath": path.to_string_lossy(),
                "extractionMethod": extraction_method,
                "headingsTotal": heads.len(),
                "headingsPreview": heads.into_iter().take(headings_limit).collect::<Vec<_>>(),
                "matchedId": matched_id,
                "matchedTitle": matched_title,
                "matchedScore": matched_score,
                "highlighted": if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions": if !highlight_positions.is_empty() { Some(highlight_positions) } else { None::<Vec<serde_json::Value>> },
            });
            let (citation, source_url) = local_source_link("sarit", matched_id.as_deref(), &path);
            if let Some(c) = citation {
                meta["citation"] = json!(c);
            }
            if let Some(u) = source_url {
                meta["sourceUrl"] = json!(u);
            }
            if let Some(ns) = fetch_next_start_char(&text, &args, full_flag, usize::MAX) {
                meta["nextStartChar"] = json!(ns);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "sarit_search" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;

            let results = sarit_grep(&sarit_root(), &q, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);

            let mut summary = format!(
                "Found {} files with matches for '{}':\n\n",
                results.len(),
                q_raw
            );
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                summary.push_str(&format!(
                    "   {} matches, {}\n",
                    result.total_matches,
                    result
                        .fetch_hints
                        .total_content_size
                        .as_deref()
                        .unwrap_or("unknown size")
                ));
                for (j, m) in result.matches.iter().enumerate().take(2) {
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        m.line_number
                            .map(|line| format!("line {}", line))
                            .unwrap_or_else(|| "location unknown".to_string()),
                        search_snippet(&m.context)
                            .chars()
                            .take(100)
                            .collect::<String>()
                    ));
                }
                if result.matches.len() > 2 {
                    summary.push_str(&format!(
                        "   ... and {} more matches\n",
                        result.matches.len() - 2
                    ));
                }
                summary.push('\n');
            }

            // lightweight next-call hints
            let hint_top = std::env::var("BUDDHA_MCP_SUGGEST_TOP")
                .or_else(|_| std::env::var("DAIZO_MCP_SUGGEST_TOP"))
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
            let hl_regex = buddha_core::text_utils::indic_query_is_regex(q_raw) || (q != q_raw);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            for r in results.iter().take(hint_top) {
                if let Some(m) = r.matches.first() {
                    if let Some(ln) = m.line_number {
                        fetch_suggestions.push(json!({
                            "tool": "sarit_fetch",
                            "args": {"id": r.file_id, "lineNumber": ln, "contextBefore": 2, "contextAfter": 5, "highlight": q, "highlightRegex": hl_regex},
                            "mode": "low-cost"
                        }));
                    }
                }
            }
            let mut meta = json!({
                "searchPattern": q,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results,
                "hint": "Use sarit_fetch (id + lineNumber) for low-cost context; sarit_pipeline with autoFetch=false to summarize",
                "fetchSuggestions": fetch_suggestions
            });
            meta["pipelineHint"] = json!({
                "tool": "sarit_pipeline",
                "args": {"query": q, "autoFetch": false, "maxResults": 5, "maxMatchesPerFile": 1, "includeMatchLine": true }
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "sarit_pipeline" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let context_before = args
                .get("contextBefore")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as usize;
            let context_after = args
                .get("contextAfter")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let include_match_line = args
                .get("includeMatchLine")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let results = sarit_grep(&sarit_root(), &q, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            let mut content_items: Vec<serde_json::Value> = Vec::new();
            let mut meta = json!({ "searchPattern": q, "totalFiles": results.len(), "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results });
            let summary = format!("Found {} files with matches for '{}'", results.len(), q_raw);
            content_items.push(json!({"type":"text","text": summary}));
            let force_no_auto = std::env::var("BUDDHA_FORCE_NO_AUTO")
                .or_else(|_| std::env::var("DAIZO_FORCE_NO_AUTO"))
                .ok()
                .as_deref()
                == Some("1");
            let mut auto_fetch = args
                .get("autoFetch")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if force_no_auto && auto_fetch {
                auto_fetch = false;
                meta["autoFetchOverridden"] = json!(true);
            }
            if auto_fetch {
                let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
                let include_notes = args
                    .get("includeNotes")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let tf = args
                    .get("autoFetchFiles")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1) as usize;
                let tf = tf.min(results.len());
                let mut fetched: Vec<serde_json::Value> = Vec::new();
                let hl_pre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_HL_PREFIX").ok())
                    .or_else(|| std::env::var("DAIZO_HL_PREFIX").ok())
                    .unwrap_or_else(|| ">>> ".to_string());
                let hl_suf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_HL_SUFFIX").ok())
                    .or_else(|| std::env::var("DAIZO_HL_SUFFIX").ok())
                    .unwrap_or_else(|| " <<<".to_string());
                let sn_pre = args
                    .get("snippetPrefix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_SNIPPET_PREFIX").ok())
                    .or_else(|| std::env::var("DAIZO_SNIPPET_PREFIX").ok())
                    .unwrap_or_else(|| ">>> ".to_string());
                let sn_suf = args
                    .get("snippetSuffix")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| std::env::var("BUDDHA_SNIPPET_SUFFIX").ok())
                    .or_else(|| std::env::var("DAIZO_SNIPPET_SUFFIX").ok())
                    .unwrap_or_else(|| "".to_string());
                for r in results.iter().take(tf) {
                    let per_file_limit = args
                        .get("autoFetchMatches")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(max_matches_per_file as u64)
                        as usize;
                    let xml = fs::read_to_string(&r.file_path).unwrap_or_default();
                    if full {
                        let text = extract_text_opts(&xml, include_notes);
                        content_items.push(json!({"type":"text","text": text}));
                        fetched.push(json!({"id": r.file_id, "full": true}));
                    } else {
                        let mut combined = String::new();
                        let mut highlight_counts: Vec<usize> = Vec::new();
                        let mut file_highlights: Vec<serde_json::Value> = Vec::new();
                        for m in r.matches.iter().take(per_file_limit) {
                            if let Some(ln) = m.line_number {
                                let mut ctx = buddha_core::extract_xml_around_line_asymmetric(
                                    &xml,
                                    ln,
                                    context_before,
                                    context_after,
                                );
                                let mut chigh: Vec<serde_json::Value> = Vec::new();
                                if let Some(pat) = args.get("highlight").and_then(|v| v.as_str()) {
                                    let explicit_regex = args
                                        .get("highlightRegex")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false);
                                    let hlr = true;
                                    let pat = if explicit_regex {
                                        pat.to_owned()
                                    } else {
                                        buddha_core::text_utils::indic_query_pattern(
                                            pat,
                                            args.get("loose")
                                                .and_then(|v| v.as_bool())
                                                .unwrap_or(false),
                                        )
                                    };
                                    if hlr {
                                        if let Ok(re) = regex::Regex::new(&pat) {
                                            for mm in re.find_iter(&ctx) {
                                                let sb = mm.start();
                                                let eb = mm.end();
                                                let sc = ctx[..sb].chars().count();
                                                let ec = sc + ctx[sb..eb].chars().count();
                                                chigh.push(json!({"startChar": sc, "endChar": ec}));
                                            }
                                            let mut ct = 0usize;
                                            let rep =
                                                re.replace_all(&ctx, |caps: &regex::Captures| {
                                                    ct += 1;
                                                    format!("{}{}{}", hl_pre, &caps[0], hl_suf)
                                                });
                                            ctx = rep.into_owned();
                                            highlight_counts.push(ct);
                                        }
                                    } else if !pat.is_empty() {
                                        let mut i = 0usize;
                                        while let Some(pos) = ctx[i..].find(&pat) {
                                            let abs = i + pos;
                                            let sc = ctx[..abs].chars().count();
                                            let ec = sc + pat.chars().count();
                                            chigh.push(json!({"startChar": sc, "endChar": ec}));
                                            i = abs + pat.len();
                                        }
                                        let mut out = String::with_capacity(ctx.len());
                                        let mut j = 0usize;
                                        let mut ct = 0usize;
                                        while let Some(pos) = ctx[j..].find(&pat) {
                                            let abs = j + pos;
                                            out.push_str(&ctx[j..abs]);
                                            out.push_str(&hl_pre);
                                            out.push_str(&pat);
                                            out.push_str(&hl_suf);
                                            j = abs + pat.len();
                                            ct += 1;
                                        }
                                        out.push_str(&ctx[j..]);
                                        ctx = out;
                                        highlight_counts.push(ct);
                                    }
                                }
                                if args
                                    .get("includeHighlightSnippet")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(true)
                                {
                                    let min_len = args
                                        .get("minSnippetLen")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0)
                                        as usize;
                                    let snip = ctx
                                        .chars()
                                        .take(std::cmp::max(min_len, 120))
                                        .collect::<String>();
                                    combined.push_str(&format!("{}{}{}\n", &sn_pre, snip, &sn_suf));
                                } else {
                                    combined.push_str(&format!(
                                        "# {}{}\n\n{}",
                                        r.file_id,
                                        if include_match_line {
                                            format!(" (line {})", ln)
                                        } else {
                                            String::new()
                                        },
                                        ctx
                                    ));
                                }
                                file_highlights.push(json!(chigh));
                            }
                        }
                        if !combined.is_empty() {
                            content_items.push(json!({"type":"text","text": combined}));
                            let mut fobj = json!({"id": r.file_id, "full": false, "contextBefore": context_before, "contextAfter": context_after, "includeMatchLine": include_match_line});
                            if highlight_counts.iter().any(|&c| c > 0) {
                                fobj["highlightCounts"] = json!(highlight_counts);
                            }
                            fobj["highlightPositions"] = json!(file_highlights);
                            fetched.push(fobj);
                        }
                    }
                }
                if !fetched.is_empty() {
                    meta["autoFetched"] = json!(fetched);
                }
            }
            if content_items.len() > 1 {
                let mut joined = String::new();
                for item in content_items.iter() {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        if !joined.is_empty() {
                            joined.push_str("\n\n");
                        }
                        joined.push_str(t);
                    }
                }
                content_items = vec![json!({"type":"text","text": joined})];
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": content_items, "_meta": meta }});
        }
        "research_title_search" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let col = args
                .get("collection")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_research_index();
            let filtered: Vec<IndexEntry>;
            let slice: &[IndexEntry] = if let Some(col_name) = col {
                filtered = idx
                    .iter()
                    .filter(|e| {
                        e.meta
                            .as_ref()
                            .and_then(|m| m.get("collection"))
                            .is_some_and(|c| c.eq_ignore_ascii_case(col_name))
                    })
                    .cloned()
                    .collect();
                &filtered
            } else {
                idx.as_slice()
            };
            let hits = best_match_research(slice, &q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| format!("{}. {}  {}", i + 1, h.entry.id, h.entry.title))
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits
                .iter()
                .map(|h| {
                    json!({
                        "id": h.entry.id,
                        "title": h.entry.title,
                        "path": h.entry.path,
                        "score": h.score,
                        "meta": h.entry.meta
                    })
                })
                .collect();
            let meta = json!({ "count": results.len(), "results": results });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "research_fetch" => {
            let mut matched_id: Option<String> = None;
            let mut matched_title: Option<String> = None;
            let mut matched_score: Option<f32> = None;
            let mut path: PathBuf = PathBuf::new();

            if let Some(id_str) = args.get("id").and_then(|v| v.as_str()) {
                if let Some(p) = resolve_research_path_direct(id_str) {
                    matched_id = Some(buddha_core::research_id_for_path(&research_root(), &p));
                    path = p.clone();
                    if let Some(idx) = RESEARCH_INDEX_CACHE.get() {
                        if let Some(e) = idx.iter().find(|e| Path::new(&e.path) == &p) {
                            matched_title = Some(e.title.clone());
                        }
                    }
                } else {
                    let idx = load_or_build_research_index();
                    if let Some(p) = resolve_research_by_id(&idx, id_str) {
                        matched_id = Some(buddha_core::research_id_for_path(&research_root(), &p));
                        if let Some(e) = idx.iter().find(|e| Path::new(&e.path) == &p) {
                            matched_title = Some(e.title.clone());
                        }
                        path = p;
                    }
                }
            } else if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                let idx = load_or_build_research_index();
                if let Some(hit) = best_match_research(idx, q, 1).into_iter().next() {
                    matched_title = Some(hit.entry.title.clone());
                    matched_score = Some(hit.score);
                    matched_id = Some(hit.entry.id.clone());
                    path = PathBuf::from(&hit.entry.path);
                }
            }

            if path.as_os_str().is_empty() {
                let q = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("query").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let idx = load_or_build_research_index();
                let candidates =
                    fetch_candidates_from_hits("research", &best_match_research(idx, &q, 3), false);
                return json!({"jsonrpc":"2.0","id": id, "result": fetch_not_found_response("research", &q, candidates)});
            }

            let bytes = fs::read(&path).unwrap_or_default();
            let xml = decode_xml_bytes(&bytes);
            if let Some(error) = line_context_error(&xml, &args, false) {
                return line_error_response(id, error);
            }
            let include_notes = args
                .get("includeNotes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_xml = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("xml"))
                .unwrap_or(false);

            let (text, extraction_method) =
                if let Some(line_num) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                    let before = args
                        .get("contextBefore")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(
                            args.get("contextLines")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(10),
                        ) as usize;
                    let after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(100),
                    ) as usize;
                    let context_text = if is_xml {
                        buddha_core::extract_xml_around_line_asymmetric(
                            &xml,
                            line_num as usize,
                            before,
                            after,
                        )
                    } else {
                        extract_text_around_line_asymmetric(&xml, line_num as usize, before, after)
                    };
                    (
                        context_text,
                        format!("line-context-{}-{}-{}", line_num, before, after),
                    )
                } else if is_xml {
                    (
                        extract_text_opts(&xml, include_notes),
                        "full-xml".to_string(),
                    )
                } else {
                    (xml.clone(), "full-txt".to_string())
                };

            if let Some(error) = empty_line_context_error(&text, &extraction_method, false) {
                return line_error_response(id, error);
            }
            let full_flag = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut sliced = if full_flag {
                text.clone()
            } else {
                slice_text(&text, &args)
            };

            let mut highlight_count = 0usize;
            let mut highlight_positions: Vec<serde_json::Value> = Vec::new();
            if let Some(hpat) = args.get("highlight").and_then(|v| v.as_str()) {
                let use_re = args
                    .get("highlightRegex")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let hpre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(">>> ");
                let hsuf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(" <<<");
                let (decorated, count, positions) =
                    buddha_core::text_utils::highlight_text(&sliced, hpat, use_re, hpre, hsuf);
                sliced = decorated;
                highlight_count = count;
                highlight_positions = positions
                    .into_iter()
                    .map(|p| json!({"startChar": p.start_char, "endChar": p.end_char}))
                    .collect();
            }

            let heads = if is_xml {
                list_heads_generic(&xml)
            } else {
                Vec::new()
            };
            let headings_limit = args
                .get("headingsLimit")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let (total_chars, returned_start, returned_end, truncated) =
                fetch_page_bounds(&text, &args, full_flag, usize::MAX);
            let mut meta = json!({
                "totalLength": total_chars,
                "returnedStart": returned_start,
                "returnedEnd": returned_end,
                "truncated": truncated,
                "sourcePath": path.to_string_lossy(),
                "extractionMethod": extraction_method,
                "headingsTotal": heads.len(),
                "headingsPreview": heads.into_iter().take(headings_limit).collect::<Vec<_>>(),
                "matchedId": matched_id,
                "matchedTitle": matched_title,
                "matchedScore": matched_score,
                "highlighted": if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions": if !highlight_positions.is_empty() { Some(highlight_positions) } else { None::<Vec<serde_json::Value>> },
            });
            let (citation, source_url) =
                local_source_link("research", matched_id.as_deref(), &path);
            if let Some(c) = citation {
                meta["citation"] = json!(c);
            }
            if let Some(u) = source_url {
                meta["sourceUrl"] = json!(u);
            }
            if let Some(ns) = fetch_next_start_char(&text, &args, full_flag, usize::MAX) {
                meta["nextStartChar"] = json!(ns);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "research_search" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let col = args.get("collection").and_then(|v| v.as_str());
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;

            let results =
                research_grep(&research_root(), &q, col, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);

            let mut summary = format!(
                "Found {} files with matches for '{}':\n\n",
                results.len(),
                q_raw
            );
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                summary.push_str(&format!(
                    "   {} matches, {}\n",
                    result.total_matches,
                    result
                        .fetch_hints
                        .total_content_size
                        .as_deref()
                        .unwrap_or("unknown size")
                ));
                for (j, m) in result.matches.iter().enumerate().take(2) {
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        m.line_number
                            .map(|line| format!("line {}", line))
                            .unwrap_or_else(|| "location unknown".to_string()),
                        search_snippet(&m.context)
                            .chars()
                            .take(100)
                            .collect::<String>()
                    ));
                }
                if result.matches.len() > 2 {
                    summary.push_str(&format!(
                        "   ... and {} more matches\n",
                        result.matches.len() - 2
                    ));
                }
                summary.push('\n');
            }
            let hl_regex = buddha_core::text_utils::indic_query_is_regex(q_raw) || (q != q_raw);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            if let Some(r) = results.first() {
                if let Some(m) = r.matches.first() {
                    if let Some(ln) = m.line_number {
                        fetch_suggestions.push(json!({
                            "tool": "research_fetch",
                            "args": {"id": r.file_id, "lineNumber": ln, "contextBefore": 2, "contextAfter": 5, "highlight": q, "highlightRegex": hl_regex},
                            "mode": "low-cost"
                        }));
                    }
                }
            }
            let meta = json!({
                "searchPattern": q,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results,
                "hint": "Use research_fetch (id + lineNumber) for low-cost context",
                "fetchSuggestions": fetch_suggestions
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "muktabodha_title_search" => {
            let q = args
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let idx = load_or_build_muktabodha_index();
            let hits = best_match_muktabodha(idx, &q, limit);
            let summary = hits
                .iter()
                .enumerate()
                .map(|(i, h)| format!("{}. {}  {}", i + 1, h.entry.id, h.entry.title))
                .collect::<Vec<_>>()
                .join("\n");
            let results: Vec<_> = hits
                .iter()
                .map(|h| {
                    json!({
                        "id": h.entry.id,
                        "title": h.entry.title,
                        "path": h.entry.path,
                        "score": h.score,
                        "meta": h.entry.meta
                    })
                })
                .collect();
            let meta = json!({ "count": results.len(), "results": results });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary }], "_meta": meta }});
        }
        "muktabodha_fetch" => {
            let mut matched_id: Option<String> = None;
            let mut matched_title: Option<String> = None;
            let mut matched_score: Option<f32> = None;
            let mut path: PathBuf = PathBuf::new();

            if let Some(id_str) = args.get("id").and_then(|v| v.as_str()) {
                if let Some(p) = resolve_muktabodha_path_direct(id_str) {
                    path = p.clone();
                    matched_id = Some(id_str.to_string());
                    if let Some(idx) = MUKTABODHA_INDEX_CACHE.get() {
                        if let Some(e) = idx.iter().find(|e| Path::new(&e.path) == &p) {
                            matched_title = Some(e.title.clone());
                        }
                    }
                } else {
                    let idx = load_or_build_muktabodha_index();
                    if let Some(p) = resolve_muktabodha_by_id(&idx, id_str) {
                        matched_id = Some(
                            Path::new(&p)
                                .file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_else(|| id_str.to_string()),
                        );
                        if let Some(e) = idx.iter().find(|e| Path::new(&e.path) == &p) {
                            matched_title = Some(e.title.clone());
                        }
                        path = p;
                    }
                }
            } else if let Some(q) = args.get("query").and_then(|v| v.as_str()) {
                let idx = load_or_build_muktabodha_index();
                if let Some(hit) = best_match_muktabodha(idx, q, 1).into_iter().next() {
                    matched_title = Some(hit.entry.title.clone());
                    matched_score = Some(hit.score);
                    matched_id = Some(hit.entry.id.clone());
                    path = PathBuf::from(&hit.entry.path);
                }
            }

            if path.as_os_str().is_empty() {
                // 自己修復可能な not-found: 近傍タイトルを候補として返す（失敗分岐でのみ index ロード）。
                let q = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .or_else(|| args.get("query").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                let idx = load_or_build_muktabodha_index();
                let candidates = fetch_candidates_from_hits(
                    "muktabodha",
                    &best_match_muktabodha(idx, &q, 3),
                    false,
                );
                return json!({"jsonrpc":"2.0","id": id, "result": fetch_not_found_response("muktabodha", &q, candidates)});
            }

            let bytes = fs::read(&path).unwrap_or_default();
            let xml = decode_xml_bytes(&bytes);
            if let Some(error) = line_context_error(&xml, &args, false) {
                return line_error_response(id, error);
            }
            let include_notes = args
                .get("includeNotes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_xml = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("xml"))
                .unwrap_or(false);

            let (text, extraction_method) =
                if let Some(line_num) = args.get("lineNumber").and_then(|v| v.as_u64()) {
                    let before = args
                        .get("contextBefore")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(
                            args.get("contextLines")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(10),
                        ) as usize;
                    let after = args.get("contextAfter").and_then(|v| v.as_u64()).unwrap_or(
                        args.get("contextLines")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(100),
                    ) as usize;
                    let context_text = buddha_core::extract_xml_around_line_asymmetric(
                        &xml,
                        line_num as usize,
                        before,
                        after,
                    );
                    (
                        context_text,
                        format!("line-context-{}-{}-{}", line_num, before, after),
                    )
                } else if is_xml {
                    (
                        extract_text_opts(&xml, include_notes),
                        "full-xml".to_string(),
                    )
                } else {
                    (xml.clone(), "full-txt".to_string())
                };

            if let Some(error) = empty_line_context_error(&text, &extraction_method, false) {
                return line_error_response(id, error);
            }
            let full_flag = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut sliced = if full_flag {
                text.clone()
            } else {
                slice_text(&text, &args)
            };

            let mut highlight_count = 0usize;
            let mut highlight_positions: Vec<serde_json::Value> = Vec::new();
            if let Some(hpat) = args.get("highlight").and_then(|v| v.as_str()) {
                let use_re = args
                    .get("highlightRegex")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let hpre = args
                    .get("highlightPrefix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(">>> ");
                let hsuf = args
                    .get("highlightSuffix")
                    .and_then(|v| v.as_str())
                    .unwrap_or(" <<<");
                let (decorated, count, positions) =
                    buddha_core::text_utils::highlight_text(&sliced, hpat, use_re, hpre, hsuf);
                sliced = decorated;
                highlight_count = count;
                highlight_positions = positions
                    .into_iter()
                    .map(|p| json!({"startChar": p.start_char, "endChar": p.end_char}))
                    .collect();
            }

            let heads = if is_xml {
                list_heads_generic(&xml)
            } else {
                Vec::new()
            };
            let headings_limit = args
                .get("headingsLimit")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let (total_chars, returned_start, returned_end, truncated) =
                fetch_page_bounds(&text, &args, full_flag, usize::MAX);
            let mut meta = json!({
                "totalLength": total_chars,
                "returnedStart": returned_start,
                "returnedEnd": returned_end,
                "truncated": truncated,
                "sourcePath": path.to_string_lossy(),
                "extractionMethod": extraction_method,
                "headingsTotal": heads.len(),
                "headingsPreview": heads.into_iter().take(headings_limit).collect::<Vec<_>>(),
                "matchedId": matched_id,
                "matchedTitle": matched_title,
                "matchedScore": matched_score,
                "highlighted": if highlight_count > 0 { Some(highlight_count) } else { None::<usize> },
                "highlightPositions": if !highlight_positions.is_empty() { Some(highlight_positions) } else { None::<Vec<serde_json::Value>> },
            });
            let (citation, source_url) =
                local_source_link("muktabodha", matched_id.as_deref(), &path);
            if let Some(c) = citation {
                meta["citation"] = json!(c);
            }
            if let Some(u) = source_url {
                meta["sourceUrl"] = json!(u);
            }
            if let Some(ns) = fetch_next_start_char(&text, &args, full_flag, usize::MAX) {
                meta["nextStartChar"] = json!(ns);
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": sliced}], "_meta": meta }});
        }
        "muktabodha_search" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;

            let results = muktabodha_grep(&muktabodha_root(), &q, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);

            let mut summary = format!(
                "Found {} files with matches for '{}':\n\n",
                results.len(),
                q_raw
            );
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                summary.push_str(&format!(
                    "   {} matches, {}\n",
                    result.total_matches,
                    result
                        .fetch_hints
                        .total_content_size
                        .as_deref()
                        .unwrap_or("unknown size")
                ));
                for (j, m) in result.matches.iter().enumerate().take(2) {
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        m.line_number
                            .map(|line| format!("line {}", line))
                            .unwrap_or_else(|| "location unknown".to_string()),
                        search_snippet(&m.context)
                            .chars()
                            .take(100)
                            .collect::<String>()
                    ));
                }
                if result.matches.len() > 2 {
                    summary.push_str(&format!(
                        "   ... and {} more matches\n",
                        result.matches.len() - 2
                    ));
                }
                summary.push('\n');
            }
            let hl_regex = buddha_core::text_utils::indic_query_is_regex(q_raw) || (q != q_raw);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            if let Some(r) = results.first() {
                if let Some(m) = r.matches.first() {
                    if let Some(ln) = m.line_number {
                        fetch_suggestions.push(json!({
                            "tool": "muktabodha_fetch",
                            "args": {"id": r.file_id, "lineNumber": ln, "contextBefore": 2, "contextAfter": 5, "highlight": q, "highlightRegex": hl_regex},
                            "mode": "low-cost"
                        }));
                    }
                }
            }
            let mut meta = json!({
                "searchPattern": q,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results,
                "hint": "Use muktabodha_fetch (id + lineNumber) for low-cost context; muktabodha_pipeline with autoFetch=false to summarize",
                "fetchSuggestions": fetch_suggestions
            });
            meta["pipelineHint"] = json!({
                "tool": "muktabodha_pipeline",
                "args": {"query": q, "autoFetch": false, "maxResults": 5, "maxMatchesPerFile": 1, "includeMatchLine": true }
            });
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        "muktabodha_pipeline" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let context_before = args
                .get("contextBefore")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as usize;
            let context_after = args
                .get("contextAfter")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let include_match_line = args
                .get("includeMatchLine")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let results = muktabodha_grep(&muktabodha_root(), &q, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);
            let mut content_items: Vec<serde_json::Value> = Vec::new();
            let mut meta = json!({ "searchPattern": q, "totalFiles": results.len(), "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results });
            let summary = format!("Found {} files with matches for '{}'", results.len(), q);
            content_items.push(json!({"type":"text","text": summary}));

            let force_no_auto = std::env::var("BUDDHA_FORCE_NO_AUTO")
                .or_else(|_| std::env::var("DAIZO_FORCE_NO_AUTO"))
                .ok()
                .as_deref()
                == Some("1");
            let mut auto_fetch = args
                .get("autoFetch")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if force_no_auto && auto_fetch {
                auto_fetch = false;
                meta["autoFetchOverridden"] = json!(true);
            }
            if auto_fetch {
                let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
                let include_notes = args
                    .get("includeNotes")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let tf = args
                    .get("autoFetchFiles")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1) as usize;
                let tf = tf.min(results.len());
                let mut fetched: Vec<serde_json::Value> = Vec::new();
                for r in results.iter().take(tf) {
                    let per_file_limit = args
                        .get("autoFetchMatches")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(max_matches_per_file as u64)
                        as usize;
                    let bytes = fs::read(&r.file_path).unwrap_or_default();
                    let xml = decode_xml_bytes(&bytes);
                    let is_xml = r.file_path.to_lowercase().ends_with(".xml");
                    if full {
                        let text = if is_xml {
                            extract_text_opts(&xml, include_notes)
                        } else {
                            xml.clone()
                        };
                        content_items.push(json!({"type":"text","text": text}));
                        fetched.push(json!({"id": r.file_id, "full": true}));
                    } else {
                        let mut combined = String::new();
                        for m in r.matches.iter().take(per_file_limit) {
                            if let Some(ln) = m.line_number {
                                let ctx = buddha_core::extract_xml_around_line_asymmetric(
                                    &xml,
                                    ln,
                                    context_before,
                                    context_after,
                                );
                                if !combined.is_empty() {
                                    combined.push_str("\n\n---\n\n");
                                }
                                combined.push_str(&format!(
                                    "# {}{}\n\n{}",
                                    r.file_id,
                                    if include_match_line {
                                        format!(" (line {})", ln)
                                    } else {
                                        String::new()
                                    },
                                    ctx
                                ));
                            }
                        }
                        if !combined.is_empty() {
                            content_items.push(json!({"type":"text","text": combined}));
                            fetched.push(json!({"id": r.file_id, "full": false}));
                        }
                    }
                }
                if !fetched.is_empty() {
                    meta["autoFetched"] = json!(fetched);
                }
            }

            if content_items.len() > 1 {
                let mut joined = String::new();
                for item in content_items.iter() {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        if !joined.is_empty() {
                            joined.push_str("\n\n");
                        }
                        joined.push_str(t);
                    }
                }
                content_items = vec![json!({"type":"text","text": joined})];
            }
            return json!({"jsonrpc":"2.0","id": id, "result": { "content": content_items, "_meta": meta }});
        }
        "tipitaka_search" => {
            let q_raw = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let q = buddha_core::text_utils::indic_query_pattern(
                q_raw,
                args.get("loose").and_then(|v| v.as_bool()).unwrap_or(false),
            );
            let max_results = args
                .get("maxResults")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_matches_per_file = args
                .get("maxMatchesPerFile")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as usize;

            let results = tipitaka_grep(&tipitaka_root(), &q, usize::MAX, max_matches_per_file);
            let offset = args
                .get("offset")
                .or_else(|| args.get("offs"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let (results, total_matched) =
                buddha_core::paginate_grep_results(results, offset, max_results);

            let mut summary = format!(
                "Found {} files with matches for '{}':\n\n",
                results.len(),
                q_raw
            );
            for (i, result) in results.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. {} ({})\n",
                    i + 1,
                    result.title,
                    result.file_id
                ));
                summary.push_str(&format!(
                    "   {} matches, {}\n",
                    result.total_matches,
                    result
                        .fetch_hints
                        .total_content_size
                        .as_deref()
                        .unwrap_or("unknown size")
                ));

                for (j, m) in result.matches.iter().enumerate().take(2) {
                    summary.push_str(&format!(
                        "   Match {} ({}): ...{}...\n",
                        j + 1,
                        m.line_number
                            .map(|line| format!("line {}", line))
                            .unwrap_or_else(|| "location unknown".to_string()),
                        search_snippet(&m.context)
                            .chars()
                            .take(100)
                            .collect::<String>()
                    ));
                }
                if result.matches.len() > 2 {
                    summary.push_str(&format!(
                        "   ... and {} more matches\n",
                        result.matches.len() - 2
                    ));
                }

                if !result.fetch_hints.structure_info.is_empty() {
                    summary.push_str(&format!(
                        "   Structure: {}\n",
                        result.fetch_hints.structure_info.join(", ")
                    ));
                }
                summary.push('\n');
            }
            // Lightweight next-call hints for Tipitaka (no pipeline tool)
            let hint_top = hint_top(3);
            let hl_regex = buddha_core::text_utils::indic_query_is_regex(q_raw) || (q != q_raw);
            let mut fetch_suggestions: Vec<serde_json::Value> = Vec::new();
            for r in results.iter().take(hint_top) {
                if let Some(m) = r.matches.first() {
                    if let Some(ln) = m.line_number {
                        fetch_suggestions.push(json!({
                        "tool": "tipitaka_fetch",
                        "args": {"id": r.file_id, "lineNumber": ln, "contextBefore": 2, "contextAfter": 5, "highlight": q, "highlightRegex": hl_regex},
                        "mode": "low-cost"
                    }));
                    }
                }
            }
            let meta = json!({
                "searchPattern": q,
                "totalFiles": results.len(),
                "maxMatchesPerFile": max_matches_per_file, "offset": offset, "totalFilesMatched": total_matched, "results": results,
                "hint": "Use tipitaka_fetch (id + lineNumber) for low-cost context",
                "fetchSuggestions": fetch_suggestions
            });

            return json!({"jsonrpc":"2.0","id": id, "result": { "content": [{"type":"text","text": summary}], "_meta": meta }});
        }
        _ => {
            return json!({
                "jsonrpc":"2.0",
                "id": id,
                "error": {
                    "code": -32602,
                    "message": format!("Unknown tool: {}", name),
                    "data": {"tool": name}
                }
            });
        }
    }
}

// find_tipitaka_content_for_base and find_exact_file_by_name moved to buddha_core::path_resolver

fn cache_path_for(url: &str) -> PathBuf {
    let mut hasher = Sha1::new();
    hasher.update(url.as_bytes());
    let h = hasher.finalize();
    let fname = format!("{:x}.txt", h);
    let dir = cache_dir().join("sat");
    ensure_dir(&dir);
    dir.join(fname)
}

fn decode_xml_bytes(bytes: &[u8]) -> String {
    // BOM-based detection first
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
    // UTF-32 is rare for XML and not supported by encoding_rs helpers; omit.
    // XML declaration sniffing
    let sniff_len = std::cmp::min(512, bytes.len());
    let head = &bytes[..sniff_len];
    if let Some(enc) = sniff_xml_encoding(head) {
        if let Some(encod) = Encoding::for_label(enc.as_bytes()) {
            let (cow, _, _) = encod.decode(bytes);
            return cow.into_owned();
        }
    }
    // UTF-8 or fallback to Windows-1252 with replacements
    match String::from_utf8(bytes.to_vec()) {
        Ok(s) => s,
        Err(_) => {
            let (cow, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
            cow.into_owned()
        }
    }
}

fn sniff_xml_encoding(head: &[u8]) -> Option<String> {
    // crude scan for encoding="..." or encoding='...'
    let lower: Vec<u8> = head.iter().map(|b| b.to_ascii_lowercase()).collect();
    if let Some(pos) = find_subslice(&lower, b"encoding") {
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

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .user_agent("buddha-mcp/0.1 (+https://github.com/sinryo/buddha-cli)")
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(12))
            .build()
            .expect("reqwest client")
    })
}

fn throttle(ms: u64) {
    static LAST: OnceLock<Mutex<Instant>> = OnceLock::new();
    let m = LAST.get_or_init(|| Mutex::new(Instant::now() - Duration::from_millis(ms)));
    let mut last = m.lock().unwrap();
    let elapsed = last.elapsed();
    if elapsed < Duration::from_millis(ms) {
        std::thread::sleep(Duration::from_millis(ms) - elapsed);
    }
    *last = Instant::now();
}

fn http_get_with_retry(url: &str, max_retries: u32) -> Option<String> {
    let client = http_client();
    let mut attempt = 0u32;
    let mut backoff = 500u64; // ms
    loop {
        throttle(500);
        match client.get(url).send() {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    match resp.text() {
                        Ok(t) => return Some(t),
                        Err(_) => {}
                    }
                }
                if status.as_u16() == 429 || status.is_server_error() {
                    // retry
                } else {
                    return None;
                }
            }
            Err(e) => {
                dbg_log(&format!("[http] error attempt={} err={}", attempt + 1, e));
            }
        }
        attempt += 1;
        if attempt > max_retries {
            return None;
        }
        std::thread::sleep(Duration::from_millis(backoff));
        backoff = (backoff.saturating_mul(2)).min(8000);
    }
}

fn tibetan_ewts_converter() -> &'static EwtsConverter {
    static CONV: OnceLock<EwtsConverter> = OnceLock::new();
    CONV.get_or_init(EwtsConverter::create)
}

fn looks_like_ewts(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    // Heuristic: ASCII-only and not just digits/symbols.
    let mut letters = 0usize;
    for ch in t.chars() {
        if !ch.is_ascii() {
            return false;
        }
        if ch.is_ascii_alphabetic() {
            letters += 1;
        }
    }
    letters >= 2
}

fn ewts_to_unicode_best_effort(s: &str) -> Option<String> {
    if !looks_like_ewts(s) {
        return None;
    }
    let conv = tibetan_ewts_converter();
    let out = conv.ewts_to_unicode(s);
    if out.trim().is_empty() || out == s {
        return None;
    }
    Some(out)
}

fn strip_html_mark(s: &str) -> String {
    s.replace("<mark>", "").replace("</mark>", "")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return "".to_string();
    }
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

fn adarshah_build_link(
    kdb: &str,
    sutra: &str,
    pb: &str,
    sutra_type: Option<&str>,
    highlight: &str,
) -> Option<String> {
    let base = "https://online.adarshah.org/index.html";
    let kdb_enc = urlencoding::encode(kdb);
    let sutra_enc = urlencoding::encode(sutra);
    let pb_enc = urlencoding::encode(pb);
    let hl_enc = urlencoding::encode(highlight);
    match sutra_type.unwrap_or("sutra") {
        "voltext" => Some(format!(
            "{base}?kdb={kdb_enc}&voltext={sutra_enc}&page={pb_enc}&highlight={hl_enc}"
        )),
        _ => Some(format!(
            "{base}?kdb={kdb_enc}&sutra={sutra_enc}&page={pb_enc}&highlight={hl_enc}"
        )),
    }
}

fn adarshah_search_fulltext(
    query: &str,
    wildcard: bool,
    limit: usize,
    max_snippet_chars: usize,
) -> Vec<serde_json::Value> {
    // Reverse-engineered from https://online.adarshah.org/js/api.js + token.js
    const API_KEY: &str = "ZTI3Njg0NTNkZDRlMTJjMWUzNGM3MmM5ZGI3ZDUxN2E=";
    const URL: &str =
        "https://api.adarshah.org/plugins/adarshaplugin/file_servlet/search/esSearch?";

    let client = http_client();
    throttle(200);

    let params: Vec<(&str, String)> = vec![
        ("apiKey", API_KEY.to_string()),
        ("token", "".to_string()),
        ("text", query.to_string()),
        (
            "wildcard",
            if wildcard { "true" } else { "false" }.to_string(),
        ),
    ];

    let resp = client.post(URL).form(&params).send();
    let Ok(resp) = resp else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = resp.text() else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
        return Vec::new();
    };

    let mut out: Vec<serde_json::Value> = Vec::new();
    let hits = v
        .get("hits")
        .and_then(|h| h.get("hits"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();

    for h in hits.into_iter().take(limit) {
        let score = h.get("_score").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let fields = h.get("fields").cloned().unwrap_or(json!({}));
        let kdb = fields
            .get("kdb")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let sutra = fields
            .get("sutra")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let pb = fields
            .get("pb")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let sutra_type = fields
            .get("sutraType")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());

        let highlight_obj = h.get("highlight").cloned().unwrap_or(json!({}));
        let mut snippet = String::new();
        if let Some(arr) = highlight_obj.get("text").and_then(|x| x.as_array()) {
            for s in arr.iter().filter_map(|x| x.as_str()) {
                snippet.push_str(s);
            }
        } else if let Some(arr) = highlight_obj.get("textWildcard").and_then(|x| x.as_array()) {
            for s in arr.iter().filter_map(|x| x.as_str()) {
                snippet.push_str(s);
            }
        } else if let Some(s) = highlight_obj.get("text").and_then(|x| x.as_str()) {
            snippet.push_str(s);
        } else if let Some(s) = highlight_obj.get("textWildcard").and_then(|x| x.as_str()) {
            snippet.push_str(s);
        }
        snippet = strip_html_mark(&snippet);
        if max_snippet_chars > 0 && snippet.chars().count() > max_snippet_chars {
            snippet = truncate_chars(&snippet, max_snippet_chars);
        }

        let title = fields
            .get("tname")
            .and_then(|x| x.as_str())
            .or_else(|| fields.get("cname").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();

        let url = if !kdb.is_empty() && !sutra.is_empty() && !pb.is_empty() {
            adarshah_build_link(&kdb, &sutra, &pb, sutra_type.as_deref(), query)
        } else {
            None
        };

        out.push(json!({
            "source": "adarshah",
            "score": score,
            "query": query,
            "title": title,
            "kdb": kdb,
            "sutra": sutra,
            "pb": pb,
            "sutraType": sutra_type,
            "snippet": snippet,
            "url": url
        }));
    }
    out
}

fn buda_norm_id(s: &str) -> String {
    let t = s.trim();
    t.strip_prefix("bdr:").unwrap_or(t).to_string()
}

fn buda_extract_id_from_hit(h: &serde_json::Value) -> Option<String> {
    // Prefer explicit id fields, then routing, then parse from _id.
    let src = h.get("_source")?;
    if let Some(id) = src
        .get("inRootInstance")
        .and_then(|x| x.as_array())
        .and_then(|a| a.first())
        .and_then(|x| x.as_str())
    {
        let idn = buda_norm_id(id);
        if !idn.is_empty() {
            return Some(idn);
        }
    }
    if let Some(r) = h.get("_routing").and_then(|x| x.as_str()) {
        let idn = buda_norm_id(r);
        if !idn.is_empty() {
            return Some(idn);
        }
    }
    if let Some(raw) = h.get("_id").and_then(|x| x.as_str()) {
        // Often looks like: MW3MS701_O3MS701_...
        if let Some(prefix) = raw.split('_').next() {
            let idn = buda_norm_id(prefix);
            if idn.starts_with("MW") && idn.len() >= 4 {
                return Some(idn);
            }
        }
    }
    None
}

fn buda_query_string(q: &str, exact: bool) -> String {
    let t = q.trim();
    if t.is_empty() {
        return "".to_string();
    }
    // query_string syntax: escape backslash and quotes.
    let escaped = t.replace('\\', "\\\\").replace('"', "\\\"");
    if exact {
        format!("\"{}\"", escaped)
    } else {
        escaped
    }
}

fn buda_search_fulltext(
    query: &str,
    exact: bool,
    limit: usize,
    max_snippet_chars: usize,
) -> Vec<serde_json::Value> {
    // BUDA (BDRC) search proxy. Reverse-engineered from library.bdrc.io bundles:
    // POST https://autocomplete.bdrc.io/_msearch with Basic auth + NDJSON body.
    //
    // Notes:
    // - The backend seems to accept query_string queries for Tibetan Unicode.
    // - Returned docs are not raw etext chunks; they often include `comment` (context-ish),
    //   `prefLabel_bo_x_ewts` (title-ish), and `inRootInstance` (work-ish id).
    const URL: &str = "https://autocomplete.bdrc.io/_msearch";
    const AUTH_BASIC: &str = "Basic cHVibGljcXVlcnk6MFZzZzFRdmpMa1RDenZ0bA==";

    let q = query.trim();
    if q.is_empty() || limit == 0 {
        return Vec::new();
    }

    // Use query_string; avoid complicated DSL that sometimes 500s.
    let qsent = buda_query_string(q, exact);
    if qsent.is_empty() {
        return Vec::new();
    }
    let q_obj = json!({
        "size": limit,
        "query": {
            "query_string": { "query": qsent }
        }
    });
    let body = format!(
        "{{}}\n{}\n",
        serde_json::to_string(&q_obj).unwrap_or_else(|_| "{}".to_string())
    );

    let client = http_client();
    throttle(200);
    let resp = client
        .post(URL)
        .header("Authorization", AUTH_BASIC)
        .header("Content-Type", "application/x-ndjson")
        .body(body)
        .send();
    let Ok(resp) = resp else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(text) = resp.text() else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };

    let mut out: Vec<serde_json::Value> = Vec::new();
    let hits = v
        .get("responses")
        .and_then(|r| r.as_array())
        .and_then(|arr| arr.first())
        .and_then(|r0| r0.get("hits"))
        .and_then(|h| h.get("hits"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();

    for h in hits.into_iter().take(limit) {
        let score = h.get("_score").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let src = h.get("_source").cloned().unwrap_or(json!({}));

        let title_ewts = src
            .get("prefLabel_bo_x_ewts")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let title_bo = if title_ewts.is_empty() {
            "".to_string()
        } else {
            tibetan_ewts_converter().ewts_to_unicode(&title_ewts)
        };

        let snippet = src
            .get("comment")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let snippet = if max_snippet_chars > 0 && snippet.chars().count() > max_snippet_chars {
            truncate_chars(&snippet, max_snippet_chars)
        } else {
            snippet
        };

        let root = buda_extract_id_from_hit(&h).unwrap_or_default();

        let url = if !root.is_empty() {
            Some(format!(
                "https://library.bdrc.io/show/bdr:{}",
                urlencoding::encode(&root)
            ))
        } else {
            None
        };

        out.push(json!({
            "source": "buda",
            "score": score,
            "query": q,
            "qSent": qsent,
            "exact": exact,
            "title": if !title_bo.is_empty() { title_bo } else { title_ewts.clone() },
            "title_ewts": if title_ewts.is_empty() { None::<String> } else { Some(title_ewts) },
            "id": root,
            "snippet": snippet,
            "url": url
        }));
    }
    out
}

#[derive(Serialize, Clone)]
struct JozenHit {
    lineno: String,
    title: String,
    author: String,
    snippet: String,
    #[serde(rename = "detailUrl")]
    detail_url: String,
    #[serde(rename = "imageUrl")]
    image_url: String,
}

struct JozenSearchParsed {
    total_count: Option<usize>,
    displayed_count: Option<usize>,
    total_pages: Option<usize>,
    page_size: Option<usize>,
    results: Vec<JozenHit>,
}

struct JozenDetail {
    source_url: String,
    work_header: String,
    textno: Option<String>,
    page_prev: Option<String>,
    page_next: Option<String>,
    line_ids: Vec<String>,
    content: String,
}

fn jozen_cache_path_for(key: &str) -> PathBuf {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    let h = hasher.finalize();
    let fname = format!("{:x}.html", h);
    let dir = cache_dir().join("jozen");
    ensure_dir(&dir);
    dir.join(fname)
}

fn http_post_form_with_retry(
    url: &str,
    params: &[(&str, String)],
    max_retries: u32,
) -> Option<String> {
    let client = http_client();
    let mut attempt = 0u32;
    let mut backoff = 500u64; // ms
    loop {
        throttle(500);
        match client.post(url).form(&params).send() {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    if let Ok(t) = resp.text() {
                        return Some(t);
                    }
                }
                if status.as_u16() == 429 || status.is_server_error() {
                    // retry
                } else {
                    return None;
                }
            }
            Err(e) => {
                dbg_log(&format!(
                    "[http] post error attempt={} err={}",
                    attempt + 1,
                    e
                ));
            }
        }
        attempt += 1;
        if attempt > max_retries {
            return None;
        }
        std::thread::sleep(Duration::from_millis(backoff));
        backoff = (backoff.saturating_mul(2)).min(8000);
    }
}

fn jozen_search_html(query: &str, page: usize) -> Option<String> {
    const URL: &str = "https://jodoshuzensho.jp/jozensearch_post/search/connect_jozen_DB.php";
    let key = format!("POST|{}|keywd={}|page={}", URL, query, page);
    let cpath = jozen_cache_path_for(&key);
    if let Ok(s) = fs::read_to_string(&cpath) {
        return Some(s);
    }
    let params: Vec<(&str, String)> =
        vec![("keywd", query.to_string()), ("page", page.to_string())];
    if let Some(txt) = http_post_form_with_retry(URL, &params, 3) {
        let _ = fs::write(&cpath, &txt);
        return Some(txt);
    }
    None
}

fn jozen_detail_url(lineno: &str) -> String {
    format!(
        "https://jodoshuzensho.jp/jozensearch_post/search/detail.php?lineno={}",
        urlencoding::encode(lineno.trim())
    )
}

fn jozen_image_url(lineno: &str) -> String {
    format!(
        "https://jodoshuzensho.jp/jozensearch_post/search/image.php?lineno={}",
        urlencoding::encode(lineno.trim())
    )
}

fn jozen_detail_html(lineno: &str) -> Option<String> {
    let url = jozen_detail_url(lineno);
    let key = format!("GET|{}", url);
    let cpath = jozen_cache_path_for(&key);
    if let Ok(s) = fs::read_to_string(&cpath) {
        return Some(s);
    }
    if let Some(txt) = http_get_with_retry(&url, 3) {
        let _ = fs::write(&cpath, &txt);
        return Some(txt);
    }
    None
}

fn jozen_join_url(href: &str) -> String {
    let t = href.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.starts_with("http://") || t.starts_with("https://") {
        return t.to_string();
    }
    let base = url::Url::parse("https://jodoshuzensho.jp/jozensearch_post/search/").unwrap();
    base.join(t)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("https://jodoshuzensho.jp/jozensearch_post/search/{}", t))
}

fn jozen_extract_lineno_from_href(href: &str) -> Option<String> {
    let full = jozen_join_url(href);
    if full.is_empty() {
        return None;
    }
    let Ok(u) = url::Url::parse(&full) else {
        return None;
    };
    for (k, v) in u.query_pairs() {
        if k == "lineno" {
            let t = v.trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

fn jozen_html_fragment_to_text_keep_lb(inner_html: &str) -> String {
    static LB_RE: OnceLock<Regex> = OnceLock::new();
    let re = LB_RE.get_or_init(|| Regex::new(r"(?is)<lb[^>]*>").unwrap());
    let replaced = re.replace_all(inner_html, "\n");
    let frag = Html::parse_fragment(replaced.as_ref());
    let t = frag.root_element().text().collect::<Vec<_>>().join("");
    normalize_ws(&t)
}

fn jozen_collect_text_compact(node: &scraper::ElementRef) -> String {
    node.text()
        .collect::<Vec<_>>()
        .join("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

fn jozen_parse_search_html(
    html: &str,
    _query: &str,
    max_results: usize,
    max_snippet_chars: usize,
) -> JozenSearchParsed {
    let dom = Html::parse_document(html);

    let mut total_count: Option<usize> = None;
    let mut displayed_count: Option<usize> = None;
    let mut total_pages: Option<usize> = None;

    if let Ok(sel) = Selector::parse("p.rlt1") {
        if let Some(p) = dom.select(&sel).next() {
            let t = p.text().collect::<Vec<_>>().join("");
            static TOTAL_RE: OnceLock<Regex> = OnceLock::new();
            static DISP_RE: OnceLock<Regex> = OnceLock::new();
            let re_total = TOTAL_RE.get_or_init(|| Regex::new(r"全\s*([0-9,]+)\s*件").unwrap());
            let re_disp = DISP_RE.get_or_init(|| Regex::new(r"([0-9,]+)\s*件を表示").unwrap());
            if let Some(c) = re_total.captures(&t) {
                if let Some(m) = c.get(1) {
                    let n = m.as_str().replace(',', "");
                    total_count = n.parse::<usize>().ok();
                }
            }
            if let Some(c) = re_disp.captures(&t) {
                if let Some(m) = c.get(1) {
                    let n = m.as_str().replace(',', "");
                    displayed_count = n.parse::<usize>().ok();
                }
            }
        }
    }

    if let Ok(sel) = Selector::parse("form[name=lastpage] input[name=page]") {
        if let Some(inp) = dom.select(&sel).next() {
            if let Some(v) = inp.value().attr("value") {
                total_pages = v.trim().parse::<usize>().ok();
            }
        }
    }

    let mut results: Vec<JozenHit> = Vec::new();
    if max_results == 0 {
        return JozenSearchParsed {
            total_count,
            displayed_count,
            total_pages,
            page_size: displayed_count.or(Some(50)),
            results,
        };
    }

    let tr_sel = Selector::parse("table.result_table tr").unwrap();
    let th_sel = Selector::parse("th").unwrap();
    let td_sel = Selector::parse("td").unwrap();
    let a_sel = Selector::parse("a").unwrap();
    for tr in dom.select(&tr_sel) {
        if tr.select(&th_sel).next().is_some() {
            continue;
        }
        let tds: Vec<_> = tr.select(&td_sel).collect();
        if tds.len() < 5 {
            continue;
        }
        let detail_href = tds[0]
            .select(&a_sel)
            .next()
            .and_then(|a| a.value().attr("href"))
            .unwrap_or("")
            .to_string();
        let image_href = tds[1]
            .select(&a_sel)
            .next()
            .and_then(|a| a.value().attr("href"))
            .unwrap_or("")
            .to_string();
        let mut lineno = jozen_collect_text_compact(&tds[0]);
        if lineno.is_empty() {
            lineno = jozen_extract_lineno_from_href(&detail_href).unwrap_or_default();
        }
        let title = jozen_collect_text_compact(&tds[2]);
        let author = jozen_collect_text_compact(&tds[3]);
        let snippet_html = tds[4].inner_html();
        let mut snippet = jozen_html_fragment_to_text_keep_lb(&snippet_html);
        if max_snippet_chars > 0 && snippet.chars().count() > max_snippet_chars {
            snippet = truncate_chars(&snippet, max_snippet_chars);
        }
        let detail_url = if !lineno.is_empty() {
            jozen_detail_url(&lineno)
        } else {
            jozen_join_url(&detail_href)
        };
        let image_url = if !lineno.is_empty() {
            jozen_image_url(&lineno)
        } else {
            jozen_join_url(&image_href)
        };
        results.push(JozenHit {
            lineno,
            title,
            author,
            snippet,
            detail_url,
            image_url,
        });
        if results.len() >= max_results {
            break;
        }
    }

    JozenSearchParsed {
        total_count,
        displayed_count,
        total_pages,
        page_size: displayed_count.or(Some(50)),
        results,
    }
}

fn jozen_is_textno(token: &str) -> bool {
    let b = token.as_bytes();
    if b.len() != 5 {
        return false;
    }
    b[0].is_ascii_alphabetic()
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
}

fn jozen_extract_detail(html: &str, source_url: &str) -> JozenDetail {
    let dom = Html::parse_document(html);

    let mut work_header = String::new();
    if let Ok(sel) = Selector::parse("p.sdt01") {
        if let Some(p) = dom.select(&sel).next() {
            work_header = p.text().collect::<Vec<_>>().join("").trim().to_string();
            if work_header.ends_with("画像") {
                work_header = work_header.trim_end_matches("画像").trim().to_string();
            }
        }
    }

    let textno = work_header.split_whitespace().next().and_then(|t| {
        if jozen_is_textno(t) {
            Some(t.to_string())
        } else {
            None
        }
    });

    let page_prev = Selector::parse("a.tnbn_prev")
        .ok()
        .and_then(|sel| dom.select(&sel).next())
        .and_then(|a| a.value().attr("href"))
        .and_then(jozen_extract_lineno_from_href);
    let page_next = Selector::parse("a.tnbn_next")
        .ok()
        .and_then(|sel| dom.select(&sel).next())
        .and_then(|a| a.value().attr("href"))
        .and_then(jozen_extract_lineno_from_href);

    let mut line_ids: Vec<String> = Vec::new();
    let mut out_lines: Vec<String> = Vec::new();
    let tr_sel = Selector::parse("table.sd_table tr").unwrap();
    let td1_sel = Selector::parse("td.sd_td1").unwrap();
    let td2_sel = Selector::parse("td.sd_td2").unwrap();
    for tr in dom.select(&tr_sel) {
        let Some(td1) = tr.select(&td1_sel).next() else {
            continue;
        };
        let Some(td2) = tr.select(&td2_sel).next() else {
            continue;
        };
        let id = jozen_collect_text_compact(&td1);
        let id = id.trim_end_matches(':').trim().to_string();
        if id.is_empty() {
            continue;
        }
        let text = td2.text().collect::<Vec<_>>().join("").trim().to_string();
        if text.is_empty() {
            continue;
        }
        line_ids.push(id.clone());
        out_lines.push(format!("[{}] {}", id, text));
    }
    let content = normalize_ws(&out_lines.join("\n"));

    JozenDetail {
        source_url: source_url.to_string(),
        work_header,
        textno,
        page_prev,
        page_next,
        line_ids,
        content,
    }
}

fn sat_fetch(url: &str) -> String {
    let cpath = cache_path_for(url);
    if let Ok(s) = fs::read_to_string(&cpath) {
        return s;
    }
    if let Some(txt) = http_get_with_retry(url, 3) {
        let text = extract_sat_text(&txt);
        let _ = fs::write(&cpath, &text);
        return text;
    }
    "".to_string()
}

fn sat_wrap7_build_url(
    q: &str,
    rows: usize,
    offs: usize,
    fields: &str,
    fq: &Vec<String>,
) -> String {
    let mut base = url::Url::parse("https://21dzk.l.u-tokyo.ac.jp/SAT2018/wrap7.php").unwrap();
    base.query_pairs_mut().append_pair("regex", "off");
    // Send the query as-is to wrap7 (caller may include quotes if needed)
    base.query_pairs_mut().append_pair("q", q);
    base.query_pairs_mut()
        .append_pair("rows", &rows.to_string());
    base.query_pairs_mut()
        .append_pair("offs", &offs.to_string());
    base.query_pairs_mut().append_pair("schop", "AND");
    if !fields.trim().is_empty() {
        base.query_pairs_mut().append_pair("fl", fields);
    }
    let joined_fq: Vec<&str> = fq
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !joined_fq.is_empty() {
        base.query_pairs_mut()
            .append_pair("fq", &joined_fq.join(","));
    }
    base.to_string()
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

fn sat_tnumber_from_startid(useid: &str) -> Option<String> {
    // SAT useid/startid examples: "2203A,57,0011a01" -> "T2203A"
    let p0 = useid.split(',').next()?.trim();
    if p0.is_empty() {
        return None;
    }
    Some(format!("T{}", p0))
}

fn sat_wrap7_search_json(
    q: &str,
    rows: usize,
    offs: usize,
    fields: &str,
    fq: &Vec<String>,
) -> Option<serde_json::Value> {
    let url = sat_wrap7_build_url(q, rows, offs, fields, fq);
    let cpath = cache_path_for(&url);
    let body = if let Ok(s) = fs::read_to_string(&cpath) {
        s
    } else {
        if let Some(txt) = http_get_with_retry(&url, 3) {
            let _ = fs::write(&cpath, &txt);
            txt
        } else {
            String::new()
        }
    };
    if body.is_empty() {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(&body).ok()
}

#[cfg(test)]
mod tibetan_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_truncate_chars_unicode() {
        assert_eq!(truncate_chars("abc", 2), "ab");
        assert_eq!(truncate_chars("あいう", 2), "あい");
    }

    #[test]
    fn test_buda_query_string_exact_escapes() {
        assert_eq!(buda_query_string(" foo ", true), "\"foo\"");
        assert_eq!(buda_query_string("a\"b", true), "\"a\\\"b\"");
        assert_eq!(buda_query_string("a\\b", true), "\"a\\\\b\"");
        assert_eq!(buda_query_string("x", false), "x");
    }

    #[test]
    fn test_sat_tnumber_from_startid() {
        assert_eq!(
            sat_tnumber_from_startid("2203A,57,0011a01").as_deref(),
            Some("T2203A")
        );
        assert_eq!(sat_tnumber_from_startid("").as_deref(), None);
        assert_eq!(sat_tnumber_from_startid(",57,0011a01").as_deref(), None);
    }

    #[test]
    fn test_buda_extract_id_from_hit_prefers_in_root_instance() {
        let h = json!({
            "_id": "MW3MS701_O3MS701_foo",
            "_routing": "bdr:MWROUTING",
            "_source": { "inRootInstance": ["bdr:MWINROOT"] }
        });
        assert_eq!(buda_extract_id_from_hit(&h).as_deref(), Some("MWINROOT"));
    }

    #[test]
    fn test_buda_extract_id_from_hit_falls_back_to_routing() {
        let h = json!({
            "_routing": "bdr:MWROUTING",
            "_source": { "inRootInstance": [] }
        });
        assert_eq!(buda_extract_id_from_hit(&h).as_deref(), Some("MWROUTING"));
    }

    #[test]
    fn test_buda_extract_id_from_hit_falls_back_to_id_prefix() {
        let h = json!({
            "_id": "MW3MS701_O3MS701_foo",
            "_source": {}
        });
        assert_eq!(buda_extract_id_from_hit(&h).as_deref(), Some("MW3MS701"));
    }
}

fn sat_detail_build_url(useid: &str) -> String {
    format!(
        "https://21dzk.l.u-tokyo.ac.jp/SAT2018/satdb2018pre.php?mode=detail&ob=1&mode2=2&useid={}",
        urlencoding::encode(useid)
    )
}

fn title_score(title: &str, query: &str) -> f32 {
    let a = normalized(title);
    let b = normalized(query);
    let s_char = jaccard(&a, &b);
    let s_tok = token_jaccard(title, query);
    let mut sc = s_char.max(s_tok);
    if sc < 0.95 && (is_subsequence(&a, &b) || is_subsequence(&b, &a)) {
        sc = sc.max(0.85);
    }
    sc
}

fn sat_pick_best_doc(docs: &[serde_json::Value], query: &str) -> (usize, &'static str, f32) {
    if docs.is_empty() {
        return (0, "noDocs", 0.0);
    }
    let nq = normalized(query);
    let mut best_any: (usize, f32) = (0, -1.0);
    let mut first_body: Option<(usize, f32)> = None;
    let mut first_title_contains: Option<(usize, f32)> = None;
    for (i, d) in docs.iter().enumerate() {
        let title = d.get("fascnm").and_then(|v| v.as_str()).unwrap_or("");
        let sc = title_score(title, query);
        if sc > best_any.1 {
            best_any = (i, sc);
        }
        if nq.is_empty() {
            continue;
        }
        if first_title_contains.is_none() && normalized(title).contains(&nq) {
            // Preserve wrap7 relevance order; avoid picking later titles only because of overlap.
            first_title_contains = Some((i, sc));
        }
        let body = d.get("body").and_then(|v| v.as_str()).unwrap_or("");
        if first_body.is_none() && !body.is_empty() && normalized(body).contains(&nq) {
            first_body = Some((i, sc));
        }
    }

    if let Some((i, sc)) = first_body {
        (i, "bodyContains", sc)
    } else if let Some((i, sc)) = first_title_contains {
        (i, "titleContains", sc)
    } else {
        (best_any.0, "titleScore", best_any.1)
    }
}

fn extract_sat_text(html: &str) -> String {
    let doc = Html::parse_document(html);
    // Prefer SAT detail structure: lines are in span.tx; skip line numbers (.ln) and anchors
    if let Ok(sel) = Selector::parse("span.tx") {
        let mut lines: Vec<String> = Vec::new();
        for node in doc.select(&sel) {
            let t = node.text().collect::<Vec<_>>().join("");
            let t = t.trim();
            if !t.is_empty() {
                lines.push(t.to_string());
            }
        }
        let joined = lines.join("\n");
        let joined = normalize_ws(&joined);
        if joined.len() > 50 {
            return joined;
        }
    }
    // Fallbacks
    let candidates = vec![
        "#text", "#viewer", "#content", "main", ".content", ".article", "#main", "#result",
        "#detail", "#sattext", "pre#text", "pre", ".text", "body",
    ];
    for sel in candidates {
        if let Ok(selector) = Selector::parse(sel) {
            if let Some(node) = doc.select(&selector).next() {
                let t = node.text().collect::<Vec<_>>().join("\n");
                let t = normalize_ws(&t);
                if t.len() > 50 {
                    return t;
                }
            }
        }
    }
    String::new()
}

#[derive(Serialize, Clone)]
struct SatHit {
    title: String,
    url: String,
    startid: String,
    id: Option<String>,
    snippet: String,
}

fn sat_search_results(
    q: &str,
    rows: usize,
    offs: usize,
    exact: bool,
    titles_only: bool,
) -> Option<Vec<SatHit>> {
    // Build JSON API URL
    let mut base = url::Url::parse("https://21dzk.l.u-tokyo.ac.jp/SAT2018/wrap7.php").unwrap();
    base.query_pairs_mut().append_pair("regex", "off");
    let q_param = if exact {
        format!("\"{}\"", q)
    } else {
        q.to_string()
    };
    base.query_pairs_mut().append_pair("q", &q_param);
    base.query_pairs_mut().append_pair("ttype", "undefined");
    base.query_pairs_mut().append_pair("near", "");
    base.query_pairs_mut().append_pair("amb", "undefined");
    // If titles_only, overfetch to improve chance of collecting enough unique titles
    let rows_query = if titles_only {
        std::cmp::max(rows * 5, rows)
    } else {
        rows
    };
    base.query_pairs_mut()
        .append_pair("rows", &rows_query.to_string());
    base.query_pairs_mut()
        .append_pair("offs", &offs.to_string());
    base.query_pairs_mut().append_pair("schop", "AND");
    base.query_pairs_mut().append_pair("fq", "");
    let url = base.to_string();

    // Cache raw JSON text with throttle + retry
    let cpath = cache_path_for(&url);
    let body = if let Ok(s) = fs::read_to_string(&cpath) {
        s
    } else {
        if let Some(txt) = http_get_with_retry(&url, 3) {
            let _ = fs::write(&cpath, &txt);
            txt
        } else {
            String::new()
        }
    };
    if body.is_empty() {
        return None;
    }

    // Parse JSON and format simple text output
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    let docs = v
        .get("response")
        .and_then(|r| r.get("docs"))
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<SatHit> = Vec::new();
    for d in docs.into_iter() {
        let title = d
            .get("fascnm")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let startid = d
            .get("startid")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let detail = format!(
            "https://21dzk.l.u-tokyo.ac.jp/SAT2018/satdb2018pre.php?mode=detail&ob=1&mode2=2&mode4=&useid={}&cpos=undefined&regsw=off&key={}",
            urlencoding::encode(&startid), urlencoding::encode(q)
        );
        let snippet = if titles_only {
            String::new()
        } else {
            d.get("body")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        let id = d.get("id").and_then(|x| x.as_str()).map(|s| s.to_string());
        out.push(SatHit {
            title,
            url: detail,
            startid,
            id,
            snippet,
        });
    }
    if titles_only {
        // Filter by title match against the query (normalized contains), then unique by title
        let nq = normalized(q);
        let mut filtered: Vec<SatHit> = out
            .into_iter()
            .filter(|h| {
                let ht = normalized(&h.title);
                ht.contains(&nq)
            })
            .collect();
        // Unique by title while preserving order
        let mut seen = std::collections::HashSet::new();
        filtered.retain(|h| seen.insert(h.title.clone()));
        let start = std::cmp::min(offs, filtered.len());
        let end = std::cmp::min(start + rows, filtered.len());
        Some(filtered[start..end].to_vec())
    } else {
        // Apply offs/rows on docs
        let start = std::cmp::min(offs, out.len());
        let end = std::cmp::min(start + rows, out.len());
        Some(out[start..end].to_vec())
    }
}

fn section_by_head_bounds(
    xml: &str,
    head_index: Option<usize>,
    head_query: Option<&str>,
) -> Option<(usize, usize)> {
    let re = Regex::new(r"(?is)<head\b[^>]*>(.*?)</head>").ok()?;
    let mut heads: Vec<(usize, usize, String)> = Vec::new();
    for cap in re.captures_iter(xml) {
        let m = cap.get(0).unwrap();
        let text = buddha_core::strip_tags(&cap[1]);
        heads.push((m.start(), m.end(), text));
    }
    if heads.is_empty() {
        return None;
    }
    let idx = if let Some(q) = head_query {
        let ql = q.to_lowercase();
        heads
            .iter()
            .position(|(_, _, t)| t.to_lowercase().contains(&ql))?
    } else {
        head_index?
    };
    let start = heads[idx].1;
    let end = heads
        .get(idx + 1)
        .map(|(s, _, _)| *s)
        .unwrap_or_else(|| xml.len());
    Some((start, end))
}

fn extract_section_by_head(
    xml: &str,
    head_index: Option<usize>,
    head_query: Option<&str>,
    include_notes: bool,
) -> Option<String> {
    let (start, end) = section_by_head_bounds(xml, head_index, head_query)?;
    let sect = &xml[start..end];
    Some(extract_text_opts(sect, include_notes))
}

fn tipitaka_biblio(xml: &str) -> serde_json::Value {
    // 軽量版: <p rend="..."> から見つかった要素だけ返す
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text_start = true;
    reader.config_mut().trim_text_end = true;
    let mut buf = Vec::new();
    let mut in_p = false;
    let mut current_rend: Option<String> = None;
    let mut current_buf = String::new();
    let mut out: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let wanted = [
        "nikaya",
        "title",
        "book",
        "subhead",
        "subsubhead",
        "chapter",
    ];
    let mut count = 0usize;
    let max = 10_000usize;
    let mut seen = 0usize;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Start(e)) | Ok(quick_xml::events::Event::Empty(e)) => {
                let name_owned = e.name().as_ref().to_owned();
                let lname = name_owned
                    .rsplit(|b| *b == b':')
                    .next()
                    .unwrap_or(&name_owned);
                if lname == b"p" {
                    in_p = true;
                    current_buf.clear();
                    current_rend = e
                        .try_get_attribute("rend")
                        .ok()
                        .flatten()
                        .and_then(|a| String::from_utf8(a.value.into_owned()).ok())
                        .map(|s| s.to_ascii_lowercase());
                }
            }
            Ok(quick_xml::events::Event::End(e)) => {
                let name_owned = e.name().as_ref().to_owned();
                let lname = name_owned
                    .rsplit(|b| *b == b':')
                    .next()
                    .unwrap_or(&name_owned);
                if lname == b"p" && in_p {
                    if let Some(r) = current_rend.take() {
                        if wanted.contains(&r.as_str()) {
                            let val = current_buf.trim();
                            if !val.is_empty() {
                                out.entry(r).or_insert_with(|| val.to_string());
                                count = out.len();
                            }
                        }
                    }
                    in_p = false;
                    current_buf.clear();
                }
            }
            Ok(quick_xml::events::Event::Text(t)) => {
                if in_p {
                    if let Ok(tx) = t.decode() {
                        let s = tx.to_string();
                        if !s.trim().is_empty() {
                            current_buf.push_str(&s);
                        }
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
        seen += 1;
        if seen > max || count >= wanted.len() {
            break;
        }
    }
    serde_json::to_value(out).unwrap_or(serde_json::json!({}))
}

fn normalize_ws(s: &str) -> String {
    let mut t = s.replace("\r", "");
    t = t
        .split('\n')
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join("\n");
    while t.contains("\n\n\n") {
        t = t.replace("\n\n\n", "\n\n");
    }
    t
}

#[cfg(test)]
mod tests {
    use super::{
        cbeta_dila_id, cbeta_extract_lb_from_line_near, cbeta_part_arg, fetch_next_start_char,
        fetch_not_found_response, fetch_page_bounds, handle_call, handle_initialize, hint_top_from,
        jozen_extract_detail, jozen_parse_search_html, local_source_link, sat_pick_best_doc,
        should_focus_highlight, slice_text_bounds, spill_large_content_response_to,
    };
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn numbered_missing_id_does_not_suggest_unrelated_titles() {
        let result = fetch_not_found_response(
            "cbeta",
            "T9999",
            vec![json!({"id":"T02n0099","title":"unrelated"})],
        );
        assert_eq!(result["_meta"]["candidates"], json!([]));
        assert!(!result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Nearest candidates"));
    }

    #[test]
    fn metadata_only_work_actions_are_executable_unified_searches() {
        for source in ["shinzen", "shoku_shinzen"] {
            let action =
                super::metadata_only_work_search_action(&format!("{source}_search"), "即身成仏義");
            let mut response = json!({"result":{"content":[],"_meta":{"nextActions":[action]}}});
            crate::unified::rewrite_meta_suggestions(&mut response);
            crate::unified::enrich_tool_response(&mut response, "fetch", &json!({"source":source}));
            let next = &response["result"]["structuredContent"]["nextActions"][0];
            assert_eq!(next["tool"], "search");
            assert_eq!(next["args"]["source"], source);
            assert_eq!(next["args"]["query"], "即身成仏義");
            assert!(
                crate::unified::validate_unified_call(&json!(1), "search", &next["args"]).is_none()
            );
        }
    }

    #[test]
    fn initialize_negotiates_protocol_and_only_advertises_implemented_capabilities() {
        let response = handle_initialize(
            json!(1),
            &json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
        );
        assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
        assert!(response["result"]["capabilities"]["tools"].is_object());
        assert!(response["result"]["capabilities"]
            .get("resources")
            .is_none());
        assert!(response["result"]["capabilities"].get("prompts").is_none());
        assert!(response["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("nextActions"));
        assert!(response["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("retry at most once"));

        let fallback = handle_initialize(json!(2), &json!({"protocolVersion":"2099-01-01"}));
        assert_eq!(fallback["result"]["protocolVersion"], "2025-11-25");
    }

    #[test]
    fn unknown_tool_is_a_protocol_error() {
        let response = handle_call(json!(1), &json!({"name":"no_such_tool","arguments":{}}));
        assert_eq!(response["error"]["code"], -32602);
        assert_eq!(response["error"]["data"]["tool"], "no_such_tool");
        assert!(response.get("result").is_none());
    }

    #[test]
    fn line_context_validation_checks_physical_and_numbered_ranges() {
        let args = json!({"lineNumber": 3});
        let error = super::line_context_error("one\ntwo", &args, false).unwrap();
        assert_eq!(error["code"], "INVALID_ARGUMENT");
        assert!(error["message"].as_str().unwrap().contains("1..=2"));
        let xml = "<TEI><text><lb n=\"0\"/>first<lb n=\"2\"/>second</text></TEI>";
        assert!(super::line_context_error(xml, &json!({"lineNumber":2}), true).is_none());
        assert_eq!(
            super::line_context_error(xml, &args, true).unwrap()["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            super::line_context_error("<TEI/>", &args, true).unwrap()["code"],
            "NOT_FOUND"
        );
        assert_eq!(
            super::empty_line_context_error("[2]  ", "line-context-2", true).unwrap()["code"],
            "NOT_FOUND"
        );
        assert!(super::empty_line_context_error("[2] text", "line-context-2", true).is_none());
    }

    #[test]
    fn invalid_local_search_regex_is_machine_readable() {
        for params in [
            json!({"name":"cbeta_search","arguments":{"query":"["}}),
            json!({"name":"search","arguments":{"source":"cbeta","query":"["}}),
        ] {
            let response = handle_call(json!(1), &params);
            assert_eq!(response["result"]["isError"], true);
            assert_eq!(
                response["result"]["_meta"]["error"]["code"],
                "INVALID_ARGUMENT"
            );
        }
    }

    #[test]
    fn cbeta_dila_id_normalizes_forms() {
        // canon + Taisho番号（そのまま）
        assert_eq!(cbeta_dila_id("T0235").as_deref(), Some("T0235"));
        // volume 付き T{vol}n{num} → T{num}
        assert_eq!(cbeta_dila_id("T10n0299").as_deref(), Some("T0299"));
        assert_eq!(cbeta_dila_id("T08n0235").as_deref(), Some("T0235"));
        // 数字が無いものは None
        assert_eq!(cbeta_dila_id("T"), None);
        assert_eq!(cbeta_dila_id(""), None);
    }

    #[test]
    fn local_source_link_cbeta_builds_dila_url() {
        let (citation, url) =
            local_source_link("cbeta", Some("T0235"), Path::new("/x/T/T08/T08n0235.xml"));
        assert_eq!(citation.as_deref(), Some("CBETA T0235"));
        assert_eq!(
            url.as_deref(),
            Some("https://cbetaonline.dila.edu.tw/zh/T0235")
        );
        // matched_id 無しなら両方 None
        let (c2, u2) = local_source_link("cbeta", None, Path::new("/x/T08n0235.xml"));
        assert_eq!(c2, None);
        assert_eq!(u2, None);
    }

    #[test]
    fn local_source_link_muktabodha_has_citation_no_url() {
        let (citation, url) = local_source_link(
            "muktabodha",
            Some("some_tantra"),
            Path::new("/x/MUKTABODHA/some_tantra.xml"),
        );
        assert_eq!(citation.as_deref(), Some("Muktabodha: some_tantra"));
        assert_eq!(url, None);
    }

    #[test]
    fn local_source_link_tipitaka_no_url_branch_undetermined() {
        // repo.rs でブランチ未特定のため URL は出さない（citation のみ）。
        let (citation, url) = local_source_link(
            "tipitaka",
            Some("s0101m.mul"),
            Path::new("/x/tipitaka-xml/romn/s0101m.mul.xml"),
        );
        assert_eq!(citation.as_deref(), Some("Tipitaka (romn): s0101m.mul"));
        assert_eq!(url, None);
    }

    #[test]
    fn local_source_link_sarit_and_gretil_urls() {
        let (c_s, u_s) = local_source_link(
            "sarit",
            Some("astavakragita"),
            Path::new("/x/SARIT-corpus/astavakragita.xml"),
        );
        assert_eq!(c_s.as_deref(), Some("SARIT: astavakragita"));
        assert_eq!(
            u_s.as_deref(),
            Some("https://github.com/sarit/SARIT-corpus/blob/master/astavakragita.xml")
        );
        let (c_g, u_g) = local_source_link(
            "gretil",
            Some("sa_saddharmapuNDarIkasUtra"),
            Path::new("/x/GRETIL/sa_saddharmapuNDarIkasUtra.xml"),
        );
        assert_eq!(c_g.as_deref(), Some("GRETIL: sa_saddharmapuNDarIkasUtra"));
        assert_eq!(
            u_g.as_deref(),
            Some("https://gretil.sub.uni-goettingen.de/")
        );
    }

    #[test]
    fn fetch_next_start_char_paging() {
        let text: String = "あ".repeat(5000);
        // maxChars=1000 → 続き 1000 から
        let a = json!({"maxChars": 1000});
        assert_eq!(
            fetch_next_start_char(&text, &a, false, usize::MAX),
            Some(1000)
        );
        // startChar=1000 + maxChars=1000 → 2000
        let a2 = json!({"startChar": 1000, "maxChars": 1000});
        assert_eq!(
            fetch_next_start_char(&text, &a2, false, usize::MAX),
            Some(2000)
        );
        // full 指定は全文返却＝続き無し
        assert_eq!(
            fetch_next_start_char(&text, &json!({"full": true}), true, usize::MAX),
            None
        );
        // 残り全部を取り切ったら続き無し
        let a3 = json!({"startChar": 4000, "maxChars": 1000});
        assert_eq!(fetch_next_start_char(&text, &a3, false, usize::MAX), None);
        // cap（出力上限）がウィンドウより小さければ cap で切れる
        let a4 = json!({"maxChars": 5000});
        assert_eq!(fetch_next_start_char(&text, &a4, false, 2000), Some(2000));

        assert_eq!(
            fetch_page_bounds(
                "a法華b",
                &json!({"startChar":1,"maxChars":2}),
                false,
                usize::MAX,
            ),
            (4, 1, 3, true)
        );
    }

    #[test]
    fn hint_top_from_defaults_and_parsing() {
        // 未設定なら default_n を返す
        assert_eq!(hint_top_from(None, 3), 3);
        // 明示値は parse して採用（SAT の 5 など）
        assert_eq!(hint_top_from(Some("5"), 3), 5);
        // parse 失敗（非数値）は default_n にフォールバック
        assert_eq!(hint_top_from(Some("abc"), 3), 3);
        // "0" はクランプせず 0 を採用（BUDDHA_HINT_TOP=0 で抑止する後方互換）
        assert_eq!(hint_top_from(Some("0"), 3), 0);
    }

    #[test]
    fn fetch_not_found_response_shape() {
        // 候補は手組み JSON（index 不要）。
        let candidates = vec![json!({
            "source": "gretil",
            "id": "saddharmapuNDarIka",
            "title": "Saddharmapundarika",
            "score": 0.42,
            "fetch": {"tool": "gretil_fetch", "args": {"id": "saddharmapuNDarIka"}}
        })];
        let resp = fetch_not_found_response("gretil", "zzzz", candidates.clone());

        assert_eq!(resp["isError"], json!(true));
        assert_eq!(resp["_meta"]["error"], "not_found");
        assert_eq!(resp["_meta"]["source"], "gretil");
        assert_eq!(resp["_meta"]["query"], "zzzz");
        // candidates はそのまま入る。
        assert_eq!(resp["_meta"]["candidates"], json!(candidates));
        // suggestions[0] は自己修復用 resolve（unified モードで rewrite される元の名前）。
        assert_eq!(resp["_meta"]["suggestions"][0]["tool"], "buddha_resolve");
        assert_eq!(resp["_meta"]["suggestions"][0]["args"]["query"], "zzzz");
        // content text に query と source が含まれる。
        let text = resp["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("not found: 'zzzz' in gretil."));
        assert!(text.contains("saddharmapuNDarIka"));
    }

    #[test]
    fn fetch_not_found_response_empty_candidates() {
        let resp = fetch_not_found_response("cbeta", "T99999", vec![]);
        assert_eq!(resp["isError"], json!(true));
        assert_eq!(resp["_meta"]["error"], "not_found");
        assert_eq!(resp["_meta"]["candidates"], json!([]));
        let text = resp["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("not found: 'T99999' in cbeta."));
        // 候補が無くても retry ヒントは出る。
        assert!(text.contains("resolve("));
    }

    #[test]
    fn slice_text_bounds_handles_multibyte_characters() {
        let text = "大般若經初會序";
        let (slice, total_chars, start, end) = slice_text_bounds(text, 0, 4);
        assert_eq!(slice, "大般若經");
        assert_eq!(total_chars, text.chars().count());
        assert_eq!(start, 0);
        assert_eq!(end, 4);

        let (slice_mid, _, start_mid, end_mid) = slice_text_bounds(text, 2, 3);
        assert_eq!(slice_mid, "若經初");
        assert_eq!(start_mid, 2);
        assert_eq!(end_mid, 5);
    }

    #[test]
    fn slice_text_bounds_clamps_to_text_length() {
        let text = "般若心経";
        let (slice, total, start, end) = slice_text_bounds(text, 10, 5);
        assert!(slice.is_empty());
        assert_eq!(total, text.chars().count());
        assert_eq!(start, total);
        assert_eq!(end, total);

        let (slice_full, total_full, start_full, end_full) = slice_text_bounds(text, 1, 100);
        assert_eq!(slice_full, "若心経");
        assert_eq!(total_full, text.chars().count());
        assert_eq!(start_full, 1);
        assert_eq!(end_full, total_full);
    }

    #[test]
    fn cbeta_extract_lb_from_line_near_prefers_lb_before_anchor() {
        let line = r#"<lb n="0001a01"/>甲<lb n="0001a02"/>乙般若波羅蜜<lb n="0001a03"/>丙"#;
        let lb = cbeta_extract_lb_from_line_near(line, Some("般若波羅蜜"));
        assert_eq!(lb.as_deref(), Some("0001a02"));
    }

    #[test]
    fn cbeta_extract_lb_from_line_near_fallbacks_to_first_when_anchor_missing() {
        let line = r#"<lb n="0001a01"/>甲<lb n="0001a02"/>乙"#;
        let lb = cbeta_extract_lb_from_line_near(line, Some("不存在"));
        assert_eq!(lb.as_deref(), Some("0001a01"));
    }

    #[test]
    fn cbeta_part_arg_accepts_string_and_number() {
        assert_eq!(
            cbeta_part_arg(&json!({"part":"002"})).as_deref(),
            Some("002")
        );
        assert_eq!(cbeta_part_arg(&json!({"part":2})).as_deref(), Some("2"));
    }

    #[test]
    fn should_focus_highlight_allows_pagination_but_blocks_hard_slice() {
        let with_page = json!({"page": 0, "pageSize": 8000, "highlight": "般若"});
        assert!(should_focus_highlight(&with_page));

        let with_max_chars = json!({"maxChars": 1000, "highlight": "般若"});
        assert!(!should_focus_highlight(&with_max_chars));

        let with_lb = json!({"lb":"0114b27", "highlight":"般若"});
        assert!(!should_focus_highlight(&with_lb));
    }

    #[test]
    fn spill_large_content_response_stores_content_and_returns_key() {
        let spill_dir =
            std::env::temp_dir().join(format!("buddha-mcp-spill-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&spill_dir);
        let resp = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [
                    {"type": "text", "text": "0123456789"},
                    {"type": "text", "text": "abcdefghij"}
                ],
                "_meta": {"source": "test"}
            }
        });

        let compacted = spill_large_content_response_to(resp, 12, &spill_dir);
        let meta = compacted
            .pointer("/result/_meta/spilledContent")
            .expect("spill metadata");
        assert_eq!(meta["reason"], "inline_text_chars_exceeded");
        assert_eq!(meta["textChars"], 20);
        let path = meta["path"].as_str().expect("spill path");
        assert!(std::path::Path::new(path).exists());

        let inline_text = compacted
            .pointer("/result/content/0/text")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(inline_text.contains("Large MCP response content was stored"));
        assert!(inline_text.contains("Preview:"));

        let stored = std::fs::read_to_string(path).expect("spill file");
        let stored_json: serde_json::Value = serde_json::from_str(&stored).expect("spill json");
        assert_eq!(stored_json["totalTextChars"], 20);
        assert_eq!(stored_json["content"][0]["text"], "0123456789");
        let _ = std::fs::remove_dir_all(&spill_dir);
    }

    #[test]
    fn sat_pick_best_doc_prefers_body_contains() {
        let docs = vec![
            json!({"fascnm":"須摩提女經", "startid":"x", "body":"...須..."}),
            json!({"fascnm":"佛説長阿含經卷第二十", "startid":"y", "body":"...須彌山..."}),
        ];
        let (i, reason, _sc) = sat_pick_best_doc(&docs, "須弥山");
        assert_eq!(i, 1);
        assert_eq!(reason, "bodyContains");
    }

    #[test]
    fn sat_pick_best_doc_keeps_wrap7_order_within_body_contains() {
        let docs = vec![
            json!({"fascnm":"佛説長阿含經卷第十八", "startid":"a", "body":"...須彌山..."}),
            json!({"fascnm":"須摩提女經", "startid":"b", "body":"...須彌山..."}),
        ];
        let (i, reason, _sc) = sat_pick_best_doc(&docs, "須彌山");
        assert_eq!(i, 0);
        assert_eq!(reason, "bodyContains");
    }

    #[test]
    fn jozen_parse_search_html_parses_counts_and_results() {
        let html = r#"
<!doctype html><html><body>
<p class="rlt1">検索結果：全731件（
50件を表示）</p>
<form name="lastpage"><input type="hidden" name="page" value="15"></form>
<table class="result_table"><tbody>
<tr><th>巻_頁段行</th><th>画像</th><th>書名</th><th>著者・巻数</th><th>本文</th></tr>
<tr>
  <td nowrap><a href="detail.php?lineno=J01_0200B19&okikae=薬師">J01_0200B19</a></td>
  <td nowrap><a href="image.php?lineno=J01_0200B19">画像</a></td>
  <td nowrap>傍説浄土教経論集</td>
  <td nowrap>〓</td>
  <td><span style="color:red;">藥師</span>如來本願經<lb 01_0200B20_ />觀佛三昧海經</td>
</tr>
</tbody></table>
</body></html>
"#;
        let parsed = jozen_parse_search_html(html, "薬師", 10, 200);
        assert_eq!(parsed.total_count, Some(731));
        assert_eq!(parsed.total_pages, Some(15));
        assert_eq!(parsed.displayed_count, Some(50));
        assert_eq!(parsed.results.len(), 1);
        let r0 = &parsed.results[0];
        assert_eq!(r0.lineno, "J01_0200B19");
        assert_eq!(r0.title, "傍説浄土教経論集");
        assert_eq!(r0.author, "〓");
        assert!(r0.snippet.contains("藥師如來本願經"));
        assert!(r0.snippet.contains("觀佛三昧海經"));
        assert!(r0.detail_url.contains("detail.php?lineno=J01_0200B19"));
        assert!(r0.image_url.contains("image.php?lineno=J01_0200B19"));
    }

    #[test]
    fn jozen_extract_detail_parses_header_and_lines() {
        let html = r#"
<!doctype html><html><body>
<div id="topnavi">
  <a href="detail.php?lineno=J01_0199" class="tnbn_prev">(J01_0199)</a>
  <a href="detail.php?lineno=J01_0201" class="tnbn_next">(J01_0201)</a>
</div>
<p class="sdt01">J0100　傍説浄土教経論集　〓　<a href="image.php?lineno=J01_0200A01">画像</a></p>
<table class="sd_table"><tbody>
<tr class="sd_pc"><th>巻＿頁段行</th><th>本文</th></tr>
<tr><td class="sd_td1">J01_0200A01:</td><td class="sd_td2">般舟三昧經</td></tr>
<tr><td class="sd_td1">J01_0200B19:</td><td class="sd_td2"><span style="color:red;">藥師</span>如來本願經</td></tr>
</tbody></table>
</body></html>
"#;
        let src = "https://example.test/detail.php?lineno=J01_0200B19";
        let d = jozen_extract_detail(html, src);
        assert_eq!(d.source_url, src);
        assert!(d.work_header.starts_with("J0100"));
        assert!(!d.work_header.contains("画像"));
        assert_eq!(d.textno.as_deref(), Some("J0100"));
        assert_eq!(d.page_prev.as_deref(), Some("J01_0199"));
        assert_eq!(d.page_next.as_deref(), Some("J01_0201"));
        assert_eq!(
            d.line_ids,
            vec!["J01_0200A01".to_string(), "J01_0200B19".to_string()]
        );
        assert!(d.content.contains("[J01_0200A01] 般舟三昧經"));
        assert!(d.content.contains("[J01_0200B19] 藥師如來本願經"));
    }
}

pub fn run_stdio_server() -> Result<()> {
    // Initialize optional repo policy from env (rate limits / future robots compliance)
    buddha_core::repo::init_policy_from_env();
    let stdin = std::io::stdin();
    let mut stdin = BufReader::new(stdin.lock());
    let mut stdout = std::io::stdout();
    loop {
        let Some(msg) = read_message(&mut stdin)? else {
            break;
        };
        if let Ok(req) = serde_json::from_value::<Request>(msg.clone()) {
            dbg_log(&format!("[recv] method={} id={}", req.method, req.id));
            let resp = match req.method.as_str() {
                "initialize" => handle_initialize(req.id, &req.params),
                "tools/list" => handle_tools_list(req.id),
                "tools/call" => {
                    let mut resp = handle_call(req.id, &req.params);

                    let tool_name = req
                        .params
                        .get("name")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let arguments = req
                        .params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    crate::unified::add_search_continuation(&mut resp, tool_name, &arguments);
                    crate::unified::rewrite_meta_suggestions(&mut resp);
                    let mut resp = spill_large_content_response(resp);
                    crate::unified::enrich_tool_response(&mut resp, tool_name, &arguments);
                    resp
                }
                _ => {
                    json!({"jsonrpc":"2.0","id":req.id,"error":{"code": -32601, "message":"Method not found"}})
                }
            };
            write_message(&mut stdout, &resp)?;
        } else {
            // ignore non-request messages
            dbg_log("[recv] non-request/ignored");
        }
    }
    Ok(())
}
