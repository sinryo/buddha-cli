use buddha_core::fast_search::{load_index_entries_fast, write_index_entries_with_bin};
use buddha_core::path_resolver::{
    cache_dir, cbeta_root, find_exact_file_by_name, find_tipitaka_content_for_base, gretil_root,
    muktabodha_root, research_root, resolve_cbeta_path_by_id, resolve_gretil_by_id,
    resolve_gretil_path_direct, resolve_muktabodha_by_id, resolve_muktabodha_path_direct,
    resolve_research_by_id, resolve_research_path_direct, resolve_sarit_by_id,
    resolve_sarit_path_direct, resolve_tipitaka_by_id, sarit_root, tipitaka_root,
};
use buddha_core::text_utils::{
    compute_match_score_precomputed, compute_match_score_sanskrit_precomputed, normalized,
    PrecomputedQuery, PrecomputedSanskritQuery,
};
use buddha_core::{
    build_cbeta_index, build_gretil_index, build_index, build_muktabodha_index,
    build_research_index, build_sarit_index, build_tipitaka_index, extract_text,
};
use clap::{CommandFactory, Parser, Subcommand};
use rayon::prelude::*;
use serde::Serialize;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
mod regex_utils;

// ---------------------------------------------------------------------------
// Exit codes
// ---------------------------------------------------------------------------
const EXIT_OK: i32 = 0;
const EXIT_ERROR: i32 = 1;
// 2 is reserved for clap usage errors
const EXIT_NOT_FOUND: i32 = 10;
const EXIT_NETWORK: i32 = 11;
const EXIT_DATA_UNAVAILABLE: i32 = 12;

// ---------------------------------------------------------------------------
// Global quiet flag (set once, read from progress! macro)
// ---------------------------------------------------------------------------
static QUIET: AtomicBool = AtomicBool::new(false);
// Global readable-text flag (--text / BUDDHA_TEXT=1): wins over auto/forced JSON.
static TEXT: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

pub(crate) fn text_mode() -> bool {
    TEXT.load(Ordering::Relaxed)
}

/// Print progress messages to stderr (suppressed by --quiet or non-TTY+JSON).
#[macro_export]
macro_rules! progress {
    ($($arg:tt)*) => {
        if !$crate::is_quiet() {
            eprintln!($($arg)*);
        }
    };
}

// ---------------------------------------------------------------------------
// JSON-mode detection
// ---------------------------------------------------------------------------
fn should_output_json(cli_json: bool, subcmd_json: bool) -> bool {
    if TEXT.load(Ordering::Relaxed) {
        return false;
    }
    cli_json
        || subcmd_json
        || !std::io::stdout().is_terminal()
        || std::env::var("BUDDHA_JSON")
            .map(|v| v == "1" || v == "true")
            .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Structured error output
// ---------------------------------------------------------------------------
#[derive(Serialize)]
struct StructuredError<'a> {
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    message: &'a str,
    code: &'a str,
}

fn output_error(msg: &str, code: &str, json_mode: bool) {
    if json_mode {
        let err = StructuredError {
            error: ErrorBody { message: msg, code },
        };
        let _ = serde_json::to_writer(std::io::stderr(), &err);
        let _ = writeln!(std::io::stderr());
    } else {
        eprintln!("error: {}", msg);
    }
}

fn classify_error(err: &anyhow::Error) -> (&'static str, i32) {
    let msg = format!("{:#}", err);
    let lower = msg.to_lowercase();
    if lower.contains("invalid argument") {
        ("INVALID_ARGUMENT", 2)
    } else if lower.contains("data not found") || lower.contains("unavailable") {
        ("DATA_UNAVAILABLE", EXIT_DATA_UNAVAILABLE)
    } else if lower.contains("not found")
        || lower.contains("no results")
        || lower.contains("no match")
        || lower.contains("no entries")
    {
        ("NOT_FOUND", EXIT_NOT_FOUND)
    } else if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("network")
        || lower.contains("dns")
        || lower.contains("reqwest")
    {
        ("NETWORK_ERROR", EXIT_NETWORK)
    } else if lower.contains("clone")
        || lower.contains("download")
        || lower.contains("data not found")
        || lower.contains("unavailable")
    {
        ("DATA_UNAVAILABLE", EXIT_DATA_UNAVAILABLE)
    } else {
        ("INTERNAL_ERROR", EXIT_ERROR)
    }
}

use std::io::Write;

/// バージョン情報を生成
fn long_version() -> &'static str {
    concat!(
        env!("BUDDHA_VERSION"),
        "\nBuilt: ",
        env!("BUILD_DATE"),
        "\nCommit: ",
        env!("GIT_HASH")
    )
}

#[derive(Parser, Debug)]
#[command(
    name = "buddha",
    about = "High-performance Buddhist text search and retrieval CLI",
    long_about = "buddha — High-performance Buddhist text search and retrieval CLI.\n\n\
        Provides unified access to major Buddhist text corpora:\n\
        - CBETA (Chinese Buddhist Electronic Text Association)\n\
        - Tipitaka (Pali Canon, romanized)\n\
        - GRETIL (Göttingen Register of Electronic Texts in Indian Languages)\n\
        - SARIT (Search and Retrieval of Indic Texts)\n\
        - MUKTABODHA (Sanskrit digital library)\n\
        - 真言宗全書 (SHINZEN) and 続真言宗全書 (SHOKU_SHINZEN)\n\
        - 弘法大師全集 増補三版 (KOBO_ZENSHU) and 定本弘法大師全集 (TEIHON_KOBO_ZENSHU)\n\
        - Research (local scholarly editions, journals, bibliographies under $BUDDHA_DIR/RESEARCH)\n\
        - SAT (SAT Daizōkyō Text Database)\n\
        - 浄土宗全書 (Jodo Shu Zensho — online)\n\
        - Tibetan corpora: Adarsha + BUDA (online)\n\n\
        Pipeline commands are available for CBETA, GRETIL, SAT, SHINZEN, SHOKU_SHINZEN, KOBO_ZENSHU and TEIHON_KOBO_ZENSHU. Use --json for structured MCP output.\n\
        Also serves as an MCP (Model Context Protocol) server via 'buddha mcp'.",
    after_long_help = "COMMON PATTERNS:\n\
        Verify a quote:    buddha --text cbeta-search \"応無所住而生其心\"   (phrase; crosses lines/variants)\n\
        Read its context:  buddha --text cbeta-fetch T235 --lb 0749c22 --context-before 2 --context-after 5\n\
        Fetch any ID:      buddha --text fetch SZ13p0006   (T…/X… → cbeta, SZ… → shinzen, SKZ… → shoku-shinzen, KDZ… → kobo-zenshu, KDT… → teihon-kobo-zenshu, DN… → tipitaka)\n\
        Search by title:   buddha cbeta-title-search --query \"般若\" --json\n\
        Fetch by ID:       buddha cbeta-fetch --id T0235 --json\n\
        Full-text search:  buddha cbeta-search --query \"般若波羅蜜\" --json\n\
        Pipeline:          buddha cbeta-pipeline --query \"般若\" --autofetch --json\n\
        Cross-corpus:      buddha resolve --query \"法華経\" --json\n\
        Tibetan:           buddha tibetan-search --query \"བདེ་བ\" --json\n\
        浄土宗全書:          buddha jozen-search --query \"念仏\" --json\n\n\
        JSON output follows MCP envelope: {jsonrpc, result: {content, _meta}}.\n\
        Piped stdout defaults to JSON; add --text (or BUDDHA_TEXT=1) for readable output.\n\
        A bare first argument is taken as --query (search/resolve/catalog) or --id (fetch).",
    version = env!("BUDDHA_VERSION"),
    long_version = long_version()
)]
struct Cli {
    /// Force JSON output for all commands
    #[arg(long, global = true)]
    json: bool,

    /// Suppress progress messages on stderr
    #[arg(long, short = 'q', global = true)]
    quiet: bool,

    /// Readable text output even when stdout is piped (overrides --json; env BUDDHA_TEXT=1).
    /// Search lists page-line/line numbers with a ready-to-run fetch command; fetch prints a
    /// citation header, the text, and the continuation command.
    #[arg(long, global = true)]
    text: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Search installed local corpora concurrently; script-selects corpora unless --source all.
    #[command(
        after_help = "Online corpora: sat-search / sati-search / jozen-search / tibetan-search."
    )]
    Search {
        /// Phrase, `A B` (words near each other), `A|B` (either), `-C` (only texts without C), or a regex
        #[arg(long)]
        query: String,
        /// Corpora to search, comma-separated. Default (local): chosen by script.
        /// [possible values: all, local, cbeta, tipitaka, gretil, sarit, muktabodha, shinzen,
        /// shoku_shinzen, kobo_zenshu, teihon_kobo_zenshu, research]
        #[arg(long)]
        source: Option<String>,
        #[arg(long, default_value_t = 20)]
        max_results: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
        #[arg(long)]
        loose: bool,
        #[command(flatten)]
        refine: RefineArgs,
    },
    /// Find where a passage comes from: sources, quotations and close parallels in the local corpora.
    ///
    /// Give a sentence or a whole paragraph. Differences of wording, characters and punctuation are
    /// tolerated, and a text that contains only part of it is reported with the part it covers.
    #[command(
        after_help = "EXAMPLES:\n  buddha trace \"若人求佛慧 通達菩提心 父母所生身 即證大覺位\"\n  buddha trace \"色不異空空不異色\" --sort date --in T"
    )]
    Trace {
        /// The passage to look for
        #[arg(long = "query", value_name = "TEXT")]
        passage: String,
        /// Local corpora to search, comma-separated; `all` for every one (default: by script)
        #[arg(long)]
        source: Option<String>,
        /// Search only these works, divisions, dynasties or authors (- excludes)
        #[arg(long = "in", value_name = "SCOPE", allow_hyphen_values = true)]
        scope: Vec<String>,
        #[arg(long, default_value_t = 10, aliases = ["limit", "rows"])]
        max_results: usize,
        /// closest wording first, or date (oldest dynasty first)
        #[arg(long, default_value = "similarity", value_parser = ["similarity", "date"])]
        sort: String,
    },
    /// Run multiple local searches concurrently in a single process over shared memory-mapped indexes.
    #[command(
        after_help = "EXAMPLES:\n  buddha batch-search --source cbeta --queries \"応無所住而生其心,色即是空,即身成仏\" --json\n  buddha batch-search \"cittavrttinirodha\" \"pranayama\" --source gretil --loose --text"
    )]
    BatchSearch {
        /// Queries to search (repeatable or comma-separated via --queries q1,q2)
        #[arg(long = "query", alias = "queries", value_delimiter = ',')]
        queries: Vec<String>,
        /// Additional positional queries
        #[arg(value_name = "QUERY")]
        positional: Vec<String>,
        /// Local corpus filter (default: local script-routed)
        #[arg(long, value_parser=["all","local","cbeta","tipitaka","gretil","sarit","muktabodha","shinzen","shoku_shinzen","kobo_zenshu","teihon_kobo_zenshu","research"])]
        source: Option<String>,
        /// Ignore Latin diacritics and case (literal Indic queries only)
        #[arg(long)]
        loose: bool,
        /// Maximum files returned per query
        #[arg(long, default_value_t = 10, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Maximum matches per file
        #[arg(long, default_value_t = 3)]
        max_matches_per_file: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// PHOTON hierarchical outline (L0 overview -> L1 structure & optional query focus -> L2 fetch actions).
    #[command(
        after_help = "EXAMPLES:\n  buddha outline T08n0235 --text\n  buddha outline T09n0262 --query \"方便\" --depth 2 --json\n  buddha outline SZW0001 --text"
    )]
    Outline {
        /// Text or work identifier (e.g. T08n0235, DN1, SZW0001, RS:...)
        #[arg(long)]
        id: String,
        /// Optional corpus override
        #[arg(long)]
        source: Option<String>,
        /// Heading depth (1..=4, default 2)
        #[arg(long, default_value_t = 2)]
        depth: usize,
        /// Optional query phrase to count hit density per section and rank top sections
        #[arg(long)]
        query: Option<String>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Manage the local Unix-socket resident daemon that keeps PHOTON mmap indexes warm.
    #[command(
        after_help = "EXAMPLES:\n  buddha daemon start --background\n  buddha daemon status\n  buddha daemon stop"
    )]
    Daemon {
        /// Action: start | stop | status
        #[arg(value_parser = ["start", "stop", "status"])]
        action: String,
        /// Run in background (for `start`)
        #[arg(long, short = 'd')]
        background: bool,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch local texts by ID prefix, or up to ten IDs with per-ID locations.
    #[command(
        after_help = "ROUTING: T/X/B… -> cbeta; DN/MN/SN/AN/KN -> tipitaka; SZ/SZW -> shinzen; SKZ/SKZW -> shoku-shinzen; KDZ/KDZW -> kobo-zenshu; KDT/KDTW -> teihon-kobo-zenshu; RS: -> research. Use --source for other local corpora.
LOCATIONS: ID@lb or ID:line.
SINGLE-ID FLAGS: --lb, --line-number, --context-before, --context-after, --max-chars, --start-char, --text, --json (see the corpus fetch help for details).
EXAMPLES:
  buddha fetch T235 --lb 0749c22 --context-before 2 --context-after 5 --text
  buddha fetch T08n0235@0749c22 SZ13p0006:19 --json"
    )]
    Fetch {
        #[arg(required=true, num_args=1..=10)]
        ids: Vec<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long, default_value_t = 2000)]
        max_chars: usize,
        #[arg(long)]
        lb: Option<String>,
        #[arg(long)]
        line_number: Option<usize>,
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        #[arg(long, default_value_t = 0)]
        start_char: usize,
    },
    /// Verify a quotation against corrected local source text.
    Verify {
        #[arg(long)]
        id: String,
        #[arg(long)]
        quote: String,
        #[arg(long)]
        lb: Option<String>,
        #[arg(long)]
        line_number: Option<usize>,
        #[arg(long)]
        source: Option<String>,
        /// Include inline <note> text (e.g. CBETA warichu 夾注) when verifying
        #[arg(long)]
        include_notes: bool,
    },
    /// Initialize data: download corpora and build search indices.
    ///
    /// Downloads CBETA (xml-p5), Tipitaka (romn), SARIT-corpus and builds
    /// JSON search indices under ~/.buddha/cache/. Run once after install.
    Init {
        /// Override HOME/.buddha base
        #[arg(long)]
        base: Option<PathBuf>,
    },
    /// Run MCP (Model Context Protocol) stdio server for AI integration.
    ///
    /// Starts the JSON-RPC MCP server on stdin/stdout. Used by Claude Code,
    /// Codex, and other AI agents. Register via: claude mcp add buddha /path/to/buddha mcp
    Mcp {},
    /// Search GRETIL Sanskrit corpus and optionally auto-fetch contexts (pipeline).
    ///
    /// Combines content search + context extraction in one command.
    /// Use --autofetch to automatically retrieve matched passages.
    ///
    /// Related: gretil-title-search, gretil-fetch, gretil-search
    #[command(
        after_help = "EXAMPLES:\n  buddha gretil-pipeline --query \"dharma\" --autofetch --json\n  buddha gretil-pipeline --query \"yoga\" --max-results 5 --autofetch --auto-fetch-files 2 --json"
    )]
    GretilPipeline {
        /// Query string (regex)
        #[arg(long)]
        query: String,
        /// Ignore Latin diacritics and case (literal queries only).
        #[arg(long)]
        loose: bool,
        /// Maximum files to return
        #[arg(long, default_value_t = 10, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file (search)
        #[arg(long, default_value_t = 3)]
        max_matches_per_file: usize,
        /// Context lines before
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Context lines after
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Auto-fetch top files
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        autofetch: bool,
        /// Number of files to auto-fetch (default 1 when autofetch)
        #[arg(long)]
        auto_fetch_files: Option<usize>,
        /// Per-file context count (override)
        #[arg(long)]
        auto_fetch_matches: Option<usize>,
        /// Include matched line in context
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        include_match_line: bool,
        /// Include short highlight snippet
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        include_highlight_snippet: bool,
        /// Minimum snippet length to include
        #[arg(long, default_value_t = 0)]
        min_snippet_len: usize,
        /// Highlight pattern for contexts
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix (fallback: $BUDDHA_HL_PREFIX or ">>> ")
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix (fallback: $BUDDHA_HL_SUFFIX or " <<<")
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Snippet prefix (fallback: $BUDDHA_SNIPPET_PREFIX or ">>> ")
        #[arg(long)]
        snippet_prefix: Option<String>,
        /// Snippet suffix (fallback: $BUDDHA_SNIPPET_SUFFIX or "")
        #[arg(long)]
        snippet_suffix: Option<String>,
        /// Fetch full text instead of contexts
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        full: bool,
        /// Include <note> in full text
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        include_notes: bool,
        /// Output JSON envelope
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        json: bool,
    },
    /// Search GRETIL titles by fuzzy matching (index-based, offline).
    ///
    /// Searches the local GRETIL index for Sanskrit/Indological texts by title.
    /// Returns scored matches with file IDs. Use gretil-fetch to retrieve content.
    ///
    /// Related: gretil-fetch, gretil-search, gretil-pipeline
    #[command(
        after_help = "EXAMPLES:\n  buddha gretil-title-search --query \"Bhagavadgita\" --json\n  buddha gretil-title-search --query \"yoga\" --limit 20"
    )]
    GretilTitleSearch {
        /// Query string
        #[arg(long)]
        query: String,
        /// Max results
        #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch GRETIL text content by file ID or title query.
    ///
    /// Retrieves full text or paginated slice from local GRETIL corpus.
    /// Supports highlighting, line-based context extraction, and pagination.
    ///
    /// Related: gretil-title-search, gretil-search
    #[command(
        after_help = "EXAMPLES:\n  buddha gretil-fetch --id Bhagavadgita --json\n  buddha gretil-fetch --query \"yoga sutra\" --page 0 --page-size 4000 --json"
    )]
    GretilFetch {
        /// File stem id (e.g., Bhagavadgita)
        #[arg(long, required_unless_present = "query")]
        id: Option<String>,
        /// Alternative: search query to pick best match
        #[arg(long)]
        query: Option<String>,
        /// Include <note> text
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        include_notes: bool,
        /// Return full text (no slicing)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        full: bool,
        /// Highlight string or regex (with --line-number)
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix (with --highlight)
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix (with --highlight)
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Headings preview count
        #[arg(long, default_value_t = 10)]
        headings_limit: usize,
        /// Pagination: start char
        #[arg(long)]
        start_char: Option<usize>,
        /// Pagination: end char
        #[arg(long)]
        end_char: Option<usize>,
        /// Pagination: max chars
        #[arg(long)]
        max_chars: Option<usize>,
        /// Pagination: page index
        #[arg(long)]
        page: Option<usize>,
        /// Pagination: page size
        #[arg(long)]
        page_size: Option<usize>,
        /// Target line number for context extraction
        #[arg(long)]
        line_number: Option<usize>,
        /// Number of lines before target line (default: 2)
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Number of lines after target line (default: 5)
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Number of lines before/after target line (deprecated, use context_before/context_after)
        #[arg(long)]
        context_lines: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search GRETIL corpus by regex content match (offline full-text search).
    ///
    /// Scans local GRETIL files for regex pattern matches. Returns file paths
    /// and matching snippets. Slower than title-search but finds content.
    ///
    /// Related: gretil-title-search, gretil-fetch
    #[command(
        after_help = "EXAMPLES:\n  buddha gretil-search --query \"dharma\" --max-results 10 --json"
    )]
    GretilSearch {
        /// Phrase (punctuation, case and line breaks ignored), or a regular expression
        #[arg(long)]
        query: String,
        /// Ignore Latin diacritics and case (literal queries only).
        #[arg(long)]
        loose: bool,
        /// Maximum number of files to return
        #[arg(long, default_value_t = 20, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
        #[command(flatten)]
        refine: RefineArgs,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search MUKTABODHA Sanskrit library titles (index-based, offline).
    ///
    /// Related: muktabodha-fetch, muktabodha-search
    #[command(
        after_help = "EXAMPLES:\n  buddha muktabodha-title-search --query \"tantra\" --json"
    )]
    MuktabodhaTitleSearch {
        /// Query string
        #[arg(long)]
        query: String,
        /// Max results
        #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch MUKTABODHA text by file ID or title query.
    ///
    /// Related: muktabodha-title-search, muktabodha-search
    #[command(after_help = "EXAMPLES:\n  buddha muktabodha-fetch --query \"tantra\" --json")]
    MuktabodhaFetch {
        /// File stem id
        #[arg(long, required_unless_present = "query")]
        id: Option<String>,
        /// Alternative: search query to pick best match
        #[arg(long)]
        query: Option<String>,
        /// Include <note> text (XML only)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        include_notes: bool,
        /// Return full text (no slicing)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        full: bool,
        /// Highlight string/regex pattern
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Headings preview limit (XML only)
        #[arg(long, default_value_t = 20)]
        headings_limit: usize,
        /// Pagination: start char (inclusive)
        #[arg(long)]
        start_char: Option<usize>,
        /// Pagination: end char (exclusive)
        #[arg(long)]
        end_char: Option<usize>,
        /// Pagination: max chars
        #[arg(long)]
        max_chars: Option<usize>,
        /// Pagination: page index
        #[arg(long)]
        page: Option<usize>,
        /// Pagination: page size
        #[arg(long)]
        page_size: Option<usize>,
        /// Target line number for context extraction
        #[arg(long)]
        line_number: Option<usize>,
        /// Number of lines before target line (default: 2)
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Number of lines after target line (default: 5)
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Number of lines before/after target line (deprecated, use context_before/context_after)
        #[arg(long)]
        context_lines: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search MUKTABODHA Sanskrit corpus by regex (offline full-text search).
    ///
    /// Related: muktabodha-title-search, muktabodha-fetch
    #[command(after_help = "EXAMPLES:\n  buddha muktabodha-search --query \"mantra\" --json")]
    MuktabodhaSearch {
        /// Phrase (punctuation, case and line breaks ignored), or a regular expression
        #[arg(long)]
        query: String,
        /// Ignore Latin diacritics and case (literal queries only).
        #[arg(long)]
        loose: bool,
        /// Maximum number of files to return
        #[arg(long, default_value_t = 20, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
        #[command(flatten)]
        refine: RefineArgs,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search local RESEARCH scholarly collections by title/ID (index-based, offline).
    ///
    /// Related: research-fetch, research-search
    #[command(
        after_help = "EXAMPLES:\n  buddha research-title-search --query \"Dharmakirti\" --json"
    )]
    ResearchTitleSearch {
        /// Query string
        #[arg(long)]
        query: String,
        /// Optional collection filter (e.g. oeaw, wstb, bdk, 84000)
        #[arg(long)]
        collection: Option<String>,
        /// Max results
        #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch local RESEARCH scholarly document by RS:... ID or title query.
    ///
    /// Related: research-title-search, research-search
    #[command(
        after_help = "EXAMPLES:\n  buddha research-fetch --id \"RS:OEAW/east/east_index\" --line-number 1 --json"
    )]
    ResearchFetch {
        /// Document ID (RS:<collection>/<relpath>) or file stem
        #[arg(long, required_unless_present = "query")]
        id: Option<String>,
        /// Alternative: search query to pick best match
        #[arg(long)]
        query: Option<String>,
        /// Include <note> text (XML only)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        include_notes: bool,
        /// Return full text (no slicing)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        full: bool,
        /// Highlight string/regex pattern
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Headings preview limit (XML only)
        #[arg(long, default_value_t = 20)]
        headings_limit: usize,
        /// Pagination: start char (inclusive)
        #[arg(long)]
        start_char: Option<usize>,
        /// Pagination: end char (exclusive)
        #[arg(long)]
        end_char: Option<usize>,
        /// Pagination: max chars
        #[arg(long)]
        max_chars: Option<usize>,
        /// Pagination: page index
        #[arg(long)]
        page: Option<usize>,
        /// Pagination: page size
        #[arg(long)]
        page_size: Option<usize>,
        /// Target line number for context extraction
        #[arg(long)]
        line_number: Option<usize>,
        /// Number of lines before target line (default: 2)
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Number of lines after target line (default: 5)
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Number of lines before/after target line (deprecated, use context_before/context_after)
        #[arg(long)]
        context_lines: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search local RESEARCH scholarly collections by phrase or regex (offline full-text search).
    ///
    /// Related: research-title-search, research-fetch
    #[command(
        after_help = "EXAMPLES:\n  buddha research-search --query \"Prajñākaragupta\" --collection oeaw --json"
    )]
    ResearchSearch {
        /// Phrase (punctuation, case and line breaks ignored), or a regular expression
        #[arg(long)]
        query: String,
        /// Optional collection filter (e.g. oeaw, wstb, bdk, 84000)
        #[arg(long)]
        collection: Option<String>,
        /// Ignore Latin diacritics and case (literal queries only).
        #[arg(long)]
        loose: bool,
        /// Maximum number of files to return
        #[arg(long, default_value_t = 20, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
        #[command(flatten)]
        refine: RefineArgs,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search SARIT (TEI P5) titles by fuzzy matching (index-based, offline).
    ///
    /// Related: sarit-fetch, sarit-search
    #[command(after_help = "EXAMPLES:\n  buddha sarit-title-search --query \"nyaya\" --json")]
    SaritTitleSearch {
        /// Query string
        #[arg(long)]
        query: String,
        /// Max results
        #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch SARIT text by file ID or title query.
    ///
    /// Related: sarit-title-search, sarit-search
    #[command(after_help = "EXAMPLES:\n  buddha sarit-fetch --id asvaghosa-buddhacarita --json")]
    SaritFetch {
        /// File stem id (e.g., asvaghosa-buddhacarita)
        #[arg(long, required_unless_present = "query")]
        id: Option<String>,
        /// Alternative: search query to pick best match
        #[arg(long)]
        query: Option<String>,
        /// Include <note> text
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        include_notes: bool,
        /// Return full text (no slicing)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        full: bool,
        /// Highlight string/regex pattern
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Headings preview limit
        #[arg(long, default_value_t = 20)]
        headings_limit: usize,
        /// Pagination: start char (inclusive)
        #[arg(long)]
        start_char: Option<usize>,
        /// Pagination: end char (exclusive)
        #[arg(long)]
        end_char: Option<usize>,
        /// Pagination: max chars
        #[arg(long)]
        max_chars: Option<usize>,
        /// Pagination: page index
        #[arg(long)]
        page: Option<usize>,
        /// Pagination: page size
        #[arg(long)]
        page_size: Option<usize>,
        /// Target line number for context extraction
        #[arg(long)]
        line_number: Option<usize>,
        /// Number of lines before target line (default: 2)
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Number of lines after target line (default: 5)
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Number of lines before/after target line (deprecated, use context_before/context_after)
        #[arg(long)]
        context_lines: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search SARIT corpus by regex (offline full-text search).
    ///
    /// Related: sarit-title-search, sarit-fetch
    #[command(after_help = "EXAMPLES:\n  buddha sarit-search --query \"dharma\" --json")]
    SaritSearch {
        /// Phrase (punctuation, case and line breaks ignored), or a regular expression
        #[arg(long)]
        query: String,
        /// Ignore Latin diacritics and case (literal queries only).
        #[arg(long)]
        loose: bool,
        /// Maximum number of files to return
        #[arg(long, default_value_t = 20, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
        #[command(flatten)]
        refine: RefineArgs,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search SHINZEN 真言宗全書 by work title, author, or volume/page label (offline).
    ///
    /// Related: shinzen-fetch, shinzen-search
    #[command(after_help = "EXAMPLES:\n  buddha shinzen-title-search --query \"第09巻\" --json")]
    ShinzenTitleSearch(cmd::print_corpus::TitleSearchArgs),
    /// Fetch SHINZEN 真言宗全書 text by page ID, work ID or title query.
    ///
    /// Related: shinzen-title-search, shinzen-search
    #[command(
        after_help = "EXAMPLES:\n  buddha shinzen-fetch --id SZ09p0243 --line-number 19 --json"
    )]
    ShinzenFetch(cmd::print_corpus::FetchArgs),
    /// Search SHINZEN 真言宗全書 by phrase or regex over extracted line text (offline full-text search).
    ///
    /// Related: shinzen-title-search, shinzen-fetch
    #[command(after_help = "EXAMPLES:\n  buddha shinzen-search --query \"法身偈\" --json")]
    ShinzenSearch(cmd::print_corpus::SearchArgs),
    /// SHINZEN summarize/context pipeline.
    #[command(after_help = "EXAMPLES:\n  buddha shinzen-pipeline --query \"法身偈\" --json")]
    ShinzenPipeline(cmd::print_corpus::PipelineArgs),
    /// Search the SHINZEN work catalog (title/author/range).
    ///
    /// Related: shinzen-fetch, shinzen-search
    #[command(
        after_help = "EXAMPLES:\n  buddha shinzen-work-catalog --query \"法身偈\" --json\n  buddha shinzen-work-catalog --volume 1"
    )]
    ShinzenWorkCatalog(cmd::print_corpus::WorkCatalogArgs),
    /// List image-verified OCR corrections (校訂) for SHINZEN.
    ShinzenCorrections(cmd::print_corpus::CorrectionsArgs),
    /// Search SHOKU_SHINZEN 続真言宗全書 by work title, author, or volume/page label (offline).
    ///
    /// Related: shoku-shinzen-fetch, shoku-shinzen-search
    #[command(
        after_help = "EXAMPLES:\n  buddha shoku-shinzen-title-search --query \"第09巻\" --json"
    )]
    ShokuShinzenTitleSearch(cmd::print_corpus::TitleSearchArgs),
    /// Fetch SHOKU_SHINZEN 続真言宗全書 text by page ID, work ID or title query.
    ///
    /// Related: shoku-shinzen-title-search, shoku-shinzen-search
    #[command(
        after_help = "EXAMPLES:\n  buddha shoku-shinzen-fetch --id SKZ09p0243 --line-number 19 --json"
    )]
    ShokuShinzenFetch(cmd::print_corpus::FetchArgs),
    /// Search SHOKU_SHINZEN 続真言宗全書 by phrase or regex over extracted line text (offline full-text search).
    ///
    /// Related: shoku-shinzen-title-search, shoku-shinzen-fetch
    #[command(after_help = "EXAMPLES:\n  buddha shoku-shinzen-search --query \"護摩\" --json")]
    ShokuShinzenSearch(cmd::print_corpus::SearchArgs),
    /// SHOKU_SHINZEN summarize/context pipeline.
    #[command(after_help = "EXAMPLES:\n  buddha shoku-shinzen-pipeline --query \"護摩\" --json")]
    ShokuShinzenPipeline(cmd::print_corpus::PipelineArgs),
    /// Search the SHOKU_SHINZEN work catalog (title/author/range).
    ///
    /// Related: shoku-shinzen-fetch, shoku-shinzen-search
    #[command(
        after_help = "EXAMPLES:\n  buddha shoku-shinzen-work-catalog --query \"護摩\" --json\n  buddha shoku-shinzen-work-catalog --volume 1"
    )]
    ShokuShinzenWorkCatalog(cmd::print_corpus::WorkCatalogArgs),
    /// List image-verified OCR corrections (校訂) for SHOKU_SHINZEN.
    ShokuShinzenCorrections(cmd::print_corpus::CorrectionsArgs),
    /// Search KOBO_ZENSHU 弘法大師全集（増補三版） by work title, author, or volume/page label (offline).
    ///
    /// Related: kobo-zenshu-fetch, kobo-zenshu-search
    #[command(
        after_help = "EXAMPLES:\n  buddha kobo-zenshu-title-search --query \"第09巻\" --json"
    )]
    KoboZenshuTitleSearch(cmd::print_corpus::TitleSearchArgs),
    /// Fetch KOBO_ZENSHU 弘法大師全集（増補三版） text by page ID, work ID or title query.
    ///
    /// Related: kobo-zenshu-title-search, kobo-zenshu-search
    #[command(
        after_help = "EXAMPLES:\n  buddha kobo-zenshu-fetch --id KDZ03p0060 --line-number 19 --json"
    )]
    KoboZenshuFetch(cmd::print_corpus::FetchArgs),
    /// Search KOBO_ZENSHU 弘法大師全集（増補三版） by phrase or regex over extracted line text (offline full-text search).
    ///
    /// Related: kobo-zenshu-title-search, kobo-zenshu-fetch
    #[command(after_help = "EXAMPLES:\n  buddha kobo-zenshu-search --query \"三昧耶戒\" --json")]
    KoboZenshuSearch(cmd::print_corpus::SearchArgs),
    /// KOBO_ZENSHU summarize/context pipeline.
    #[command(after_help = "EXAMPLES:\n  buddha kobo-zenshu-pipeline --query \"三昧耶戒\" --json")]
    KoboZenshuPipeline(cmd::print_corpus::PipelineArgs),
    /// Search the KOBO_ZENSHU work catalog (title/author/range).
    ///
    /// Related: kobo-zenshu-fetch, kobo-zenshu-search
    #[command(
        after_help = "EXAMPLES:\n  buddha kobo-zenshu-work-catalog --query \"三昧耶戒\" --json\n  buddha kobo-zenshu-work-catalog --volume 1"
    )]
    KoboZenshuWorkCatalog(cmd::print_corpus::WorkCatalogArgs),
    /// List image-verified OCR corrections (校訂) for KOBO_ZENSHU.
    KoboZenshuCorrections(cmd::print_corpus::CorrectionsArgs),
    /// Search TEIHON_KOBO_ZENSHU 定本弘法大師全集 by work title, author, or volume/page label (offline).
    ///
    /// Related: teihon-kobo-zenshu-fetch, teihon-kobo-zenshu-search
    #[command(
        after_help = "EXAMPLES:\n  buddha teihon-kobo-zenshu-title-search --query \"第09巻\" --json"
    )]
    TeihonKoboZenshuTitleSearch(cmd::print_corpus::TitleSearchArgs),
    /// Fetch TEIHON_KOBO_ZENSHU 定本弘法大師全集 text by page ID, work ID or title query.
    ///
    /// Related: teihon-kobo-zenshu-title-search, teihon-kobo-zenshu-search
    #[command(
        after_help = "EXAMPLES:\n  buddha teihon-kobo-zenshu-fetch --id KDT02p0060 --line-number 19 --json"
    )]
    TeihonKoboZenshuFetch(cmd::print_corpus::FetchArgs),
    /// Search TEIHON_KOBO_ZENSHU 定本弘法大師全集 by phrase or regex over extracted line text (offline full-text search).
    ///
    /// Related: teihon-kobo-zenshu-title-search, teihon-kobo-zenshu-fetch
    #[command(
        after_help = "EXAMPLES:\n  buddha teihon-kobo-zenshu-search --query \"三昧耶戒\" --json"
    )]
    TeihonKoboZenshuSearch(cmd::print_corpus::SearchArgs),
    /// TEIHON_KOBO_ZENSHU summarize/context pipeline.
    #[command(
        after_help = "EXAMPLES:\n  buddha teihon-kobo-zenshu-pipeline --query \"三昧耶戒\" --json"
    )]
    TeihonKoboZenshuPipeline(cmd::print_corpus::PipelineArgs),
    /// Search the TEIHON_KOBO_ZENSHU work catalog (title/author/range).
    ///
    /// Related: teihon-kobo-zenshu-fetch, teihon-kobo-zenshu-search
    #[command(
        after_help = "EXAMPLES:\n  buddha teihon-kobo-zenshu-work-catalog --query \"三昧耶戒\" --json\n  buddha teihon-kobo-zenshu-work-catalog --volume 1"
    )]
    TeihonKoboZenshuWorkCatalog(cmd::print_corpus::WorkCatalogArgs),
    /// List image-verified OCR corrections (校訂) for TEIHON_KOBO_ZENSHU.
    TeihonKoboZenshuCorrections(cmd::print_corpus::CorrectionsArgs),
    /// Kept for older scripts: titles and pages are read from catalog/*.tsv, so no index is needed.
    #[command(hide = true, alias = "shoku-shinzen-work-catalog-index")]
    ShokuShinzenIndex {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Search 浄土宗全書 (Jodo Shu Zensho) full-text database online.
    ///
    /// Searches jodoshuzensho.jp for matching text passages.
    /// Returns paginated results with lineno, title, author, snippet.
    /// Use --json for structured output (MCP envelope).
    ///
    /// Related: jozen-fetch (retrieve full page by lineno)
    #[command(
        after_help = "EXAMPLES:\n  buddha jozen-search --query \"薬師\" --json\n  buddha jozen-search --query \"念仏\" --page 2 --max-results 50\n\nOUTPUT FORMAT:\n  Plain: one result per block with lineno, title, author, snippet\n  JSON (--json): {jsonrpc, result: {content, _meta: {results, totalCount, ...}, hits}}"
    )]
    JozenSearch {
        /// Search keyword
        #[arg(long)]
        query: String,
        /// Page number (1-indexed, default 1)
        #[arg(long, default_value_t = 1)]
        page: usize,
        /// Maximum results to return per page
        #[arg(long, default_value_t = 50, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Maximum snippet characters (0 = unlimited)
        #[arg(long, default_value_t = 400)]
        max_snippet_chars: usize,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch a 浄土宗全書 page by lineno identifier.
    ///
    /// Retrieves detail page from jodoshuzensho.jp for a specific lineno.
    /// The lineno format is like "J01_0200B19" (volume_page_line).
    /// Use --json for structured output with navigation (prev/next).
    ///
    /// Related: jozen-search (find lineno by keyword)
    #[command(
        after_help = "EXAMPLES:\n  buddha jozen-fetch --lineno \"J01_0200B19\" --json\n  buddha jozen-fetch --lineno \"J01_0001A01\" --max-chars 2000\n\nOUTPUT FORMAT:\n  Plain: work header + line content with [lineId] prefix\n  JSON (--json): {jsonrpc, result: {content, _meta: {lineno, workHeader, pagePrev, pageNext, ...}}}"
    )]
    JozenFetch {
        /// Line number identifier (e.g., J01_0200B19)
        #[arg(long)]
        lineno: String,
        /// Start character offset for pagination
        #[arg(long)]
        start_char: Option<usize>,
        /// Maximum characters to return
        #[arg(long)]
        max_chars: Option<usize>,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search Tibetan text corpora (Adarsha + BUDA).
    ///
    /// Searches Tibetan Buddhist text databases. Supports Tibetan Unicode
    /// and EWTS (Extended Wylie) input — EWTS is auto-converted to Unicode.
    /// Sources: adarsha (online.adarshah.org), buda (library.bdrc.io).
    ///
    /// Related: resolve (cross-corpus ID resolution)
    #[command(
        after_help = "EXAMPLES:\n  buddha tibetan-search --query \"བདེ་བ\" --json\n  buddha tibetan-search --query \"bde ba\" --json           # EWTS auto-converted\n  buddha tibetan-search --query \"karma\" --sources buda --limit 20\n  buddha tibetan-search --query \"སྙིང\" --sources adarsha --wildcard\n\nOUTPUT FORMAT:\n  Plain: numbered results with [source] title, snippet, url\n  JSON (--json): {jsonrpc, result: {content, _meta, hits: [{source, score, title, snippet, url, ...}]}}"
    )]
    TibetanSearch {
        /// Search query (Tibetan Unicode or EWTS)
        #[arg(long)]
        query: String,
        /// Sources to search: adarsha, buda (default: both)
        #[arg(long, value_delimiter = ',')]
        sources: Vec<String>,
        /// Maximum results
        #[arg(long, default_value_t = 20, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Exact match mode (BUDA only)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        exact: bool,
        /// Maximum snippet characters (0 = unlimited)
        #[arg(long, default_value_t = 400)]
        max_snippet_chars: usize,
        /// Enable wildcard search (Adarsha only)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        wildcard: bool,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch Tibetan source text or fetchability metadata from Adarsha / BUDA.
    ///
    /// Adarsha can fetch page text with kdb+sutra+page. BUDA/BDRC is resolved
    /// through RDF metadata to Etext/OpenPecha when available; scan-only records
    /// return metadata and next URLs instead of pretending a text was fetched.
    ///
    /// Related: tibetan-search
    #[command(
        after_help = "EXAMPLES:\n  buddha tibetan-fetch --source adarsha --kdb degetengyur --sutra D3134 --page 74-299b --json\n  buddha tibetan-fetch --url 'https://online.adarshah.org/index.html?kdb=degetengyur&sutra=D3134&page=74-299b' --json\n  buddha tibetan-fetch --source buda --id MW1KG2733 --json\n  buddha tibetan-fetch --source buda --id I16B68B30 --volume I1KG1325 --json"
    )]
    TibetanFetch {
        /// Source backend: auto, adarsha/adarshah, buda/bdrc, or openpecha
        #[arg(long)]
        source: Option<String>,
        /// BDRC/BUDA/OpenPecha identifier (MW..., W..., IE..., I...)
        #[arg(long)]
        id: Option<String>,
        /// Source URL; Adarsha reader URLs and BUDA bdr: URLs are parsed
        #[arg(long)]
        url: Option<String>,
        /// Adarsha collection key (for example degetengyur)
        #[arg(long)]
        kdb: Option<String>,
        /// Adarsha sutra/voltext id (for example D3134)
        #[arg(long)]
        sutra: Option<String>,
        /// Adarsha page id (for example 74-299b)
        #[arg(long)]
        page: Option<String>,
        /// Adarsha sutra type: sutra or voltext
        #[arg(long)]
        sutra_type: Option<String>,
        /// OpenPecha base volume/file filter (for example I1KG1325)
        #[arg(long)]
        volume: Option<String>,
        /// Maximum OpenPecha base text files to fetch (0 = no limit)
        #[arg(long, default_value_t = 3)]
        max_volumes: usize,
        /// BDRC etext chunk start (`cstart`); defaults to the snippet start when available
        #[arg(long)]
        chunk_start: Option<usize>,
        /// BDRC etext chunk end (`cend`); defaults to chunk_start + max_chars or 2000
        #[arg(long)]
        chunk_end: Option<usize>,
        /// Slice offset in fetched Tibetan text; not a tibetan-search match offset.
        #[arg(long)]
        start_char: Option<usize>,
        /// Maximum characters to return from the fetched Tibetan text.
        #[arg(long)]
        max_chars: Option<usize>,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Resolve a text identifier or title across all corpora.
    ///
    /// Given a query (ID like "T0262", or title like "法華経"), finds matching
    /// texts across CBETA, Tipitaka, Sanskrit corpora, 真言宗全書, and 続真言宗全書.
    /// Returns ranked candidates with fetch instructions.
    ///
    /// Direct ID patterns: T+digits (CBETA), DN/MN/SN/AN/KN+digits (Tipitaka),
    /// *.mul (Tipitaka file stem), SZ/SZW (真言宗全書), SKZ/SKZW (続真言宗全書).
    ///
    /// Related: cbeta-title-search, gretil-title-search, tipitaka-title-search
    #[command(
        after_help = "EXAMPLES:\n  buddha resolve --query \"法華経\" --json\n  buddha resolve --query \"T0262\" --json\n  buddha resolve --query \"Bhagavadgita\" --sources gretil,sarit --json\n  buddha resolve --query \"DN1\" --prefer-source tipitaka --json\n\nOUTPUT FORMAT:\n  Plain: numbered candidates with [source] id title (score)\n  JSON (--json): {jsonrpc, result: {content, _meta: {candidates: [{source, id, title, score, fetch}], pick}}}"
    )]
    Resolve {
        /// Query: text ID or title to resolve
        #[arg(long)]
        query: String,
        /// Corpora to search (default: all). Comma-separated.
        #[arg(long, value_delimiter = ',', value_parser = ["cbeta", "tipitaka", "gretil", "sarit", "muktabodha", "shinzen", "shoku_shinzen", "kobo_zenshu", "teihon_kobo_zenshu", "research"])]
        sources: Vec<String>,
        /// Max candidates per source
        #[arg(long, default_value_t = 5)]
        limit_per_source: usize,
        /// Max total candidates
        #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Prefer this source (slight score boost)
        #[arg(long, value_parser = ["cbeta", "tipitaka", "gretil", "sarit", "muktabodha", "shinzen", "shoku_shinzen", "kobo_zenshu", "teihon_kobo_zenshu", "research"])]
        prefer_source: Option<String>,
        /// Minimum score threshold (0.0–1.0)
        #[arg(long, default_value_t = 0.1)]
        min_score: f32,
        /// Stop early when a direct ID, common scripture name, or crosswalk entry matches with confidence 1.0
        #[arg(long, default_value_t = false)]
        fast: bool,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Print CLI version
    Version {},
    /// Diagnose install and data directories
    Doctor {
        /// Verbose output
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        verbose: bool,
    },
    /// Uninstall binaries from $BUDDHA_DIR/bin (and optionally data/cache)
    Uninstall {
        /// Also remove data (xml-p5, tipitaka-xml, SARIT-corpus, MUKTABODHA) and cache under $BUDDHA_DIR
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        purge: bool,
    },
    /// Update this CLI via cargo-install
    Update {
        /// Install from a git repo (e.g. https://github.com/owner/buddha)
        #[arg(long)]
        git: Option<String>,
        /// Execute the install instead of just printing the command
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        yes: bool,
    },
    /// Search CBETA Chinese Buddhist texts and auto-fetch contexts (pipeline).
    ///
    /// Combines regex content search + context extraction in one command.
    /// Use --autofetch to automatically retrieve matched passages.
    ///
    /// Related: cbeta-title-search, cbeta-fetch, cbeta-search
    #[command(
        after_help = "EXAMPLES:\n  buddha cbeta-pipeline --query \"般若\" --autofetch --json\n  buddha cbeta-pipeline --query \"法華\" --max-results 5 --autofetch --full --json"
    )]
    CbetaPipeline {
        /// Query string (regex)
        #[arg(long)]
        query: String,
        /// Maximum files to return
        #[arg(long, default_value_t = 10, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file (search)
        #[arg(long, default_value_t = 3)]
        max_matches_per_file: usize,
        /// Context lines before
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Context lines after
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Auto-fetch top files
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        autofetch: bool,
        /// Number of files to auto-fetch (default 1 when autofetch)
        #[arg(long)]
        auto_fetch_files: Option<usize>,
        /// Per-file context count (override)
        #[arg(long)]
        auto_fetch_matches: Option<usize>,
        /// Include matched line in context
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        include_match_line: bool,
        /// Include short highlight snippet
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        include_highlight_snippet: bool,
        /// Minimum snippet length to include
        #[arg(long, default_value_t = 0)]
        min_snippet_len: usize,
        /// Highlight pattern for contexts
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix (fallback: $BUDDHA_HL_PREFIX or ">>> ")
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix (fallback: $BUDDHA_HL_SUFFIX or " <<<")
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Snippet prefix (fallback: $BUDDHA_SNIPPET_PREFIX or ">>> ")
        #[arg(long)]
        snippet_prefix: Option<String>,
        /// Snippet suffix (fallback: $BUDDHA_SNIPPET_SUFFIX or "")
        #[arg(long)]
        snippet_suffix: Option<String>,
        /// Fetch full text instead of contexts
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        full: bool,
        /// Include <note> in full text
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        include_notes: bool,
        /// Output JSON envelope
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        json: bool,
    },
    /// Search CBETA titles by fuzzy matching (index-based, offline).
    ///
    /// Returns scored matches with canonical IDs (e.g., T0235). Use cbeta-fetch to retrieve.
    ///
    /// Related: cbeta-fetch, cbeta-search, cbeta-pipeline
    #[command(
        after_help = "EXAMPLES:\n  buddha cbeta-title-search --query \"般若\" --json\n  buddha cbeta-title-search --query \"法華経\" --limit 5"
    )]
    CbetaTitleSearch {
        /// Query string
        #[arg(long)]
        query: String,
        /// Max results
        #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch CBETA text content by canonical ID (e.g., T0235) or title query.
    ///
    /// Retrieves full text or paginated slice. Supports highlighting, part/juan
    /// extraction, and line-based context. ID format: T+digits (Taisho), etc.
    ///
    /// Related: cbeta-title-search, cbeta-search
    #[command(
        after_help = "EXAMPLES:\n  buddha cbeta-fetch --id T0235 --json\n  buddha cbeta-fetch --query \"般若心経\" --part 1 --json\n  buddha cbeta-fetch --id T0262 --page 0 --page-size 4000 --json"
    )]
    CbetaFetch {
        /// Canonical id (e.g., T0002)
        #[arg(long, required_unless_present = "query")]
        id: Option<String>,
        /// Alternative: search query to pick best match
        #[arg(long)]
        query: Option<String>,
        /// Extract a juan/part (e.g., 1 or 001)
        #[arg(long)]
        part: Option<String>,
        /// Include <note> text
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        include_notes: bool,
        /// Return full text (no slicing)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        full: bool,
        /// Highlight string or regex (with --line-number)
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix (with --highlight)
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix (with --highlight)
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Headings preview count
        #[arg(long, default_value_t = 10)]
        headings_limit: usize,
        /// Pagination: start char
        #[arg(long)]
        start_char: Option<usize>,
        /// Pagination: end char
        #[arg(long)]
        end_char: Option<usize>,
        /// Pagination: max chars
        #[arg(long)]
        max_chars: Option<usize>,
        /// Pagination: page index
        #[arg(long)]
        page: Option<usize>,
        /// Pagination: page size
        #[arg(long)]
        page_size: Option<usize>,
        /// Target line number for context extraction
        #[arg(long)]
        line_number: Option<usize>,
        /// Target CBETA page-line marker (e.g. 0749a15, from search `lb`); stabler than
        /// --line-number and used for citation. Takes precedence over --line-number.
        #[arg(long)]
        lb: Option<String>,
        /// Number of lines before target line (default: 2)
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Number of lines after target line (default: 5)
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Number of lines before/after target line (deprecated, use context_before/context_after)
        #[arg(long)]
        context_lines: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search SAT Daizōkyō Text Database (online via wrap7 API).
    ///
    /// Queries the SAT2018 Solr search API. Returns titles, fascicle info.
    /// Use --autofetch to pick best match and fetch detail.
    ///
    /// Related: sat-fetch, sat-detail, sat-pipeline, sati-search (Taishō Zuzōbu vols 1–12)
    #[command(
        after_help = "EXAMPLES:\n  buddha sat-search --query \"般若\" --json\n  buddha sat-search --query \"十劫\" --vol 82 --text\n  buddha sat-search --query \"十六王子\" --work T59n2216 --text\n  buddha sat-search --query \"法華\" --autofetch --json"
    )]
    SatSearch {
        /// Query string
        #[arg(long)]
        query: String,
        /// Rows
        #[arg(long, default_value_t = 100, aliases = ["max-results", "limit"])]
        rows: usize,
        /// Offset
        #[arg(long, default_value_t = 0)]
        offs: usize,
        /// Exact mode
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        exact: bool,
        /// Titles only filter (client-side)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        titles_only: bool,
        /// Fields to return (wrap7 `fl`), comma-separated. `startid` is the SAT detail useid for the containing text/fascicle; not a match-level line anchor. Default excludes body.
        #[arg(long, default_value = "id,fascnm,fascnum,startid,endid")]
        fields: String,
        /// Filter queries (wrap7 `fq`, e.g. v82, vol:82, T59n2216, 2216_59, 續諸宗部). Repeatable.
        #[arg(long)]
        fq: Vec<String>,
        /// Filter by Taishō volume (1..85, e.g. --vol 82 or --vol 09)
        #[arg(long)]
        vol: Option<String>,
        /// Filter by Taishō work ID or sutra number (e.g. --work T59n2216, --work 2225, --work 2582_82)
        #[arg(long, alias = "snumid")]
        work: Option<String>,
        /// Auto run pipeline (pick best title and fetch detail)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        autofetch: bool,
        /// Slice offset in extracted SAT detail text for autofetch; not an offset into sat-search body and not a match offset.
        #[arg(long)]
        start_char: Option<usize>,
        /// Slice max chars for autofetch
        #[arg(long)]
        max_chars: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch SAT text detail by URL or useid (online).
    ///
    /// Related: sat-search, sat-detail, sat-pipeline
    #[command(
        after_help = "EXAMPLES:\n  buddha sat-fetch --useid \"2216_,59,0567a01\" --find \"十六王子\" --text\n  buddha sat-fetch --useid \"2216_,59,0567a01\" --start-char 74000 --max-chars 3000 --text"
    )]
    SatFetch {
        /// SAT detail page URL.
        #[arg(long)]
        url: Option<String>,
        /// Prefer useid (startid from search). This opens the containing SAT detail text/fascicle, not a match-level line anchor. If provided, URL is ignored.
        #[arg(long)]
        useid: Option<String>,
        /// Slice offset in extracted SAT detail text; not an offset into sat-search body and not a match offset.
        #[arg(long)]
        start_char: Option<usize>,
        /// Maximum number of characters to return.
        #[arg(long)]
        max_chars: Option<usize>,
        /// Locate all occurrences of a phrase across the entire fetched fascicle (with CJK variant folding) and return context windows + exact char offsets.
        #[arg(long, aliases = ["query", "highlight"])]
        find: Option<String>,
        /// Context characters before and after each --find match (default: 300).
        #[arg(long, default_value_t = 300)]
        context_chars: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch SAT detail page by useid/key (online).
    ///
    /// Related: sat-search, sat-fetch, sat-pipeline
    SatDetail {
        /// SAT detail useid.
        #[arg(long)]
        useid: String,
        /// Search key for highlighting.
        #[arg(long, default_value = "")]
        key: String,
        /// Slice offset in extracted SAT detail text; not an offset into sat-search body and not a match offset.
        #[arg(long)]
        start_char: Option<usize>,
        /// Maximum number of characters to return.
        #[arg(long)]
        max_chars: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search SAT, select best title, then fetch full text (pipeline).
    ///
    /// Related: sat-search, sat-fetch, sat-detail
    #[command(after_help = "EXAMPLES:\n  buddha sat-pipeline --query \"般若\" --json")]
    SatPipeline {
        /// Query string
        #[arg(long)]
        query: String,
        /// Rows from search
        #[arg(long, default_value_t = 100, aliases = ["max-results", "limit"])]
        rows: usize,
        /// Offset
        #[arg(long, default_value_t = 0)]
        offs: usize,
        /// Fields (wrap7 `fl`), must include `fascnm,startid`; `startid` is a SAT detail useid, not a match-level line anchor.
        #[arg(long, default_value = "id,fascnm,startid,endid,body")]
        fields: String,
        /// Filter queries (wrap7 `fq`), repeatable
        #[arg(long)]
        fq: Vec<String>,
        /// Filter by Taishō volume (1..85)
        #[arg(long)]
        vol: Option<String>,
        /// Filter by Taishō work ID or sutra number (e.g. T59n2216, 2225)
        #[arg(long, alias = "snumid")]
        work: Option<String>,
        /// Slice offset in extracted SAT detail text; not an offset into sat-search body and not a match offset.
        #[arg(long)]
        start_char: Option<usize>,
        /// Slice max chars for fetched detail
        #[arg(long)]
        max_chars: Option<usize>,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
        json: bool,
    },
    /// Search SATi 大正新脩大蔵経図像部 (Taishō Zuzōbu vols. 1–12 / T86–T97 equivalent + 16 besshi) via IIIF manifests.
    ///
    /// Related: sati-fetch, sat-search
    #[command(
        after_help = "EXAMPLES:\n  buddha sati-search --query \"法華\" --text\n  buddha sati-search --query \"覚禅鈔\" --vol 05 --text\n  buddha sati-search --vol 09 --toc --text"
    )]
    SatiSearch {
        /// Work or iconographic section query (variant-insensitive, e.g. 覚禅鈔, 阿娑縛抄, 別尊雑記, 図像抄, 法華)
        #[arg(long)]
        query: Option<String>,
        /// Filter by Zuzōbu volume (01..12, T86..T97, or besshi like 01b01)
        #[arg(long)]
        vol: Option<String>,
        /// List table-of-contents / work section spans in the selected volume(s)
        #[arg(long)]
        toc: bool,
        /// List individual matching page canvases instead of grouped section spans
        #[arg(long)]
        pages: bool,
        /// Maximum entries to return
        #[arg(long, default_value_t = 30, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch a SATi 大正新脩大蔵経図像部 page entry and optionally download its CC BY-SA 4.0 IIIF JPEG for visual inspection.
    ///
    /// Related: sati-search
    #[command(
        after_help = "EXAMPLES:\n  buddha sati-fetch --id TZ05p0834 --download --text\n  buddha sati-fetch --vol 05 --page 10 --download --text"
    )]
    SatiFetch {
        /// Page ID (e.g. TZ05p0834, TZ05p0859-0860, TZ01b01p0001)
        #[arg(long)]
        id: Option<String>,
        /// Zuzōbu volume (01..12, T86..T97, or besshi)
        #[arg(long)]
        vol: Option<String>,
        /// Page number or spread token (e.g. 834, 0859-0860)
        #[arg(long)]
        page: Option<String>,
        /// Download JPEG scan to ~/.buddha/cache/sati/images/ and print `# image: <path>`
        #[arg(long)]
        download: bool,
        /// IIIF JPEG width in pixels (default: 2000; 0 = full original resolution)
        #[arg(long, default_value_t = 2000)]
        width: usize,
        /// Output JSON (MCP envelope)
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search Tipitaka (Pali Canon, romanized) titles (index-based, offline).
    ///
    /// Related: tipitaka-fetch, tipitaka-search
    #[command(
        after_help = "EXAMPLES:\n  buddha tipitaka-title-search --query \"Dhammapada\" --json\n  buddha tipitaka-title-search --query \"DN1\" --json"
    )]
    TipitakaTitleSearch {
        /// Query string
        #[arg(long)]
        query: String,
        /// Max results
        #[arg(long, default_value_t = 10, aliases = ["max-results", "rows"])]
        limit: usize,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Fetch Tipitaka text by file stem ID or title query.
    ///
    /// ID format: e.g., "abh01m.mul", "DN1". Supports section extraction
    /// by head index/query, highlighting, and pagination.
    ///
    /// Related: tipitaka-title-search, tipitaka-search
    #[command(
        after_help = "EXAMPLES:\n  buddha tipitaka-fetch --id abh01m.mul --json\n  buddha tipitaka-fetch --query \"Dhammapada\" --page 0 --page-size 4000 --json"
    )]
    TipitakaFetch {
        /// File stem id (e.g. abh01m.mul)
        #[arg(long, required_unless_present = "query")]
        id: Option<String>,
        /// Alternative: search query to pick best match
        #[arg(long)]
        query: Option<String>,
        /// Section by head index
        #[arg(long)]
        head_index: Option<usize>,
        /// Section by head text match
        #[arg(long)]
        head_query: Option<String>,
        /// Headings preview count
        #[arg(long, default_value_t = 10)]
        headings_limit: usize,
        /// Highlight string or regex (with --line-number)
        #[arg(long)]
        highlight: Option<String>,
        /// Interpret highlight as regex
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        highlight_regex: bool,
        /// Highlight prefix (with --highlight)
        #[arg(long)]
        highlight_prefix: Option<String>,
        /// Highlight suffix (with --highlight)
        #[arg(long)]
        highlight_suffix: Option<String>,
        /// Pagination: start char
        #[arg(long)]
        start_char: Option<usize>,
        /// Pagination: end char
        #[arg(long)]
        end_char: Option<usize>,
        /// Pagination: max chars
        #[arg(long)]
        max_chars: Option<usize>,
        /// Pagination: page index
        #[arg(long)]
        page: Option<usize>,
        /// Pagination: page size
        #[arg(long)]
        page_size: Option<usize>,
        /// Target line number for context extraction
        #[arg(long)]
        line_number: Option<usize>,
        /// Number of lines before target line (default: 2)
        #[arg(long, default_value_t = 2)]
        context_before: usize,
        /// Number of lines after target line (default: 5)
        #[arg(long, default_value_t = 5)]
        context_after: usize,
        /// Number of lines before/after target line (deprecated, use context_before/context_after)
        #[arg(long)]
        context_lines: Option<usize>,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Build CBETA index under ~/.buddha/cache/cbeta-index.json
    CbetaIndex {
        /// Root directory of xml-p5 (default ~/.buddha/xml-p5)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Output path (default ~/.buddha/cache/cbeta-index.json)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Build Tipitaka (romn) index under ~/.buddha/cache/tipitaka-index.json
    TipitakaIndex {
        /// Root directory of tipitaka-xml (default ~/.buddha/tipitaka-xml)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Output path (default ~/.buddha/cache/tipitaka-index.json)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Build SARIT index under ~/.buddha/cache/sarit-index.json
    SaritIndex {
        /// Root directory of SARIT-corpus (default ~/.buddha/SARIT-corpus)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Output path (default ~/.buddha/cache/sarit-index.json)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Build MUKTABODHA index under ~/.buddha/cache/muktabodha-index.json
    MuktabodhaIndex {
        /// Root directory of MUKTABODHA (default ~/.buddha/MUKTABODHA)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Output path (default ~/.buddha/cache/muktabodha-index.json)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Build RESEARCH index under ~/.buddha/cache/research-index.json
    ResearchIndex {
        /// Root directory of RESEARCH (default ~/.buddha/RESEARCH)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Output path (default ~/.buddha/cache/research-index.json)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Kept for older scripts: titles and pages are read from catalog/*.tsv, so no index is needed.
    #[command(hide = true, alias = "shinzen-work-catalog-index")]
    ShinzenIndex {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Rebuild search indexes (deletes cache JSON first)
    IndexRebuild {
        /// Source to rebuild: cbeta | tipitaka | sarit | muktabodha | shinzen | shoku_shinzen | kobo_zenshu | teihon_kobo_zenshu | research | all
        #[arg(long, default_value = "all")]
        source: String,
    },
    /// Build memory-mapped Bloom filter search accelerators under ~/.buddha/cache/*-bloom.bin
    BloomRebuild {
        /// Source to build: cbeta | tipitaka | gretil | sarit | muktabodha | shinzen | shoku_shinzen | kobo_zenshu | teihon_kobo_zenshu | research | all
        #[arg(long, default_value = "all")]
        source: String,
    },
    /// Build PHOTON hierarchical inverted posting indexes (*-inv.bin) and pre-normalized streams (*-norm.bin)
    PhotonRebuild {
        /// Source to build: cbeta | tipitaka | gretil | sarit | muktabodha | shinzen | shoku_shinzen | kobo_zenshu | teihon_kobo_zenshu | research | all
        #[arg(long, default_value = "all")]
        source: String,
    },
    /// Extract plain text from an XML file path (reads from stdin XML if --path omitted)
    ExtractText {
        /// XML input path; omit to read standard input.
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Search CBETA corpus by regex (offline full-text search).
    ///
    /// Related: cbeta-title-search, cbeta-fetch, cbeta-pipeline
    #[command(after_help = "EXAMPLES:\n  buddha cbeta-search --query \"般若波羅蜜\" --json")]
    CbetaSearch {
        /// Query. A phrase ignores punctuation, line breaks, markup, inline notes and CJK variants
        /// (応=應, 説=說). `A B` finds the words near each other, `A|B` either, `-C` excludes;
        /// other regex syntax is a regex over the running text.
        #[arg(long)]
        query: String,
        /// Maximum number of files to return
        #[arg(long, default_value_t = 20, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
        #[command(flatten)]
        refine: RefineArgs,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Search Tipitaka corpus by regex (offline full-text search).
    ///
    /// Related: tipitaka-title-search, tipitaka-fetch
    #[command(after_help = "EXAMPLES:\n  buddha tipitaka-search --query \"nibbana\" --json")]
    TipitakaSearch {
        /// Phrase (punctuation, case and line breaks ignored), or a regular expression
        #[arg(long)]
        query: String,
        /// Ignore Latin diacritics and case (literal queries only).
        #[arg(long)]
        loose: bool,
        /// Maximum number of files to return
        #[arg(long, default_value_t = 20, aliases = ["limit", "rows"])]
        max_results: usize,
        /// Number of matching files to skip in the sorted results
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Maximum matches per file
        #[arg(long, default_value_t = 5)]
        max_matches_per_file: usize,
        #[command(flatten)]
        refine: RefineArgs,
        /// Output JSON
        #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = false)]
        json: bool,
    },
    /// Output command schema as JSON for AI agent discovery.
    ///
    /// Lists all subcommands with their arguments in a machine-readable format.
    /// Use --command to get schema for a specific subcommand.
    #[command(
        after_help = "EXAMPLES:\n  buddha schema\n  buddha schema --command cbeta-fetch\n  buddha schema | jq '.commands | length'"
    )]
    Schema {
        /// Show schema for a specific subcommand only
        #[arg(long)]
        command: Option<String>,
    },
}

#[derive(Serialize)]
struct IndexResult<'a> {
    count: usize,
    out: &'a str,
}

fn default_buddha() -> PathBuf {
    buddha_core::path_resolver::buddha_home()
}

fn ensure_dir(p: &PathBuf) -> anyhow::Result<()> {
    fs::create_dir_all(p)?;
    Ok(())
}

fn doctor_warnings(base: &Path) -> Vec<serde_json::Value> {
    fn size(path: &Path) -> u64 {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return 0;
        };
        if !meta.is_dir() {
            return meta.len();
        }
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| size(&e.path()))
            .sum()
    }
    let mut warnings = Vec::new();
    let known = [
        "xml-p5",
        "tipitaka-xml",
        "GRETIL",
        "SARIT-corpus",
        "MUKTABODHA",
        "SHINZEN",
        "SHOKU_SHINZEN",
        "KOBO_ZENSHU",
        "TEIHON_KOBO_ZENSHU",
        "cache",
        "bin",
    ];
    let mut backups = Vec::new();
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let trimmed = name.trim();
        let path = entry.path();
        if trimmed != name && known.contains(&trimmed) && base.join(trimmed).exists() {
            warnings.push(serde_json::json!({"code":"duplicate_name", "path":path, "message":"Whitespace variant duplicates a known entry; inspect and remove the unwanted copy manually."}));
        }
        if name.starts_with("bin-before-") || name == "install-backups" {
            backups.push(serde_json::json!({"path":path, "sizeBytes":size(&path)}));
        }
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) && !path.exists() {
            warnings.push(serde_json::json!({"code":"broken_symlink", "path":path, "target":fs::read_link(&path).ok(), "message":"Inspect the link and its target; remove or repair the link manually."}));
        }
    }
    if !backups.is_empty() {
        let total: u64 = backups.iter().filter_map(|v| v["sizeBytes"].as_u64()).sum();
        warnings.push(serde_json::json!({"code":"old_backups", "entries":backups, "sizeBytes":total, "message":"Inspect old backups and remove unwanted copies manually."}));
    }
    let old_log = base.join("daizo-mcp.log");
    if old_log.exists() {
        warnings.push(serde_json::json!({"code":"old_log", "path":old_log, "message":"Inspect and remove the old log manually if no longer needed."}));
    }
    for entry in fs::read_dir(base.join("cache"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("-index.json"))
        {
            continue;
        }
        if let Some(sample_paths) =
            buddha_core::fast_search::load_index_sample_paths_readonly(&path, 10)
        {
            for p in sample_paths {
                if !Path::new(&p).exists() {
                    warnings.push(serde_json::json!({"code":"stale_index_path", "index":path, "path":p, "message":"Rebuild the affected index after checking corpus paths."}));
                }
            }
        } else if let Ok(contents) = fs::read(&path) {
            if let Ok(serde_json::Value::Array(entries)) =
                serde_json::from_slice::<serde_json::Value>(&contents)
            {
                for item in entries.iter().take(10) {
                    if let Some(p) = item.get("path").and_then(|v| v.as_str()) {
                        if !Path::new(p).exists() {
                            warnings.push(serde_json::json!({"code":"stale_index_path", "index":path, "path":p, "message":"Rebuild the affected index after checking corpus paths."}));
                        }
                    }
                }
            }
        }
    }
    warnings
}

fn update_installed_binary(root: &Path) -> PathBuf {
    root.join("bin").join("buddha")
}

fn run(cmd: &str, args: &[&str], cwd: Option<&PathBuf>) -> bool {
    progress!("[exec] {} {}", cmd, args.join(" "));
    let mut c = Command::new(cmd);
    c.args(args);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    // Enable progress output for git commands
    if cmd == "git" {
        c.stdout(std::process::Stdio::inherit());
        c.stderr(std::process::Stdio::inherit());
    }
    let result = c.status().map(|s| s.success()).unwrap_or(false);
    if result {
        progress!("[exec] {} completed successfully", cmd);
    } else {
        progress!("[exec] {} failed", cmd);
    }
    result
}

fn is_mcp_compat_executable_name(name: &str) -> bool {
    let lowered = name.to_lowercase();
    lowered == "buddha-mcp"
        || lowered == "buddha-mcp.exe"
        || lowered == "daizo-mcp"
        || lowered == "daizo-mcp.exe"
}

fn should_run_mcp_compat_alias() -> bool {
    std::env::args_os()
        .next()
        .and_then(|p| {
            std::path::Path::new(&p)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
        })
        .map(|name| is_mcp_compat_executable_name(&name))
        .unwrap_or(false)
}

fn main() {
    // Initialize optional repo policy from env (rate limits / future robots compliance)
    buddha_core::repo::init_policy_from_env();
    if should_run_mcp_compat_alias() {
        if let Err(e) = buddha_mcp::run_stdio_server() {
            eprintln!("error: {:#}", e);
            std::process::exit(EXIT_ERROR);
        }
        return;
    }
    quiet_on_closed_pipe();
    let code = run_cli();
    std::process::exit(code);
}

/// `buddha … | head` のように読み手が先に閉じたら、誤りを出さずに終わる。
fn quiet_on_closed_pipe() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info.payload().downcast_ref::<String>();
        if message.is_some_and(|m| {
            m.starts_with("failed printing to stdout") && m.contains("Broken pipe")
        }) {
            std::process::exit(0);
        }
        report(info);
    }));
}

impl Commands {
    /// 活字叢書の命令なら、叢書と操作に分ける。
    fn print_corpus(
        &self,
    ) -> Option<(
        &'static buddha_core::print_corpus::PrintCorpus,
        cmd::print_corpus::PrintCommand<'_>,
    )> {
        use buddha_core::print_corpus::{KOBO_ZENSHU, SHINZEN, SHOKU_SHINZEN, TEIHON_KOBO_ZENSHU};
        use cmd::print_corpus::PrintCommand as P;
        Some(match self {
            Commands::ShinzenTitleSearch(a) => (&SHINZEN, P::TitleSearch(a)),
            Commands::ShinzenFetch(a) => (&SHINZEN, P::Fetch(a)),
            Commands::ShinzenSearch(a) => (&SHINZEN, P::Search(a)),
            Commands::ShinzenPipeline(a) => (&SHINZEN, P::Pipeline(a)),
            Commands::ShinzenWorkCatalog(a) => (&SHINZEN, P::WorkCatalog(a)),
            Commands::ShinzenCorrections(a) => (&SHINZEN, P::Corrections(a)),
            Commands::ShokuShinzenTitleSearch(a) => (&SHOKU_SHINZEN, P::TitleSearch(a)),
            Commands::ShokuShinzenFetch(a) => (&SHOKU_SHINZEN, P::Fetch(a)),
            Commands::ShokuShinzenSearch(a) => (&SHOKU_SHINZEN, P::Search(a)),
            Commands::ShokuShinzenPipeline(a) => (&SHOKU_SHINZEN, P::Pipeline(a)),
            Commands::ShokuShinzenWorkCatalog(a) => (&SHOKU_SHINZEN, P::WorkCatalog(a)),
            Commands::ShokuShinzenCorrections(a) => (&SHOKU_SHINZEN, P::Corrections(a)),
            Commands::KoboZenshuTitleSearch(a) => (&KOBO_ZENSHU, P::TitleSearch(a)),
            Commands::KoboZenshuFetch(a) => (&KOBO_ZENSHU, P::Fetch(a)),
            Commands::KoboZenshuSearch(a) => (&KOBO_ZENSHU, P::Search(a)),
            Commands::KoboZenshuPipeline(a) => (&KOBO_ZENSHU, P::Pipeline(a)),
            Commands::KoboZenshuWorkCatalog(a) => (&KOBO_ZENSHU, P::WorkCatalog(a)),
            Commands::KoboZenshuCorrections(a) => (&KOBO_ZENSHU, P::Corrections(a)),
            Commands::TeihonKoboZenshuTitleSearch(a) => (&TEIHON_KOBO_ZENSHU, P::TitleSearch(a)),
            Commands::TeihonKoboZenshuFetch(a) => (&TEIHON_KOBO_ZENSHU, P::Fetch(a)),
            Commands::TeihonKoboZenshuSearch(a) => (&TEIHON_KOBO_ZENSHU, P::Search(a)),
            Commands::TeihonKoboZenshuPipeline(a) => (&TEIHON_KOBO_ZENSHU, P::Pipeline(a)),
            Commands::TeihonKoboZenshuWorkCatalog(a) => (&TEIHON_KOBO_ZENSHU, P::WorkCatalog(a)),
            Commands::TeihonKoboZenshuCorrections(a) => (&TEIHON_KOBO_ZENSHU, P::Corrections(a)),
            _ => return None,
        })
    }
}

impl Commands {
    /// 手元の叢書を一つ引く命令なら、その検索を組み立てる。
    fn local_search(&self, global_json: bool) -> Option<LocalSearch> {
        if let Commands::CbetaSearch {
            query,
            max_results,
            offset,
            max_matches_per_file,
            refine,
            json,
        } = self
        {
            return Some(LocalSearch {
                source: "cbeta".into(),
                query: query.clone(),
                loose: false,
                max_results: *max_results,
                offset: *offset,
                max_matches_per_file: *max_matches_per_file,
                collection: None,
                refine: refine.clone(),
                json: should_output_json(global_json, *json),
            });
        }
        if let Some((corpus, cmd::print_corpus::PrintCommand::Search(a))) = self.print_corpus() {
            return Some(a.local_search(corpus, should_output_json(global_json, a.json)));
        }
        let source = match self {
            Commands::GretilSearch { .. } => "gretil",
            Commands::SaritSearch { .. } => "sarit",
            Commands::MuktabodhaSearch { .. } => "muktabodha",
            Commands::ResearchSearch { .. } => "research",
            Commands::TipitakaSearch { .. } => "tipitaka",
            _ => return None,
        };
        let found = match self {
            Commands::ResearchSearch { collection, .. } => collection.clone(),
            _ => None,
        };
        match self {
            Commands::GretilSearch {
                query,
                loose,
                max_results,
                offset,
                max_matches_per_file,
                refine,
                json,
            }
            | Commands::SaritSearch {
                query,
                loose,
                max_results,
                offset,
                max_matches_per_file,
                refine,
                json,
            }
            | Commands::MuktabodhaSearch {
                query,
                loose,
                max_results,
                offset,
                max_matches_per_file,
                refine,
                json,
            }
            | Commands::TipitakaSearch {
                query,
                loose,
                max_results,
                offset,
                max_matches_per_file,
                refine,
                json,
            }
            | Commands::ResearchSearch {
                query,
                loose,
                max_results,
                offset,
                max_matches_per_file,
                refine,
                json,
                ..
            } => Some(LocalSearch {
                source: source.into(),
                query: query.clone(),
                loose: *loose,
                max_results: *max_results,
                offset: *offset,
                max_matches_per_file: *max_matches_per_file,
                collection: found,
                refine: refine.clone(),
                json: should_output_json(global_json, *json),
            }),
            _ => None,
        }
    }
}

/// Fetch subcommand for an ID by its prefix (used by `buddha fetch <ID>`).
fn fetch_command_for_id(id: &str) -> Option<&'static str> {
    match buddha_core::detect_source(id)? {
        "cbeta" => Some("cbeta-fetch"),
        "tipitaka" => Some("tipitaka-fetch"),
        "shinzen" => Some("shinzen-fetch"),
        "shoku_shinzen" => Some("shoku-shinzen-fetch"),
        "kobo_zenshu" => Some("kobo-zenshu-fetch"),
        "teihon_kobo_zenshu" => Some("teihon-kobo-zenshu-fetch"),
        "gretil" => Some("gretil-fetch"),
        "jozen" => Some("jozen-fetch"),
        "sat" => Some("sat-fetch"),
        "sati" => Some("sati-fetch"),
        _ => None,
    }
}

/// Accept the shapes agents naturally type and map them onto the strict subcommands:
/// `buddha fetch <ID> …` → the corpus fetch for that ID prefix, `buddha search --source X …`
/// → `X-search …`, and a bare first argument → `--query` (search/resolve/catalog/pipeline)
/// or `--id` (fetch).
fn normalize_argv(mut argv: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some(sub_ix) = argv
        .iter()
        .skip(1)
        .position(|a| !a.to_string_lossy().starts_with('-'))
        .map(|i| i + 1)
    else {
        return argv;
    };
    let bare_next = |argv: &Vec<std::ffi::OsString>| {
        argv.get(sub_ix + 1)
            .map(|a| a.to_string_lossy().to_string())
            .filter(|a| !a.starts_with("--"))
    };
    let sub = argv[sub_ix].to_string_lossy().to_string();
    if sub == "fetch" {
        if argv.iter().any(|a| a == "--help" || a == "-h") {
            return argv;
        }
        let positional: Vec<_> = argv
            .iter()
            .skip(sub_ix + 1)
            .take_while(|a| !a.to_string_lossy().starts_with('-'))
            .collect();
        if positional.len() > 1
            || positional.first().is_some_and(|id| {
                id.to_string_lossy().contains('@')
                    || id
                        .to_string_lossy()
                        .rsplit_once(':')
                        .is_some_and(|(_, n)| n.parse::<usize>().is_ok())
            })
        {
            return argv;
        }

        let id = bare_next(&argv).or_else(|| {
            argv.iter()
                .position(|a| a == "--id")
                .and_then(|i| argv.get(i + 1))
                .map(|a| a.to_string_lossy().to_string())
        });
        let explicit_source = argv
            .iter()
            .position(|a| a == "--source")
            .and_then(|i| argv.get(i + 1))
            .map(|a| a.to_string_lossy().replace('-', "_"));
        if explicit_source.is_some() {
            if let Some(i) = argv.iter().position(|a| a == "--id") {
                argv.remove(i);
            }
            return argv;
        }
        let cmd = id.as_deref().and_then(fetch_command_for_id);
        // Non-prefixed local stems use cross-corpus lookup, with a failing status when absent.
        if cmd.is_none() {
            if let Some(i) = argv.iter().position(|a| a == "--id") {
                argv.remove(i);
            }
            return argv;
        }
        argv[sub_ix] = cmd.unwrap().into();
        if bare_next(&argv).is_some() {
            argv.insert(
                sub_ix + 1,
                match cmd {
                    Some("jozen-fetch") => "--lineno",
                    Some("sat-fetch") => "--useid",
                    Some(_) => "--id",
                    None => "--query",
                }
                .into(),
            );
        } else if matches!(cmd, Some("jozen-fetch" | "sat-fetch")) {
            if let Some(i) = argv.iter().position(|a| a == "--id") {
                argv[i] = if cmd == Some("jozen-fetch") {
                    "--lineno"
                } else {
                    "--useid"
                }
                .into();
            }
        } else if cmd.is_none() {
            if let Some(i) = argv.iter().position(|a| a == "--id") {
                argv[i] = "--query".into();
            }
        }
        return argv;
    }
    if sub == "search" {
        if let Some(i) = argv.iter().position(|a| a == "--source") {
            if let Some(src) = argv
                .get(i + 1)
                .map(|a| a.to_string_lossy().replace('_', "-"))
            {
                if src != "all" && src != "local" && !src.contains(',') {
                    argv.drain(i..=i + 1);
                    argv[sub_ix] = format!("{}-search", src).into();
                }
            }
        }
    }
    let sub = argv[sub_ix].to_string_lossy().to_string();
    if bare_next(&argv).is_some() {
        let takes_id = matches!(
            sub.as_str(),
            "cbeta-fetch"
                | "gretil-fetch"
                | "sarit-fetch"
                | "muktabodha-fetch"
                | "research-fetch"
                | "tipitaka-fetch"
                | "shinzen-fetch"
                | "shoku-shinzen-fetch"
                | "kobo-zenshu-fetch"
                | "teihon-kobo-zenshu-fetch"
                | "tibetan-fetch"
                | "sati-fetch"
                | "outline"
        );
        let takes_query = (sub.ends_with("-search") && sub != "batch-search")
            || sub.ends_with("-pipeline")
            || sub.ends_with("-work-catalog")
            || sub == "resolve"
            || sub == "trace"
            || sub == "search";
        if takes_id {
            argv.insert(sub_ix + 1, "--id".into());
        } else if takes_query {
            // 引用符で囲まずに並べた語も、まとめて一つの検索語にする。
            let is_word = |a: &std::ffi::OsString| {
                let a = a.to_string_lossy();
                !a.starts_with('-') || (a.len() > 2 && !a.starts_with("--"))
            };
            let words = argv[sub_ix + 1..].iter().take_while(|a| is_word(a));
            let words: Vec<_> = words.cloned().collect();
            let query = words.join(std::ffi::OsStr::new(" "));
            argv.splice(sub_ix + 1..=sub_ix + words.len(), ["--query".into(), query]);
        }
    }
    argv
}

fn run_cli() -> i32 {
    let raw_args: Vec<_> = env::args_os().collect();
    let cli = match Cli::try_parse_from(normalize_argv(raw_args)) {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            if code == 0 {
                let _ = error.print();
            } else {
                let json = should_output_json(env::args_os().any(|arg| arg == "--json"), false);
                let message = error
                    .to_string()
                    .replace("--context-lines", "--context-before / --context-after");
                output_error(message.trim(), "INVALID_ARGUMENT", json);
            }
            return code;
        }
    };

    let indic_query = match &cli.command {
        Commands::GretilSearch { query, loose, .. }
        | Commands::SaritSearch { query, loose, .. }
        | Commands::MuktabodhaSearch { query, loose, .. }
        | Commands::ResearchSearch { query, loose, .. }
        | Commands::TipitakaSearch { query, loose, .. }
        | Commands::GretilPipeline { query, loose, .. } => Some((query, loose)),
        _ => None,
    };
    if indic_query
        .is_some_and(|(q, loose)| *loose && buddha_core::text_utils::indic_query_is_regex(q))
    {
        output_error(
            "--loose cannot be combined with a regex query",
            "INVALID_ARGUMENT",
            should_output_json(cli.json, false),
        );
        return 2;
    }
    let regex_query = match &cli.command {
        Commands::CbetaSearch { query, .. }
        | Commands::GretilPipeline { query, .. }
        | Commands::TipitakaSearch { query, .. }
        | Commands::GretilSearch { query, .. }
        | Commands::SaritSearch { query, .. }
        | Commands::MuktabodhaSearch { query, .. }
        | Commands::ResearchSearch { query, .. } => Some(query.as_str()),
        other => match other.print_corpus() {
            Some((_, cmd::print_corpus::PrintCommand::Search(a))) => Some(a.query.as_str()),
            _ => None,
        },
    };
    if let Some(query) = regex_query.filter(|q| buddha_core::text_utils::looks_like_user_regex(q)) {
        if let Err(error) = regex::Regex::new(query) {
            output_error(
                &format!("Invalid regex: {error}"),
                "INVALID_ARGUMENT",
                should_output_json(cli.json, false),
            );
            return 2;
        }
    }

    // Set global quiet flag
    if cli.quiet {
        QUIET.store(true, Ordering::Relaxed);
    }
    if cli.text
        || env::var("BUDDHA_TEXT")
            .map(|v| v == "1" || v == "true")
            .unwrap_or(false)
    {
        TEXT.store(true, Ordering::Relaxed);
    }

    // Determine effective JSON mode from global flag
    let global_json =
        should_output_json(cli.json, false) || std::env::args_os().any(|arg| arg == "--json");

    // Transparent resident daemon forwarding: if `buddha daemon` is running on this BUDDHA_DIR,
    // route read-only local query commands over the Unix socket to reuse warm mmaps (~1ms).
    let daemon_query: Option<cmd::daemon::DaemonQuery> = match &cli.command {
        Commands::Search {
            query,
            source,
            max_results,
            offset,
            loose,
            max_matches_per_file,
            refine,
        } => Some(cmd::daemon::DaemonQuery::Search {
            query: query.clone(),
            source: source.clone(),
            max_results: *max_results,
            offset: *offset,
            loose: *loose,
            max_matches_per_file: *max_matches_per_file,
            refine: refine.clone(),
            json: should_output_json(global_json, false),
        }),
        Commands::Trace {
            passage,
            source,
            scope,
            max_results,
            sort,
        } => Some(cmd::daemon::DaemonQuery::Trace {
            text: passage.clone(),
            source: source.clone(),
            scope: scope.clone(),
            max_results: *max_results,
            by_date: sort == "date",
            json: should_output_json(global_json, false),
        }),
        Commands::BatchSearch {
            queries,
            positional,
            source,
            loose,
            max_results,
            max_matches_per_file,
            json,
        } => {
            let mut all_q = queries.clone();
            all_q.extend(positional.iter().cloned());
            all_q.retain(|q| !q.trim().is_empty());
            (!all_q.is_empty()).then_some(cmd::daemon::DaemonQuery::BatchSearch {
                queries: all_q,
                source: source.clone(),
                loose: *loose,
                max_results: *max_results,
                max_matches_per_file: *max_matches_per_file,
                json: should_output_json(global_json, *json),
            })
        }
        Commands::Outline {
            id,
            source,
            depth,
            query,
            json,
        } => Some(cmd::daemon::DaemonQuery::Outline {
            id: id.clone(),
            source: source.clone(),
            depth: *depth,
            query: query.clone(),
            json: should_output_json(global_json, *json),
        }),
        Commands::Fetch {
            ids,
            source,
            max_chars,
            lb,
            line_number,
            context_before,
            context_after,
            start_char,
        } => Some(cmd::daemon::DaemonQuery::Fetch {
            ids: ids.clone(),
            source: source.clone(),
            max_chars: *max_chars,
            lb: lb.clone(),
            line_number: *line_number,
            context_before: *context_before,
            context_after: *context_after,
            start_char: *start_char,
            json: should_output_json(global_json, false),
        }),
        Commands::Verify {
            id,
            quote,
            lb,
            line_number,
            source,
            include_notes,
        } => Some(cmd::daemon::DaemonQuery::Verify {
            id: id.clone(),
            quote: quote.clone(),
            lb: lb.clone(),
            line_number: *line_number,
            source: source.clone(),
            include_notes: *include_notes,
            json: should_output_json(global_json, false),
        }),
        other => other
            .local_search(global_json)
            .map(cmd::daemon::DaemonQuery::LocalSearch),
    };
    if let Some(dq) = daemon_query {
        if let Some((exit_code, stdout, stderr)) = cmd::daemon::try_forward(dq) {
            if !stdout.is_empty() {
                let _ = io::stdout().write_all(stdout.as_bytes());
                let _ = io::stdout().flush();
            }
            if !stderr.is_empty() {
                let _ = io::stderr().write_all(stderr.as_bytes());
                let _ = io::stderr().flush();
            }
            return exit_code;
        }
    }

    let local_corpus = match &cli.command {
        Commands::CbetaTitleSearch { .. }
        | Commands::CbetaFetch { .. }
        | Commands::CbetaPipeline { .. }
        | Commands::CbetaSearch { .. } => Some(("Cbeta", cbeta_root())),
        Commands::TipitakaTitleSearch { .. }
        | Commands::TipitakaFetch { .. }
        | Commands::TipitakaSearch { .. } => Some(("Tipitaka", tipitaka_root())),
        Commands::GretilTitleSearch { .. }
        | Commands::GretilFetch { .. }
        | Commands::GretilPipeline { .. }
        | Commands::GretilSearch { .. } => Some(("Gretil", gretil_root())),
        Commands::SaritTitleSearch { .. }
        | Commands::SaritFetch { .. }
        | Commands::SaritSearch { .. } => Some(("Sarit", sarit_root())),
        Commands::MuktabodhaTitleSearch { .. }
        | Commands::MuktabodhaFetch { .. }
        | Commands::MuktabodhaSearch { .. } => Some(("Muktabodha", muktabodha_root())),
        Commands::ResearchTitleSearch { .. }
        | Commands::ResearchFetch { .. }
        | Commands::ResearchSearch { .. } => Some(("Research", research_root())),
        other => other
            .print_corpus()
            .map(|(corpus, _)| (corpus.label, corpus.tei_root())),
    };

    let result: anyhow::Result<()> = (|| {
        if let Some((name, root)) = local_corpus {
            if !root.exists() {
                anyhow::bail!(
                    "{} data unavailable; run buddha init or install the corpus",
                    name
                );
            }
        }
        if let Some((corpus, command)) = cli.command.print_corpus() {
            return cmd::print_corpus::run(corpus, command, |json| {
                should_output_json(cli.json, json)
            });
        }
        match cli.command {
            Commands::Search {
                query,
                source,
                max_results,
                offset,
                loose,
                max_matches_per_file,
                refine,
            } => {
                let value = cmd::local_search::search_all(
                    query,
                    source,
                    max_results,
                    offset,
                    loose,
                    max_matches_per_file,
                    refine,
                )?;
                cmd::common::print_operation(value, should_output_json(global_json, false))?;
            }
            Commands::Trace {
                passage,
                source,
                scope,
                max_results,
                sort,
            } => {
                let value = buddha_core::operations::trace(
                    &passage,
                    source.as_deref(),
                    &scope,
                    max_results,
                    sort == "date",
                )
                .map_err(anyhow::Error::msg)?;
                cmd::common::print_operation(value, should_output_json(global_json, false))?;
            }
            Commands::BatchSearch {
                queries,
                positional,
                source,
                loose,
                max_results,
                max_matches_per_file,
                json,
            } => {
                let mut all_q = queries;
                all_q.extend(positional);
                all_q.retain(|q| !q.trim().is_empty());
                if all_q.is_empty() {
                    anyhow::bail!(
                        "invalid argument: provide at least one query via --queries or positional arguments"
                    );
                }
                cmd::common::print_operation(
                    buddha_core::operations::batch_search(
                        &all_q,
                        source.as_deref(),
                        max_results,
                        max_matches_per_file,
                        loose,
                    ),
                    should_output_json(global_json, json),
                )?;
            }
            Commands::Outline {
                id,
                source,
                depth,
                query,
                json,
            } => {
                let value = buddha_core::operations::outline_local(
                    &id,
                    source.as_deref(),
                    depth,
                    query.as_deref(),
                )
                .map_err(anyhow::Error::msg)?;
                cmd::common::print_operation(value, should_output_json(global_json, json))?;
            }
            Commands::Daemon {
                action,
                background,
                json,
            } => {
                let use_json = should_output_json(global_json, json);
                match action.as_str() {
                    "start" => {
                        if background {
                            cmd::daemon::start_background(use_json)?;
                        } else {
                            cmd::daemon::run_foreground(use_json)?;
                        }
                    }
                    "stop" => cmd::daemon::stop(use_json)?,
                    "status" => cmd::daemon::status(use_json)?,
                    _ => anyhow::bail!(
                        "invalid argument: daemon action must be start, stop, or status"
                    ),
                }
            }
            Commands::Fetch {
                ids,
                source,
                max_chars,
                lb,
                line_number,
                context_before,
                context_after,
                start_char,
            } => {
                let source = source.map(|s| s.replace('-', "_"));
                let options = buddha_core::operations::FetchOptions {
                    lb,
                    line_number,
                    context_before,
                    context_after,
                    start_char,
                };
                let value = if ids.len() == 1 {
                    let item = buddha_core::operations::fetch_local_with_options(
                        &ids[0],
                        source.as_deref(),
                        max_chars,
                        &options,
                    )
                    .map_err(|e| {
                        if e.starts_with("invalid argument:") {
                            anyhow::anyhow!("{e}")
                        } else {
                            anyhow::anyhow!("text not found: {e}")
                        }
                    })?;
                    serde_json::json!({"results":[item]})
                } else {
                    buddha_core::operations::fetch_many_with_options(
                        &ids,
                        source.as_deref(),
                        max_chars,
                        &options,
                    )
                    .map_err(anyhow::Error::msg)?
                };
                cmd::common::print_operation(value, should_output_json(global_json, false))?;
            }
            Commands::Verify {
                id,
                quote,
                lb,
                line_number,
                source,
                include_notes,
            } => {
                let value = buddha_core::operations::verify_with_options(
                    &id,
                    &quote,
                    lb.as_deref(),
                    line_number,
                    source.as_deref(),
                    include_notes,
                )
                .map_err(anyhow::Error::msg)?;
                cmd::common::print_operation(value, should_output_json(global_json, false))?;
            }
            Commands::Mcp {} => {
                return buddha_mcp::run_stdio_server();
            }
            Commands::Init { base } => {
                // Display startup message with colored output
                progress!("\x1b[33m📥 First-time setup requires downloading Buddhist texts. This may take several minutes...\x1b[0m");

                let base_dir = base.unwrap_or(default_buddha());
                ensure_dir(&base_dir)?;
                // ensure data via shared helpers
                let cbeta_dir = base_dir.join("xml-p5");
                if !buddha_core::repo::ensure_cbeta_data_at(&cbeta_dir) {
                    anyhow::bail!("failed to ensure CBETA data");
                }
                let tipitaka_dir = base_dir.join("tipitaka-xml");
                if !buddha_core::repo::ensure_tipitaka_data_at(&tipitaka_dir) {
                    anyhow::bail!("failed to ensure Tipitaka data");
                }
                let sarit_dir = base_dir.join("SARIT-corpus");
                if !buddha_core::repo::ensure_sarit_data_at(&sarit_dir) {
                    anyhow::bail!("failed to ensure SARIT data");
                }
                // build indices
                progress!("[init] Building CBETA index...");
                let cbeta_entries = build_cbeta_index(&cbeta_dir);
                progress!("[init] Found {} CBETA entries", cbeta_entries.len());

                progress!("[init] Building Tipitaka index...");
                let tipitaka_entries = build_index(&tipitaka_dir.join("romn"), Some("romn"));
                progress!("[init] Found {} Tipitaka entries", tipitaka_entries.len());

                progress!("[init] Building SARIT index...");
                let sarit_entries = build_sarit_index(&sarit_dir);
                progress!("[init] Found {} SARIT entries", sarit_entries.len());

                let cache_dir = base_dir.join("cache");
                fs::create_dir_all(&cache_dir)?;
                let cbeta_out = cache_dir.join("cbeta-index.json");
                let tipitaka_out = cache_dir.join("tipitaka-index.json");
                let sarit_out = cache_dir.join("sarit-index.json");
                write_index_entries_with_bin(&cbeta_out, &cbeta_entries);
                write_index_entries_with_bin(&tipitaka_out, &tipitaka_entries);
                write_index_entries_with_bin(&sarit_out, &sarit_entries);
                println!(
                    "[init] cbeta-index: {} ({} entries)",
                    cbeta_out.to_string_lossy(),
                    cbeta_entries.len()
                );
                println!(
                    "[init] tipitaka-index: {} ({} entries)",
                    tipitaka_out.to_string_lossy(),
                    tipitaka_entries.len()
                );
                println!(
                    "[init] sarit-index: {} ({} entries)",
                    sarit_out.to_string_lossy(),
                    sarit_entries.len()
                );
            }
            Commands::CbetaTitleSearch { query, limit, json } => {
                cmd_cbeta::cbeta_title_search(
                    &query,
                    limit,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::CbetaFetch {
                id,
                query,
                part,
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
                lb,
                context_before,
                context_after,
                context_lines,
                json,
            } => {
                let tmp = Commands::CbetaFetch {
                    id,
                    query,
                    part,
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
                    lb,
                    context_before,
                    context_after,
                    context_lines,
                    json: should_output_json(global_json, json),
                };
                cmd_cbeta::cbeta_fetch(&tmp)?;
            }
            Commands::CbetaPipeline {
                query,
                max_results,
                offset,
                max_matches_per_file,
                context_before,
                context_after,
                autofetch,
                auto_fetch_files,
                auto_fetch_matches,
                include_match_line,
                include_highlight_snippet,
                min_snippet_len,
                highlight,
                highlight_regex,
                highlight_prefix,
                highlight_suffix,
                snippet_prefix,
                snippet_suffix,
                full,
                include_notes,
                json,
            } => {
                let tmp = Commands::CbetaPipeline {
                    query,
                    max_results,
                    offset,
                    max_matches_per_file,
                    context_before,
                    context_after,
                    autofetch,
                    auto_fetch_files,
                    auto_fetch_matches,
                    include_match_line,
                    include_highlight_snippet,
                    min_snippet_len,
                    highlight,
                    highlight_regex,
                    highlight_prefix,
                    highlight_suffix,
                    snippet_prefix,
                    snippet_suffix,
                    full,
                    include_notes,
                    json: should_output_json(global_json, json),
                };
                cmd_cbeta::cbeta_pipeline(&tmp)?;
            }
            Commands::GretilTitleSearch { query, limit, json } => {
                cmd_gretil::gretil_title_search(
                    &query,
                    limit,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::GretilFetch {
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
            } => {
                let tmp = Commands::GretilFetch {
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
                    json: should_output_json(global_json, json),
                };
                cmd_gretil::gretil_fetch(&tmp)?;
            }
            Commands::GretilPipeline {
                query,
                loose,
                max_results,
                offset,
                max_matches_per_file,
                context_before,
                context_after,
                autofetch,
                auto_fetch_files,
                auto_fetch_matches,
                include_match_line,
                include_highlight_snippet,
                min_snippet_len,
                highlight,
                highlight_regex,
                highlight_prefix,
                highlight_suffix,
                snippet_prefix,
                snippet_suffix,
                full,
                include_notes,
                json,
            } => {
                let tmp = Commands::GretilPipeline {
                    query,
                    loose,
                    max_results,
                    offset,
                    max_matches_per_file,
                    context_before,
                    context_after,
                    autofetch,
                    auto_fetch_files,
                    auto_fetch_matches,
                    include_match_line,
                    include_highlight_snippet,
                    min_snippet_len,
                    highlight,
                    highlight_regex,
                    highlight_prefix,
                    highlight_suffix,
                    snippet_prefix,
                    snippet_suffix,
                    full,
                    include_notes,
                    json: should_output_json(global_json, json),
                };
                cmd_gretil::gretil_pipeline(&tmp)?;
            }
            Commands::MuktabodhaTitleSearch { query, limit, json } => {
                cmd_muktabodha::muktabodha_title_search(
                    &query,
                    limit,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::MuktabodhaFetch {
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
            } => {
                let tmp = Commands::MuktabodhaFetch {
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
                    json: should_output_json(global_json, json),
                };
                cmd_muktabodha::muktabodha_fetch(&tmp)?;
            }
            Commands::ResearchTitleSearch {
                query,
                collection,
                limit,
                json,
            } => {
                cmd_research::research_title_search(
                    &query,
                    collection.as_deref(),
                    limit,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::ResearchFetch {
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
            } => {
                let tmp = Commands::ResearchFetch {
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
                    json: should_output_json(global_json, json),
                };
                cmd_research::research_fetch(&tmp)?;
            }
            Commands::SaritTitleSearch { query, limit, json } => {
                cmd_sarit::sarit_title_search(
                    &query,
                    limit,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::SaritFetch {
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
            } => {
                let tmp = Commands::SaritFetch {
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
                    json: should_output_json(global_json, json),
                };
                cmd_sarit::sarit_fetch(&tmp)?;
            }
            Commands::ShokuShinzenIndex { root, out } => {
                cmd::print_corpus::legacy_index(
                    &buddha_core::print_corpus::SHOKU_SHINZEN,
                    root,
                    out,
                )?;
            }
            Commands::SatSearch {
                query,
                rows,
                offs,
                exact,
                titles_only,
                fields,
                fq,
                vol,
                work,
                autofetch,
                start_char,
                max_chars,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::sat::sat_search(
                    &query,
                    rows,
                    offs,
                    exact,
                    titles_only,
                    &fields,
                    &fq,
                    vol.as_deref(),
                    work.as_deref(),
                    autofetch,
                    start_char,
                    max_chars,
                    json,
                )?;
                return Ok(());
            }
            Commands::SatFetch {
                url,
                useid,
                start_char,
                max_chars,
                find,
                context_chars,
                json,
            } => {
                let json = should_output_json(global_json, json);
                if url.is_none() && useid.is_none() {
                    anyhow::bail!("sat-fetch requires --useid or --url");
                }
                cmd::sat::sat_fetch(
                    url.as_ref(),
                    useid.as_ref(),
                    start_char,
                    max_chars,
                    find.as_deref(),
                    context_chars,
                    json,
                )?;
                return Ok(());
            }
            Commands::SatDetail {
                useid,
                key,
                start_char,
                max_chars,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::sat::sat_detail(&useid, &key, start_char, max_chars, json)?;
                return Ok(());
            }
            Commands::SatPipeline {
                query,
                rows,
                offs,
                fields,
                fq,
                vol,
                work,
                start_char,
                max_chars,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::sat::sat_pipeline(
                    &query,
                    rows,
                    offs,
                    &fields,
                    &fq,
                    vol.as_deref(),
                    work.as_deref(),
                    start_char,
                    max_chars,
                    json,
                )?;
            }
            Commands::SatiSearch {
                query,
                vol,
                toc,
                pages,
                limit,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::sati::sati_search(query.as_deref(), vol.as_deref(), toc, pages, limit, json)?;
            }
            Commands::SatiFetch {
                id,
                vol,
                page,
                download,
                width,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::sati::sati_fetch(
                    id.as_deref(),
                    vol.as_deref(),
                    page.as_deref(),
                    download,
                    width,
                    json,
                )?;
            }
            Commands::CbetaIndex { root, out } => {
                let default_base = default_buddha().join("xml-p5");
                let base = root.unwrap_or(default_base.clone());

                if !base.exists() {
                    anyhow::bail!("CBETA data unavailable; run buddha init or install the corpus");
                }

                let entries = build_cbeta_index(&base);
                let outp = out.unwrap_or(default_buddha().join("cache").join("cbeta-index.json"));
                if let Some(parent) = outp.parent() {
                    fs::create_dir_all(parent)?;
                }
                write_index_entries_with_bin(&outp, &entries);
                println!(
                    "{}",
                    serde_json::to_string(&IndexResult {
                        count: entries.len(),
                        out: outp.to_string_lossy().as_ref()
                    })?
                );
            }
            Commands::TipitakaIndex { root, out } => {
                let default_base = default_buddha().join("tipitaka-xml");
                let base = root.unwrap_or(default_base.clone());

                if !base.exists() {
                    anyhow::bail!(
                        "Tipitaka data unavailable; run buddha init or install the corpus"
                    );
                }

                let entries = build_tipitaka_index(&base);
                let outp =
                    out.unwrap_or(default_buddha().join("cache").join("tipitaka-index.json"));
                if let Some(parent) = outp.parent() {
                    fs::create_dir_all(parent)?;
                }
                write_index_entries_with_bin(&outp, &entries);
                println!(
                    "{}",
                    serde_json::to_string(&IndexResult {
                        count: entries.len(),
                        out: outp.to_string_lossy().as_ref()
                    })?
                );
            }
            Commands::SaritIndex { root, out } => {
                let default_base = default_buddha().join("SARIT-corpus");
                let base = root.unwrap_or(default_base.clone());

                if !base.exists() {
                    anyhow::bail!("SARIT data unavailable; run buddha init or install the corpus");
                }

                let entries = build_sarit_index(&base);
                let outp = out.unwrap_or(default_buddha().join("cache").join("sarit-index.json"));
                if let Some(parent) = outp.parent() {
                    fs::create_dir_all(parent)?;
                }
                write_index_entries_with_bin(&outp, &entries);
                println!(
                    "{}",
                    serde_json::to_string(&IndexResult {
                        count: entries.len(),
                        out: outp.to_string_lossy().as_ref()
                    })?
                );
            }
            Commands::MuktabodhaIndex { root, out } => {
                let default_base = default_buddha().join("MUKTABODHA");
                let base = root.unwrap_or(default_base.clone());
                // ディレクトリだけは作っておく（実データのDLは install.sh 側）
                let _ = std::fs::create_dir_all(&default_base);

                let entries = build_muktabodha_index(&base);
                let outp =
                    out.unwrap_or(default_buddha().join("cache").join("muktabodha-index.json"));
                if let Some(parent) = outp.parent() {
                    fs::create_dir_all(parent)?;
                }
                write_index_entries_with_bin(&outp, &entries);
                println!(
                    "{}",
                    serde_json::to_string(&IndexResult {
                        count: entries.len(),
                        out: outp.to_string_lossy().as_ref()
                    })?
                );
            }
            Commands::ResearchIndex { root, out } => {
                let base = root.unwrap_or_else(research_root);
                let entries = build_research_index(&base);
                let outp =
                    out.unwrap_or(default_buddha().join("cache").join("research-index.json"));
                if let Some(parent) = outp.parent() {
                    fs::create_dir_all(parent)?;
                }
                write_index_entries_with_bin(&outp, &entries);
                println!(
                    "{}",
                    serde_json::to_string(&IndexResult {
                        count: entries.len(),
                        out: outp.to_string_lossy().as_ref()
                    })?
                );
            }
            Commands::ShinzenIndex { root, out } => {
                cmd::print_corpus::legacy_index(&buddha_core::print_corpus::SHINZEN, root, out)?;
            }
            Commands::TipitakaTitleSearch { query, limit, json } => {
                cmd_tipitaka::tipitaka_title_search(
                    &query,
                    limit,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::TipitakaFetch {
                id,
                query,
                head_index,
                head_query,
                headings_limit,
                highlight,
                highlight_regex,
                highlight_prefix,
                highlight_suffix,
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
            } => {
                let tmp = Commands::TipitakaFetch {
                    id,
                    query,
                    head_index,
                    head_query,
                    headings_limit,
                    highlight,
                    highlight_regex,
                    highlight_prefix,
                    highlight_suffix,
                    start_char,
                    end_char,
                    max_chars,
                    page,
                    page_size,
                    line_number,
                    context_before,
                    context_after,
                    context_lines,
                    json: should_output_json(global_json, json),
                };
                cmd_tipitaka::tipitaka_fetch(&tmp)?;
                return Ok(());
            }
            Commands::IndexRebuild { source } => {
                progress!("\x1b[33m📥 Rebuilding search indexes...\x1b[0m");

                let src = source.to_lowercase();
                let base = default_buddha();
                let cache = base.join("cache");
                fs::create_dir_all(&cache)?;

                let mut summary = serde_json::Map::new();
                let mut rebuilt: Vec<&str> = Vec::new();

                // Delete cache files first
                if src == "cbeta" || src == "all" {
                    let _ = fs::remove_file(cache.join("cbeta-index.json"));
                }
                if src == "tipitaka" || src == "all" {
                    let _ = fs::remove_file(cache.join("tipitaka-index.json"));
                }
                if src == "sarit" || src == "all" {
                    let _ = fs::remove_file(cache.join("sarit-index.json"));
                }
                if src == "muktabodha" || src == "all" {
                    let _ = fs::remove_file(cache.join("muktabodha-index.json"));
                }
                if src == "research" || src == "all" {
                    let _ = fs::remove_file(cache.join("research-index.json"));
                }

                // Call individual index commands
                if src == "cbeta" || src == "all" {
                    progress!("[rebuild] Running cbeta-index...");
                    let cli_path = std::env::current_exe()?;
                    let ok = run(cli_path.to_string_lossy().as_ref(), &["cbeta-index"], None);
                    if ok {
                        rebuilt.push("cbeta");
                        summary.insert("cbeta".to_string(), serde_json::json!("completed"));
                    } else {
                        eprintln!("[error] CBETA index rebuild failed");
                    }
                }

                if src == "tipitaka" || src == "all" {
                    progress!("[rebuild] Running tipitaka-index...");
                    let cli_path = std::env::current_exe()?;
                    let ok = run(
                        cli_path.to_string_lossy().as_ref(),
                        &["tipitaka-index"],
                        None,
                    );
                    if ok {
                        rebuilt.push("tipitaka");
                        summary.insert("tipitaka".to_string(), serde_json::json!("completed"));
                    } else {
                        eprintln!("[error] Tipitaka index rebuild failed");
                    }
                }
                if src == "sarit" || src == "all" {
                    progress!("[rebuild] Running sarit-index...");
                    let cli_path = std::env::current_exe()?;
                    let ok = run(cli_path.to_string_lossy().as_ref(), &["sarit-index"], None);
                    if ok {
                        rebuilt.push("sarit");
                        summary.insert("sarit".to_string(), serde_json::json!("completed"));
                    } else {
                        eprintln!("[error] SARIT index rebuild failed");
                    }
                }
                if src == "muktabodha" || src == "all" {
                    progress!("[rebuild] Running muktabodha-index...");
                    let cli_path = std::env::current_exe()?;
                    let ok = run(
                        cli_path.to_string_lossy().as_ref(),
                        &["muktabodha-index"],
                        None,
                    );
                    if ok {
                        rebuilt.push("muktabodha");
                        summary.insert("muktabodha".to_string(), serde_json::json!("completed"));
                    } else {
                        eprintln!("[error] MUKTABODHA index rebuild failed");
                    }
                }
                if src == "research" || src == "all" {
                    if research_root().is_dir() {
                        progress!("[rebuild] Running research-index...");
                        let cli_path = std::env::current_exe()?;
                        let ok = run(
                            cli_path.to_string_lossy().as_ref(),
                            &["research-index"],
                            None,
                        );
                        if ok {
                            rebuilt.push("research");
                            summary.insert("research".to_string(), serde_json::json!("completed"));
                        } else {
                            eprintln!("[error] RESEARCH index rebuild failed");
                        }
                    } else {
                        summary.insert(
                            "research".to_string(),
                            serde_json::json!("skipped:not-installed"),
                        );
                    }
                }

                // Also rebuild corpus Bloom filters for fast full-text search
                let bloom_targets: Vec<&str> = if src == "all" {
                    vec![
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
                    ]
                } else {
                    vec![src.as_str()]
                };
                let mut bloom_built = serde_json::Map::new();
                let mut photon_built = serde_json::Map::new();
                let mut full_text = serde_json::Map::new();
                for target in bloom_targets {
                    match buddha_core::concord::build(target) {
                        Some(Ok(built)) => {
                            progress!(
                                "[rebuild] Built {} full-text index ({} files, {} MB)",
                                target,
                                built.docs,
                                built.file_bytes >> 20
                            );
                            full_text.insert(target.to_string(), serde_json::json!(built.docs));
                        }
                        Some(Err(e)) => {
                            eprintln!("[error] {target} full-text index failed: {e}");
                        }
                        None => {}
                    }
                    if let Some((path, files)) = buddha_core::build_corpus_bloom_for_source(target)
                    {
                        progress!(
                            "[rebuild] Built {} bloom filter ({} files) -> {}",
                            target,
                            files,
                            path.display()
                        );
                        bloom_built.insert(target.to_string(), serde_json::json!(files));
                    }
                    if let Some((inv_path, norm_path, files)) =
                        buddha_core::build_photon_index_for_source(target)
                    {
                        progress!(
                            "[rebuild] Built {} PHOTON index ({} files) -> {}{}",
                            target,
                            files,
                            inv_path.display(),
                            norm_path
                                .as_ref()
                                .map(|p| format!(" + {}", p.display()))
                                .unwrap_or_default()
                        );
                        photon_built.insert(target.to_string(), serde_json::json!(files));
                    }
                }
                summary.insert("bloom".to_string(), serde_json::Value::Object(bloom_built));
                summary.insert(
                    "photon".to_string(),
                    serde_json::Value::Object(photon_built),
                );
                summary.insert("fullText".to_string(), serde_json::Value::Object(full_text));
                summary.insert("rebuilt".to_string(), serde_json::json!(rebuilt));
                println!("{}", serde_json::to_string(&summary)?);
            }
            Commands::BloomRebuild { source } => {
                let src = source.to_lowercase();
                let targets: Vec<&str> = if src == "all" {
                    vec![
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
                    ]
                } else {
                    vec![src.as_str()]
                };
                let mut summary = serde_json::Map::new();
                for target in targets {
                    progress!("[bloom] Building {} bloom filter...", target);
                    match buddha_core::build_corpus_bloom_for_source(target) {
                        Some((path, files)) => {
                            summary.insert(
                                target.to_string(),
                                serde_json::json!({
                                    "files": files,
                                    "out": path.to_string_lossy()
                                }),
                            );
                        }
                        None => {
                            summary.insert(
                                target.to_string(),
                                serde_json::json!("skipped:not-installed"),
                            );
                        }
                    }
                }
                println!("{}", serde_json::to_string(&summary)?);
            }
            Commands::PhotonRebuild { source } => {
                let src = source.to_lowercase();
                let targets: Vec<&str> = if src == "all" {
                    vec![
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
                    ]
                } else {
                    vec![src.as_str()]
                };
                let mut summary = serde_json::Map::new();
                for target in targets {
                    progress!(
                        "[photon] Building {} inverted + normalized index...",
                        target
                    );
                    match buddha_core::build_photon_index_for_source(target) {
                        Some((inv_path, norm_path, files)) => {
                            summary.insert(
                                target.to_string(),
                                serde_json::json!({
                                    "files": files,
                                    "inv": inv_path.to_string_lossy(),
                                    "norm": norm_path.map(|p| p.to_string_lossy().to_string())
                                }),
                            );
                        }
                        None => {
                            summary.insert(
                                target.to_string(),
                                serde_json::json!("skipped:not-installed"),
                            );
                        }
                    }
                }
                println!("{}", serde_json::to_string(&summary)?);
            }
            Commands::ExtractText { path } => {
                let xml = if let Some(p) = path {
                    fs::read_to_string(p)?
                } else {
                    let mut s = String::new();
                    io::stdin().read_to_string(&mut s)?;
                    s
                };
                let t = extract_text(&xml);
                println!("{}", t);
            }
            Commands::CbetaSearch { .. }
            | Commands::GretilSearch { .. }
            | Commands::SaritSearch { .. }
            | Commands::MuktabodhaSearch { .. }
            | Commands::ResearchSearch { .. }
            | Commands::TipitakaSearch { .. } => {
                if let Some(search) = cli.command.local_search(global_json) {
                    print!("{}", search.run()?);
                }
            }
            Commands::JozenSearch {
                query,
                page,
                max_results,
                max_snippet_chars,
                json,
            } => {
                cmd::jozen::jozen_search(
                    &query,
                    page,
                    max_results,
                    max_snippet_chars,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::JozenFetch {
                lineno,
                start_char,
                max_chars,
                json,
            } => {
                cmd::jozen::jozen_fetch(
                    &lineno,
                    start_char,
                    max_chars,
                    should_output_json(global_json, json),
                )?;
            }
            Commands::TibetanSearch {
                query,
                sources,
                limit,
                exact,
                max_snippet_chars,
                wildcard,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::tibetan::tibetan_search(
                    &query,
                    &sources,
                    limit,
                    exact,
                    max_snippet_chars,
                    wildcard,
                    json,
                )?;
            }
            Commands::TibetanFetch {
                source,
                id,
                url,
                kdb,
                sutra,
                page,
                sutra_type,
                volume,
                max_volumes,
                chunk_start,
                chunk_end,
                start_char,
                max_chars,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::tibetan::tibetan_fetch(
                    source.as_ref(),
                    id.as_ref(),
                    url.as_ref(),
                    kdb.as_ref(),
                    sutra.as_ref(),
                    page.as_ref(),
                    sutra_type.as_ref(),
                    volume.as_ref(),
                    max_volumes,
                    chunk_start,
                    chunk_end,
                    start_char,
                    max_chars,
                    json,
                )?;
            }
            Commands::Resolve {
                query,
                sources,
                limit_per_source,
                limit,
                prefer_source,
                min_score,
                fast,
                json,
            } => {
                let json = should_output_json(global_json, json);
                cmd::resolve::resolve(
                    &query,
                    &sources,
                    limit_per_source,
                    limit,
                    prefer_source.as_deref(),
                    min_score,
                    fast,
                    json,
                )?;
            }
            Commands::Update { git, yes } => {
                // Build the cargo install command (owned strings)
                let mut cmd: Vec<String> = Vec::new();
                cmd.push("cargo".into());
                cmd.push("install".into());
                if let Some(repo) = git {
                    cmd.push("--git".into());
                    cmd.push(repo);
                    cmd.push("buddha".into());
                } else {
                    cmd.push("--path".into());
                    cmd.push(".".into());
                    cmd.push("-p".into());
                    cmd.push("buddha".into());
                }
                let install_root = default_buddha();
                cmd.push("--root".into());
                cmd.push(install_root.to_string_lossy().into_owned());
                cmd.push("--locked".into());
                cmd.push("--force".into());
                let preview = cmd.join(" ");
                if yes {
                    // Convert to &str for run()
                    let argv: Vec<&str> = cmd.iter().skip(1).map(|s| s.as_str()).collect();
                    let ok = run(&cmd[0], &argv, None);
                    if !ok {
                        anyhow::bail!("update failed: {}", preview);
                    }
                    // Post-install: rebuild indexes using the installed binary
                    let installed = update_installed_binary(&install_root);
                    let ok2 = run(
                        installed.to_string_lossy().as_ref(),
                        &["index-rebuild", "--source", "all"],
                        None,
                    );
                    if !ok2 {
                        progress!("[warn] index rebuild failed after update; run: buddha index-rebuild --source all");
                    }
                } else {
                    progress!("[plan] {}", preview);
                    progress!("Use --git <repo-url> to install from GitHub; add --yes to execute.");
                }
            }
            Commands::Version {} => {
                println!("buddha {}", env!("BUDDHA_VERSION"));
            }
            Commands::Doctor { verbose } => {
                let base = default_buddha();
                let bin = base.join("bin");
                let cli = bin.join("buddha");
                let cli_legacy = bin.join("daizo-cli");
                let mcp = bin.join("buddha-mcp");
                let cache = base.join("cache");
                let binaries = [
                    ("buddha", &cli, true),
                    ("daizo-cli", &cli_legacy, false),
                    ("buddha-mcp", &mcp, true),
                ];
                let corpora = [
                    ("cbeta", cbeta_root()),
                    ("tipitaka", tipitaka_root()),
                    ("gretil", gretil_root()),
                    ("sarit", sarit_root()),
                    ("muktabodha", muktabodha_root()),
                    ("shinzen", buddha_core::print_corpus::SHINZEN.tei_root()),
                    (
                        "shoku_shinzen",
                        buddha_core::print_corpus::SHOKU_SHINZEN.tei_root(),
                    ),
                    (
                        "kobo_zenshu",
                        buddha_core::print_corpus::KOBO_ZENSHU.tei_root(),
                    ),
                    (
                        "teihon_kobo_zenshu",
                        buddha_core::print_corpus::TEIHON_KOBO_ZENSHU.tei_root(),
                    ),
                    ("research", research_root()),
                ];
                let ready = binaries
                    .iter()
                    .all(|(_, path, required)| !required || path.exists());

                let warnings = doctor_warnings(&base);
                if global_json {
                    let binary_status = binaries
                        .iter()
                        .map(|(name, path, required)| {
                            serde_json::json!({
                                "name": name,
                                "path": path,
                                "available": path.exists(),
                                "required": required,
                                "sizeBytes": std::fs::metadata(path).ok().map(|meta| meta.len())
                            })
                        })
                        .collect::<Vec<_>>();
                    let corpus_status = corpora
                        .iter()
                        .map(|(source, path)| {
                            serde_json::json!({
                                "source": source,
                                "path": path,
                                "available": path.exists()
                            })
                        })
                        .collect::<Vec<_>>();
                    println!(
                        "{}",
                        serde_json::json!({
                            "schemaVersion": 1,
                            "warnings": warnings,
                            "status": if ready { "ok" } else { "degraded" },
                            "buddhaDir": base,
                            "binaries": binary_status,
                            "corpora": corpus_status,
                            "availableSourceCount": corpora.iter().filter(|(_, path)| path.exists()).count(),
                            "cache": {"path": cache, "available": cache.exists()}
                        })
                    );
                } else {
                    println!("BUDDHA_DIR: {}", base.display());
                    println!("bin: {}", bin.display());
                    for (name, path, _) in binaries {
                        println!(
                            " - {}: {}",
                            name,
                            if path.exists() { "OK" } else { "MISSING" }
                        );
                        if verbose && path.exists() {
                            println!(
                                "   size: {} bytes",
                                std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
                            );
                        }
                    }
                    for warning in &warnings {
                        println!("warning: {}", warning);
                    }
                    println!("data:");
                    for (source, path) in corpora {
                        println!(
                            " - {}: {} ({})",
                            source,
                            if path.exists() { "OK" } else { "MISSING" },
                            path.display()
                        );
                    }
                    println!(
                        "cache: {}",
                        if cache.exists() {
                            cache.display().to_string()
                        } else {
                            format!("{} (will create)", cache.display())
                        }
                    );
                }
            }
            Commands::Uninstall { purge } => {
                let base = default_buddha();
                let bin = base.join("bin");
                let mut targets: Vec<PathBuf> =
                    ["buddha", "daizo-cli", "daizo", "buddha-mcp", "daizo-mcp"]
                        .iter()
                        .map(|name| bin.join(name))
                        .collect();
                if purge {
                    targets.extend(
                        [
                            "xml-p5",
                            "tipitaka-xml",
                            "GRETIL",
                            "SARIT-corpus",
                            "MUKTABODHA",
                            "cache",
                        ]
                        .iter()
                        .map(|name| base.join(name)),
                    );
                    println!("SHINZEN, SHOKU_SHINZEN, KOBO_ZENSHU, TEIHON_KOBO_ZENSHU, and RESEARCH are preserved, including symlinks and their targets.");
                }
                for path in &targets {
                    if fs::symlink_metadata(path).is_ok() {
                        println!("[remove] {}", path.display());
                    }
                }
                for path in &targets {
                    if let Ok(meta) = fs::symlink_metadata(path) {
                        if meta.file_type().is_dir() {
                            fs::remove_dir_all(path)?;
                        } else {
                            fs::remove_file(path)?;
                        }
                    }
                }
            }
            Commands::Schema { command } => {
                cmd_schema(command.as_deref());
            }
            // 上の `print_corpus()` で済んでいる。
            Commands::ShinzenTitleSearch(_)
            | Commands::ShinzenFetch(_)
            | Commands::ShinzenSearch(_)
            | Commands::ShinzenPipeline(_)
            | Commands::ShinzenWorkCatalog(_)
            | Commands::ShinzenCorrections(_)
            | Commands::ShokuShinzenTitleSearch(_)
            | Commands::ShokuShinzenFetch(_)
            | Commands::ShokuShinzenSearch(_)
            | Commands::ShokuShinzenPipeline(_)
            | Commands::ShokuShinzenWorkCatalog(_)
            | Commands::ShokuShinzenCorrections(_)
            | Commands::KoboZenshuTitleSearch(_)
            | Commands::KoboZenshuFetch(_)
            | Commands::KoboZenshuSearch(_)
            | Commands::KoboZenshuPipeline(_)
            | Commands::KoboZenshuWorkCatalog(_)
            | Commands::KoboZenshuCorrections(_)
            | Commands::TeihonKoboZenshuTitleSearch(_)
            | Commands::TeihonKoboZenshuFetch(_)
            | Commands::TeihonKoboZenshuSearch(_)
            | Commands::TeihonKoboZenshuPipeline(_)
            | Commands::TeihonKoboZenshuWorkCatalog(_)
            | Commands::TeihonKoboZenshuCorrections(_) => unreachable!(),
        }
        Ok(())
    })();

    match result {
        Ok(()) => EXIT_OK,
        Err(e) => {
            let (code_str, exit_code) = classify_error(&e);
            if let Some(recovery) = e
                .downcast_ref::<cmd::common::RecoveryError>()
                .filter(|_| global_json)
            {
                let mut value = recovery.recovery.clone();
                cmd::common::cli_actions(&mut value);
                value["error"] = serde_json::json!({"code":code_str,"message":recovery.message});
                let _ = serde_json::to_writer(std::io::stderr(), &value);
                let _ = writeln!(std::io::stderr());
            } else {
                output_error(&format!("{:#}", e), code_str, global_json);
            }
            exit_code
        }
    }
}

fn cmd_schema(filter: Option<&str>) {
    println!(
        "{}",
        serde_json::to_string(&build_command_schema(filter)).unwrap()
    );
}

fn build_command_schema(filter: Option<&str>) -> serde_json::Value {
    let mut app = Cli::command();
    app.build();
    let version = env!("CARGO_PKG_VERSION");

    let mut commands = Vec::new();
    for sub in app.get_subcommands() {
        let name = sub.get_name();
        if name == "help" || name == "schema" {
            continue;
        }
        if let Some(f) = filter {
            if name != f {
                continue;
            }
        }

        let mut args = Vec::new();
        for arg in sub.get_arguments() {
            if arg.get_id() == "help" || arg.get_id() == "quiet" {
                continue;
            }
            let mut a = serde_json::Map::new();
            a.insert("name".into(), serde_json::json!(arg.get_id().as_str()));
            if let Some(long) = arg.get_long() {
                a.insert("flag".into(), serde_json::json!(format!("--{}", long)));
            }
            if let Some(short) = arg.get_short() {
                a.insert("short".into(), serde_json::json!(format!("-{}", short)));
            }
            a.insert("required".into(), serde_json::json!(arg.is_required_set()));
            let parser_type = arg.get_value_parser().type_id();
            let is_boolean_action = matches!(
                arg.get_action(),
                clap::ArgAction::SetTrue | clap::ArgAction::SetFalse
            );
            let scalar_type = if is_boolean_action || parser_type == std::any::TypeId::of::<bool>()
            {
                "boolean"
            } else if [
                std::any::TypeId::of::<usize>(),
                std::any::TypeId::of::<u8>(),
                std::any::TypeId::of::<u16>(),
                std::any::TypeId::of::<u32>(),
                std::any::TypeId::of::<u64>(),
                std::any::TypeId::of::<isize>(),
                std::any::TypeId::of::<i8>(),
                std::any::TypeId::of::<i16>(),
                std::any::TypeId::of::<i32>(),
                std::any::TypeId::of::<i64>(),
            ]
            .iter()
            .any(|type_id| parser_type == *type_id)
            {
                "integer"
            } else if [std::any::TypeId::of::<f32>(), std::any::TypeId::of::<f64>()]
                .iter()
                .any(|type_id| parser_type == *type_id)
            {
                "number"
            } else if parser_type == std::any::TypeId::of::<PathBuf>() {
                "path"
            } else {
                "string"
            };
            let is_array = matches!(arg.get_action(), clap::ArgAction::Append)
                || arg.get_value_delimiter().is_some();
            a.insert(
                "valueType".into(),
                serde_json::json!(if is_array { "array" } else { scalar_type }),
            );
            if is_array {
                a.insert("itemType".into(), serde_json::json!(scalar_type));
            }
            if let Some(range) = arg.get_num_args() {
                a.insert(
                    "cardinality".into(),
                    serde_json::json!({
                        "min": range.min_values(),
                        "max": if range.max_values() == usize::MAX {
                            serde_json::Value::Null
                        } else {
                            serde_json::json!(range.max_values())
                        }
                    }),
                );
            }
            if let Some(delimiter) = arg.get_value_delimiter() {
                a.insert(
                    "valueDelimiter".into(),
                    serde_json::json!(delimiter.to_string()),
                );
            }
            let defaults = arg
                .get_default_values()
                .iter()
                .map(|value| {
                    let value = value.to_string_lossy();
                    match scalar_type {
                        "boolean" => value
                            .parse::<bool>()
                            .map(serde_json::Value::Bool)
                            .unwrap_or_else(|_| serde_json::json!(value)),
                        "integer" => value
                            .parse::<i64>()
                            .map(|number| serde_json::json!(number))
                            .unwrap_or_else(|_| serde_json::json!(value)),
                        "number" => value
                            .parse::<f64>()
                            .map(|number| serde_json::json!(number))
                            .unwrap_or_else(|_| serde_json::json!(value)),
                        _ => serde_json::json!(value),
                    }
                })
                .collect::<Vec<_>>();
            if !defaults.is_empty() {
                a.insert(
                    "default".into(),
                    if defaults.len() == 1 {
                        defaults[0].clone()
                    } else {
                        serde_json::json!(defaults)
                    },
                );
            }
            if let Some(values) = arg.get_value_parser().possible_values() {
                let values = values
                    .map(|value| value.get_name().to_string())
                    .collect::<Vec<_>>();
                if !values.is_empty() {
                    a.insert("possibleValues".into(), serde_json::json!(values));
                }
            }
            if let Some(help) = arg.get_help() {
                a.insert("help".into(), serde_json::json!(help.to_string()));
            }
            args.push(serde_json::Value::Object(a));
        }

        let mut cmd = serde_json::Map::new();
        cmd.insert("name".into(), serde_json::json!(name));
        cmd.insert(
            "invocation".into(),
            serde_json::json!(format!("buddha {}", name)),
        );
        if let Some(about) = sub.get_about() {
            cmd.insert("about".into(), serde_json::json!(about.to_string()));
        }
        if let Some(after_help) = sub.get_after_help() {
            cmd.insert(
                "examplesAndOutput".into(),
                serde_json::json!(after_help.to_string()),
            );
        }
        cmd.insert("args".into(), serde_json::Value::Array(args));
        commands.push(serde_json::Value::Object(cmd));
    }

    let output = serde_json::json!({
        "schemaVersion": 2,
        "binary": "buddha",
        "version": version,
        "agentGuidance": {
            "machineOutput": "Pass --json (or set BUDDHA_JSON=1). stdout is JSON; diagnostics go to stderr.",
            "knownId": "Use the matching *-fetch command directly; do not search first.",
            "pagination": "Treat start-char/end-char/max-chars as Unicode character offsets and continue from result._meta.nextStartChar when present.",
            "errors": "A non-zero exit status or result.isError=true is a failed call. Never repeat unchanged arguments when retryable=false; when retryable=true, retry at most once after a short delay, then stop and report."
        },
        "commands": commands,
    });
    output
}

// ===== helpers (shared in buddha-core::text_utils) =====

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct ScoredHit<'a> {
    #[serde(skip_serializing)]
    pub entry: &'a buddha_core::IndexEntry,
    pub score: f32,
}

fn scored_cmp(
    a: &(f32, &buddha_core::IndexEntry),
    b: &(f32, &buddha_core::IndexEntry),
) -> std::cmp::Ordering {
    match b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal) {
        std::cmp::Ordering::Equal => a.1.id.cmp(&b.1.id),
        other => other,
    }
}

pub(crate) fn best_match<'a>(
    entries: &'a [buddha_core::IndexEntry],
    q: &str,
    limit: usize,
) -> Vec<ScoredHit<'a>> {
    if limit == 0 || entries.is_empty() {
        return Vec::new();
    }
    let pq = PrecomputedQuery::new(q, false);
    let nq = pq.normalized();
    let score_entry =
        |e: &'a buddha_core::IndexEntry| -> Option<(f32, &'a buddha_core::IndexEntry)> {
            let mut s = compute_match_score_precomputed(e, &pq);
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
            (s > 0.0).then_some((s, e))
        };
    let mut top: Vec<(f32, &buddha_core::IndexEntry)> = if entries.len() >= 512 {
        entries.par_iter().filter_map(score_entry).collect()
    } else {
        entries.iter().filter_map(score_entry).collect()
    };
    if top.is_empty() {
        return Vec::new();
    }
    // Primary sort is score descending; any entry strictly below the limit-th score can never
    // enter the top-limit, so filter before computing normalized title tie-break keys.
    if top.len() > limit {
        let (_, nth, _) = top.select_nth_unstable_by(limit - 1, |a, b| b.0.total_cmp(&a.0));
        let cutoff = nth.0;
        top.retain(|(s, _)| *s >= cutoff);
    }
    // Many entries reach the 1.0 ceiling (a heading or note merely contains the query).
    // Break ties by how the *title* matches, then Taishō first, then text number (sūtras
    // before commentaries), so 金剛般若 → T08n0235 金剛般若波羅蜜經 rather than a commentary.
    let make_key = |(s, e): (f32, &'a buddha_core::IndexEntry)| {
        let nt = normalized(&e.title);
        let rank: u8 = if nq.is_empty() {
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
        (s, std::cmp::Reverse(rank), !taisho, e)
    };
    let mut keyed: Vec<(
        f32,
        std::cmp::Reverse<u8>,
        bool,
        &'a buddha_core::IndexEntry,
    )> = if top.len() >= 256 {
        top.into_par_iter().map(make_key).collect()
    } else {
        top.into_iter().map(make_key).collect()
    };
    keyed.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
            .then_with(|| a.3.id.cmp(&b.3.id))
    });
    keyed.truncate(limit);
    keyed
        .into_iter()
        .map(|(s, _, _, e)| ScoredHit { entry: e, score: s })
        .collect()
}

// paths & cache provided by buddha_core::path_resolver

pub(crate) fn load_or_build_tipitaka_index_cli() -> Vec<buddha_core::IndexEntry> {
    let out = cache_dir().join("tipitaka-index.json");
    if let Some(mut v) = load_index_entries_fast(&out) {
        v.retain(|e| !e.path.ends_with(".toc.xml"));
        let missing = v
            .iter()
            .take(10)
            .filter(|e| !std::path::Path::new(&e.path).exists())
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
    write_index_entries_with_bin(&out, &entries);
    entries
}

pub(crate) fn load_or_build_cbeta_index_cli() -> Vec<buddha_core::IndexEntry> {
    let out = cache_dir().join("cbeta-index.json");
    if let Some(v) = load_index_entries_fast(&out) {
        let missing = v
            .iter()
            .take(10)
            .filter(|e| !std::path::Path::new(&e.path).exists())
            .count();
        if !v.is_empty() && missing == 0 {
            return v;
        }
    }
    let entries = build_index(&cbeta_root(), None);
    write_index_entries_with_bin(&out, &entries);
    entries
}

pub(crate) fn load_or_build_gretil_index_cli() -> Vec<buddha_core::IndexEntry> {
    let out = cache_dir().join("gretil-index.json");
    if let Some(v) = load_index_entries_fast(&out) {
        let missing = v
            .iter()
            .take(10)
            .filter(|e| !std::path::Path::new(&e.path).exists())
            .count();
        if !v.is_empty() && missing == 0 {
            return v;
        }
    }
    let entries = build_gretil_index(&gretil_root());
    write_index_entries_with_bin(&out, &entries);
    entries
}

pub(crate) fn load_or_build_sarit_index_cli() -> Vec<buddha_core::IndexEntry> {
    let out = cache_dir().join("sarit-index.json");
    if let Some(v) = load_index_entries_fast(&out) {
        let missing = v
            .iter()
            .take(10)
            .filter(|e| !std::path::Path::new(&e.path).exists())
            .count();
        if !v.is_empty() && missing == 0 {
            return v;
        }
    }
    let entries = build_sarit_index(&sarit_root());
    write_index_entries_with_bin(&out, &entries);
    entries
}

pub(crate) fn load_or_build_muktabodha_index_cli() -> Vec<buddha_core::IndexEntry> {
    let out = cache_dir().join("muktabodha-index.json");
    if let Some(v) = load_index_entries_fast(&out) {
        let missing = v
            .iter()
            .take(10)
            .filter(|e| !std::path::Path::new(&e.path).exists())
            .count();
        if !v.is_empty() && missing == 0 {
            return v;
        }
    }
    let entries = build_muktabodha_index(&muktabodha_root());
    write_index_entries_with_bin(&out, &entries);
    entries
}

pub(crate) fn load_or_build_research_index_cli() -> Vec<buddha_core::IndexEntry> {
    let mut entries = read_or_build_research_index();
    if !buddha_core::article::jstage_available() {
        entries.retain(|e| !buddha_core::article::is_jstage_id(&e.id));
    }
    entries
}

fn read_or_build_research_index() -> Vec<buddha_core::IndexEntry> {
    let out = cache_dir().join("research-index.json");
    if let Some(v) = load_index_entries_fast(&out) {
        let missing = v
            .iter()
            .take(10)
            .filter(|e| !std::path::Path::new(&e.path).exists())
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
    if !buddha_core::article::research_offline() {
        write_index_entries_with_bin(&out, &entries);
    }
    entries
}

// directory scans are provided by buddha_core::path_resolver

pub(crate) fn resolve_tipitaka_path(id: Option<&str>, query: Option<&str>) -> PathBuf {
    // ID指定時は直接パス解決を最初に試みる（高速）
    if let Some(id) = id {
        // 直接パス解決（インデックス不要）
        if let Some(p) = buddha_core::path_resolver::resolve_tipitaka_path_direct(id) {
            return p;
        }
        // フォールバック: インデックスから検索
        let idx = load_or_build_tipitaka_index_cli();
        if let Some(p) = resolve_tipitaka_by_id(&idx, id) {
            return p;
        }
        // strict filename fallback
        if let Some(p) = find_exact_file_by_name(&tipitaka_root(), &format!("{}.xml", id)) {
            return p;
        }
    } else if let Some(q) = query {
        let idx = load_or_build_tipitaka_index_cli();
        if let Some(hit) = best_match(&idx, q, 1).into_iter().next() {
            return PathBuf::from(&hit.entry.path);
        }
    }
    PathBuf::new()
}

pub(crate) fn resolve_cbeta_path_cli(id: Option<&str>, query: Option<&str>) -> PathBuf {
    // 修正: IDがある場合は優先してqueryを無視
    if let Some(id) = id {
        if let Some(p) = resolve_cbeta_path_by_id(id) {
            return p;
        }
    } else if let Some(q) = query {
        let idx = load_or_build_cbeta_index_cli();
        if let Some(hit) = best_match(&idx, q, 1).into_iter().next() {
            return PathBuf::from(&hit.entry.path);
        }
    }
    PathBuf::new()
}

pub(crate) fn resolve_gretil_path_cli(id: Option<&str>, query: Option<&str>) -> PathBuf {
    if let Some(id_str) = id {
        // 直接パス解決を最初に試行（インデックスロード不要で最速）
        if let Some(p) = resolve_gretil_path_direct(id_str) {
            return p;
        }
        // フォールバック: インデックスベースの解決
        let idx = load_or_build_gretil_index_cli();
        if let Some(p) = resolve_gretil_by_id(&idx, id_str) {
            return p;
        }
        if let Some(p) = find_exact_file_by_name(&gretil_root(), &format!("{}.xml", id_str)) {
            return p;
        }
    } else if let Some(q) = query {
        let idx = load_or_build_gretil_index_cli();
        if let Some(hit) = best_match_gretil(&idx, q, 1).into_iter().next() {
            return PathBuf::from(&hit.entry.path);
        }
    }
    PathBuf::new()
}

pub(crate) fn resolve_sarit_path_cli(id: Option<&str>, query: Option<&str>) -> PathBuf {
    if let Some(id_str) = id {
        if let Some(p) = resolve_sarit_path_direct(id_str) {
            return p;
        }
        let idx = load_or_build_sarit_index_cli();
        if let Some(p) = resolve_sarit_by_id(&idx, id_str) {
            return p;
        }
        if let Some(p) = find_exact_file_by_name(&sarit_root(), &format!("{}.xml", id_str)) {
            return p;
        }
        if let Some(p) = find_exact_file_by_name(
            &sarit_root().join("transliterated"),
            &format!("{}.xml", id_str),
        ) {
            return p;
        }
    } else if let Some(q) = query {
        let idx = load_or_build_sarit_index_cli();
        if let Some(hit) = best_match_gretil(&idx, q, 1).into_iter().next() {
            return PathBuf::from(&hit.entry.path);
        }
    }
    PathBuf::new()
}

pub(crate) fn resolve_muktabodha_path_cli(id: Option<&str>, query: Option<&str>) -> PathBuf {
    if let Some(id_str) = id {
        if let Some(p) = resolve_muktabodha_path_direct(id_str) {
            return p;
        }
        let idx = load_or_build_muktabodha_index_cli();
        if let Some(p) = resolve_muktabodha_by_id(&idx, id_str) {
            return p;
        }
        if let Some(p) = find_exact_file_by_name(&muktabodha_root(), &format!("{}.xml", id_str)) {
            return p;
        }
        if let Some(p) = find_exact_file_by_name(&muktabodha_root(), &format!("{}.txt", id_str)) {
            return p;
        }
    } else if let Some(q) = query {
        let idx = load_or_build_muktabodha_index_cli();
        if let Some(hit) = best_match_gretil(&idx, q, 1).into_iter().next() {
            return PathBuf::from(&hit.entry.path);
        }
    }
    PathBuf::new()
}

pub(crate) fn resolve_research_path_cli(id: Option<&str>, query: Option<&str>) -> PathBuf {
    if let Some(id_str) = id {
        if let Some(p) = resolve_research_path_direct(id_str) {
            return p;
        }
        let idx = load_or_build_research_index_cli();
        if let Some(p) = resolve_research_by_id(&idx, id_str) {
            return p;
        }
    } else if let Some(q) = query {
        let idx = load_or_build_research_index_cli();
        if let Some(hit) = best_match_gretil(&idx, q, 1).into_iter().next() {
            return PathBuf::from(&hit.entry.path);
        }
    }
    PathBuf::new()
}

pub(crate) fn best_match_gretil<'a>(
    entries: &'a [buddha_core::IndexEntry],
    q: &str,
    limit: usize,
) -> Vec<ScoredHit<'a>> {
    if limit == 0 || entries.is_empty() {
        return Vec::new();
    }
    let pq = PrecomputedSanskritQuery::new(q);
    let nq = pq.normalized();
    let score_entry = |e: &'a buddha_core::IndexEntry| -> (f32, &'a buddha_core::IndexEntry) {
        let mut s = compute_match_score_sanskrit_precomputed(e, &pq);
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
        (s, e)
    };
    let mut scored: Vec<(f32, &buddha_core::IndexEntry)> = if entries.len() >= 512 {
        entries.par_iter().map(score_entry).collect()
    } else {
        entries.iter().map(score_entry).collect()
    };
    // NaN-safe, deterministic (ties broken by id) — see scored_cmp.
    if limit < scored.len() {
        scored.select_nth_unstable_by(limit, scored_cmp);
        scored.truncate(limit);
    }
    scored.sort_by(scored_cmp);
    scored
        .into_iter()
        .map(|(s, e)| ScoredHit { entry: e, score: s })
        .collect()
}

pub(crate) fn extract_section_by_head(
    xml: &str,
    head_index: Option<usize>,
    head_query: Option<&str>,
) -> Option<String> {
    let re = regex::Regex::new(r"(?is)<head\b[^>]*>(.*?)</head>").ok()?;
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
    let sect = &xml[start..end];
    Some(extract_text(sect))
}

pub(crate) struct SliceArgs {
    pub page: Option<usize>,
    pub page_size: Option<usize>,
    pub start_char: Option<usize>,
    pub end_char: Option<usize>,
    pub max_chars: Option<usize>,
}
impl SliceArgs {
    pub(crate) fn start(&self) -> Option<usize> {
        if let (Some(p), Some(ps)) = (self.page, self.page_size) {
            Some(p.saturating_mul(ps))
        } else {
            self.start_char
        }
    }
    pub(crate) fn end_bound(&self, total: usize, sliced_len: usize) -> usize {
        if let (Some(p), Some(ps)) = (self.page, self.page_size) {
            std::cmp::min(p.saturating_mul(ps).saturating_add(ps), total)
        } else if let Some(e) = self.end_char {
            std::cmp::min(e, total)
        } else if let Some(mc) = self.max_chars {
            std::cmp::min(self.start().unwrap_or(0).saturating_add(mc), total)
        } else {
            self.start().unwrap_or(0).saturating_add(sliced_len)
        }
    }
}
pub(crate) fn slice_text_cli(text: &str, args: &SliceArgs) -> String {
    let default_max = 8000usize;
    // Treat indices as character positions, not bytes
    let total_chars = text.chars().count();
    let start_char = std::cmp::min(args.start().unwrap_or(0), total_chars);
    let end_char = if let (Some(p), Some(ps)) = (args.page, args.page_size) {
        Some(p.saturating_mul(ps).saturating_add(ps))
    } else if let Some(e) = args.end_char {
        Some(e)
    } else if let Some(mc) = args.max_chars {
        Some(start_char.saturating_add(mc))
    } else {
        None
    };
    let end_char = end_char
        .map(|e| std::cmp::min(e, total_chars))
        .unwrap_or_else(|| std::cmp::min(start_char.saturating_add(default_max), total_chars));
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

pub(crate) fn decode_xml_bytes(bytes: &[u8]) -> String {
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

pub(crate) fn sniff_xml_encoding(head: &[u8]) -> Option<String> {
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
mod cmd;
use cmd::local_search::{LocalSearch, RefineArgs};
use cmd::{
    cbeta as cmd_cbeta, gretil as cmd_gretil, muktabodha as cmd_muktabodha,
    research as cmd_research, sarit as cmd_sarit, tipitaka as cmd_tipitaka,
};

#[cfg(test)]
mod update_install_tests {
    #[test]
    fn installed_binary_is_under_the_selected_cargo_root() {
        let root = std::path::Path::new("/example/buddha-root");
        assert_eq!(
            super::update_installed_binary(root),
            root.join("bin/buddha")
        );
    }
}

#[cfg(test)]
mod argv_tests {
    use super::*;

    fn norm(args: &[&str]) -> Vec<String> {
        normalize_argv(args.iter().map(|a| a.into()).collect())
            .into_iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn bare_arguments_become_query_or_id() {
        assert_eq!(
            norm(&[
                "buddha",
                "--text",
                "cbeta-search",
                "布施",
                "--max-results",
                "3"
            ]),
            [
                "buddha",
                "--text",
                "cbeta-search",
                "--query",
                "布施",
                "--max-results",
                "3"
            ]
        );
        assert_eq!(
            norm(&["buddha", "cbeta-fetch", "T235", "--lb", "0749a15"]),
            ["buddha", "cbeta-fetch", "--id", "T235", "--lb", "0749a15"]
        );
        assert_eq!(
            norm(&["buddha", "cbeta-search", "--query", "x"]),
            ["buddha", "cbeta-search", "--query", "x"]
        );
    }

    #[test]
    fn fetch_and_search_aliases_route_by_id_and_source() {
        assert_eq!(
            norm(&["buddha", "fetch", "SZ13p0006"]),
            ["buddha", "shinzen-fetch", "--id", "SZ13p0006"]
        );
        assert_eq!(
            norm(&["buddha", "fetch", "SKZW0001"]),
            ["buddha", "shoku-shinzen-fetch", "--id", "SKZW0001"]
        );
        assert_eq!(
            norm(&["buddha", "fetch", "--id", "T0235"]),
            ["buddha", "cbeta-fetch", "--id", "T0235"]
        );
        assert_eq!(
            norm(&["buddha", "fetch", "DN1"]),
            ["buddha", "tipitaka-fetch", "--id", "DN1"]
        );
        assert_eq!(
            norm(&["buddha", "fetch", "般若心経"]),
            ["buddha", "fetch", "般若心経"]
        );
        assert_eq!(
            norm(&["buddha", "search", "--source", "shoku_shinzen", "護摩"]),
            ["buddha", "shoku-shinzen-search", "--query", "護摩"]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_large_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(f)
            .expect("test thread must spawn")
            .join()
            .expect("test thread must finish");
    }

    #[test]
    fn compat_name_detects_buddha_mcp_binary_names() {
        assert!(is_mcp_compat_executable_name("buddha-mcp"));
        assert!(is_mcp_compat_executable_name("buddha-mcp.exe"));
        assert!(is_mcp_compat_executable_name("daizo-mcp"));
        assert!(is_mcp_compat_executable_name("daizo-mcp.exe"));
        assert!(!is_mcp_compat_executable_name("daizo-cli"));
        assert!(!is_mcp_compat_executable_name("daizo"));
        assert!(!is_mcp_compat_executable_name("buddha"));
    }

    #[test]
    fn clap_parses_mcp_subcommand() {
        with_large_stack(|| {
            let cli = Cli::try_parse_from(["buddha", "mcp"]).expect("must parse mcp subcommand");
            assert!(matches!(cli.command, Commands::Mcp {}));
        });
    }

    #[test]
    fn extract_section_by_head_matches_and_splits() {
        // Regression for the `\b` raw-string bug that made the regex never match.
        let xml = "<head>TitleOne</head>FIRSTBODY<head>TitleTwo</head>SECONDBODY";
        let by_query = extract_section_by_head(xml, None, Some("titleone"))
            .expect("query should match the first <head>");
        assert!(by_query.contains("FIRSTBODY"));
        assert!(!by_query.contains("SECONDBODY"));
        let by_index =
            extract_section_by_head(xml, Some(1), None).expect("index 1 should select 2nd head");
        assert!(by_index.contains("SECONDBODY"));
        assert!(extract_section_by_head("no heads here", Some(0), None).is_none());
    }

    #[test]
    fn default_true_bool_flags_are_negatable() {
        with_large_stack(|| {
            // Regression for B#1: default_value_t=true bool flags must accept `--flag=false`.
            let cli =
                Cli::try_parse_from(["buddha", "tibetan-search", "--query", "x", "--exact=false"])
                    .expect("must parse --exact=false");
            match cli.command {
                Commands::TibetanSearch { exact, .. } => {
                    assert!(!exact, "--exact=false must disable")
                }
                other => panic!("expected tibetan-search, got {:?}", other),
            }
            // Omitting it keeps the default (true).
            let cli2 = Cli::try_parse_from(["buddha", "tibetan-search", "--query", "x"])
                .expect("must parse without --exact");
            match cli2.command {
                Commands::TibetanSearch { exact, .. } => {
                    assert!(exact, "default must remain true")
                }
                other => panic!("expected tibetan-search, got {:?}", other),
            }
        });
    }

    #[test]
    fn sat_search_schema_documents_startid_semantics() {
        with_large_stack(|| {
            let schema = build_command_schema(Some("sat-search"));
            let fields_help = schema["commands"][0]["args"]
                .as_array()
                .unwrap()
                .iter()
                .find(|arg| arg["name"] == "fields")
                .and_then(|arg| arg["help"].as_str())
                .unwrap();
            assert!(fields_help.contains("SAT detail useid"));
            assert!(fields_help.contains("not a match-level line anchor"));
        });
    }

    #[test]
    fn sat_fetch_schema_documents_start_char_semantics() {
        with_large_stack(|| {
            let schema = build_command_schema(Some("sat-fetch"));
            let start_char_help = schema["commands"][0]["args"]
                .as_array()
                .unwrap()
                .iter()
                .find(|arg| arg["name"] == "start_char")
                .and_then(|arg| arg["help"].as_str())
                .unwrap();
            assert!(start_char_help.contains("extracted SAT detail text"));
            assert!(start_char_help.contains("not an offset into sat-search body"));
            assert!(start_char_help.contains("not a match offset"));
        });
    }

    #[test]
    fn tibetan_fetch_schema_documents_start_char_semantics() {
        with_large_stack(|| {
            let schema = build_command_schema(Some("tibetan-fetch"));
            let start_char_help = schema["commands"][0]["args"]
                .as_array()
                .unwrap()
                .iter()
                .find(|arg| arg["name"] == "start_char")
                .and_then(|arg| arg["help"].as_str())
                .unwrap();
            assert!(start_char_help.contains("fetched Tibetan text"));
            assert!(start_char_help.contains("not a tibetan-search match offset"));
        });
    }

    #[test]
    fn command_schema_exposes_flags_types_enums_and_machine_output() {
        with_large_stack(|| {
            let schema = build_command_schema(Some("resolve"));
            assert_eq!(schema["schemaVersion"], 2);
            assert!(schema["agentGuidance"]["machineOutput"]
                .as_str()
                .unwrap()
                .contains("--json"));
            assert!(schema["agentGuidance"]["errors"]
                .as_str()
                .unwrap()
                .contains("retry at most once"));
            let args = schema["commands"][0]["args"].as_array().unwrap();
            let sources = args.iter().find(|arg| arg["name"] == "sources").unwrap();
            assert_eq!(sources["flag"], "--sources");
            assert_eq!(sources["valueType"], "array");
            assert!(sources["possibleValues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "shoku_shinzen"));
            let json_arg = args.iter().find(|arg| arg["name"] == "json").unwrap();
            assert_eq!(json_arg["flag"], "--json");
            assert_eq!(json_arg["valueType"], "boolean");
        });
    }

    #[test]
    fn shoku_fetch_schema_marks_character_offsets_as_integers() {
        with_large_stack(|| {
            let schema = build_command_schema(Some("shoku-shinzen-fetch"));
            let args = schema["commands"][0]["args"].as_array().unwrap();
            let max_chars = args.iter().find(|arg| arg["name"] == "max_chars").unwrap();
            assert_eq!(max_chars["flag"], "--max-chars");
            assert_eq!(max_chars["valueType"], "integer");
        });
    }

    #[test]
    fn sat_meta_semantics_are_stable() {
        assert_eq!(
            cmd::sat::SAT_STARTID_SEMANTICS,
            "detail_useid_not_match_anchor"
        );
        assert!(cmd::sat::SAT_FETCH_WARNING.contains("containing detail text"));
        assert_eq!(
            cmd::sat::SAT_SLICE_SEMANTICS,
            "start_char/end_char are offsets in extracted SAT detail text"
        );
    }
}

#[cfg(test)]
mod contract_alias_tests {
    use super::*;
    #[test]
    fn count_aliases_and_error_priority() {
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                for flag in ["--max-results", "--limit", "--rows"] {
                    assert!(
                        Cli::try_parse_from(["buddha", "cbeta-search", "--query", "x", flag, "3"])
                            .is_ok(),
                        "{flag}"
                    );
                    assert!(
                        Cli::try_parse_from(["buddha", "sat-search", "--query", "x", flag, "3"])
                            .is_ok(),
                        "{flag}"
                    );
                }
                assert_eq!(
                    classify_error(&anyhow::anyhow!("data not found")).0,
                    "DATA_UNAVAILABLE"
                );
                // Phase 3 & 4 CLI contracts: batch-search, outline, daemon, --sort smart, resolve --fast
                assert!(Cli::try_parse_from([
                    "buddha",
                    "cbeta-search",
                    "--query",
                    "般若",
                    "--sort",
                    "smart"
                ])
                .is_ok());
                assert!(
                    Cli::try_parse_from(["buddha", "resolve", "--query", "法華経", "--fast"])
                        .is_ok()
                );
                assert!(Cli::try_parse_from([
                    "buddha",
                    "batch-search",
                    "--source",
                    "cbeta",
                    "--queries",
                    "応無所住,色即是空"
                ])
                .is_ok());
                assert!(Cli::try_parse_from(["buddha", "daemon", "start", "--background"]).is_ok());
                assert_eq!(
                    normalize_argv(
                        ["buddha", "outline", "T08n0235", "--query", "応無所住"]
                            .into_iter()
                            .map(Into::into)
                            .collect()
                    )
                    .into_iter()
                    .map(|a| a.to_string_lossy().to_string())
                    .collect::<Vec<_>>(),
                    [
                        "buddha",
                        "outline",
                        "--id",
                        "T08n0235",
                        "--query",
                        "応無所住"
                    ]
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
