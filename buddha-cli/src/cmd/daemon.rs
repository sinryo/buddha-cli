//! Lightweight local Unix-domain-socket resident daemon (`buddha daemon start|stop|status`).
//!
//! Keeps PHOTON `*-inv.bin`, `*-norm.bin`, and work catalogs memory-mapped and warm across
//! repeated CLI invocations, eliminating repeated mmap page-fault and regex/setup overhead.
//! All supported commands render to `String` with zero global stdout mutation so concurrent
//! connections never race.

use crate::cmd::cbeta::cbeta_match_pattern;
use crate::cmd::common::{corpus_grep_summary_to_string, operation_to_string, SearchExtra};
use crate::regex_utils::{compile_query, FuzzyMode};
use buddha_core::fast_search::load_work_catalog_fast;
use buddha_core::path_resolver::{
    cache_dir, cbeta_root, gretil_root, muktabodha_root, research_root, sarit_root,
    shinzen_kunten_tei_root, shinzen_library_available, shoku_shinzen_kunten_tei_root,
    shoku_shinzen_library_available, tipitaka_root,
};
use buddha_core::photon_index::{load_inverted_index, load_norm_stream};
use buddha_core::{
    apply_shinzen_work_titles, cbeta_grep_ordered_page, gretil_grep, muktabodha_grep,
    paginate_grep_results, research_grep, sarit_grep, shinzen_grep, shoku_shinzen_grep,
    tipitaka_grep, GrepOrder, ShinzenWorkCatalog, SHINZEN_WORK_CATALOG_INDEX_VERSION,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonQuery {
    CbetaSearch {
        query: String,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        sort: String,
        json: bool,
    },
    GretilSearch {
        query: String,
        loose: bool,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    SaritSearch {
        query: String,
        loose: bool,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    MuktabodhaSearch {
        query: String,
        loose: bool,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    ResearchSearch {
        query: String,
        collection: Option<String>,
        loose: bool,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    TipitakaSearch {
        query: String,
        loose: bool,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    ShinzenSearch {
        query: String,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    ShokuShinzenSearch {
        query: String,
        max_results: usize,
        offset: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    Search {
        query: String,
        source: Option<String>,
        max_results: usize,
        offset: usize,
        loose: bool,
        max_matches_per_file: usize,
        json: bool,
    },
    BatchSearch {
        queries: Vec<String>,
        source: Option<String>,
        loose: bool,
        max_results: usize,
        max_matches_per_file: usize,
        json: bool,
    },
    Outline {
        id: String,
        source: Option<String>,
        depth: usize,
        query: Option<String>,
        json: bool,
    },
    Fetch {
        ids: Vec<String>,
        source: Option<String>,
        max_chars: usize,
        lb: Option<String>,
        line_number: Option<usize>,
        context_before: usize,
        context_after: usize,
        start_char: usize,
        json: bool,
    },
    Verify {
        id: String,
        quote: String,
        lb: Option<String>,
        line_number: Option<usize>,
        source: Option<String>,
        include_notes: bool,
        json: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DaemonRequest {
    Ping,
    Shutdown,
    Query { payload: DaemonQuery },
}

#[derive(Debug, Serialize, Deserialize)]
struct DaemonResponse {
    ok: bool,
    #[serde(default)]
    exit_code: i32,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uptime_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warmed: Option<Vec<String>>,
}

pub fn socket_path() -> PathBuf {
    cache_dir().join("buddha.sock")
}

pub fn pid_path() -> PathBuf {
    cache_dir().join("buddha.pid")
}

fn cached_shinzen_catalog(shoku: bool) -> Option<Arc<ShinzenWorkCatalog>> {
    static SHINZEN_CAT: OnceLock<Option<Arc<ShinzenWorkCatalog>>> = OnceLock::new();
    static SHOKU_CAT: OnceLock<Option<Arc<ShinzenWorkCatalog>>> = OnceLock::new();
    let cell = if shoku { &SHOKU_CAT } else { &SHINZEN_CAT };
    cell.get_or_init(|| {
        let fname = if shoku {
            "shoku-shinzen-work-catalog.json"
        } else {
            "shinzen-work-catalog.json"
        };
        load_work_catalog_fast(&cache_dir().join(fname), SHINZEN_WORK_CATALOG_INDEX_VERSION)
            .map(Arc::new)
    })
    .clone()
}

/// Pre-warm all installed PHOTON inverted/normalized mmap indexes and work catalogs in parallel.
pub fn warm_indexes() -> Vec<String> {
    let sources: [(&str, PathBuf, bool); 8] = [
        ("cbeta", cbeta_root(), true),
        ("shinzen", shinzen_kunten_tei_root(), false),
        ("shoku_shinzen", shoku_shinzen_kunten_tei_root(), false),
        ("tipitaka", tipitaka_root(), true),
        ("gretil", gretil_root(), true),
        ("sarit", sarit_root(), true),
        ("muktabodha", muktabodha_root(), true),
        ("research", research_root(), true),
    ];
    let mut warmed: Vec<String> = sources
        .par_iter()
        .filter_map(|(name, root, has_norm)| {
            if !root.is_dir() {
                return None;
            }
            let mut loaded_any = false;
            if load_inverted_index(name, root).is_some() {
                loaded_any = true;
            }
            if *has_norm && load_norm_stream(name, root).is_some() {
                loaded_any = true;
            }
            loaded_any.then_some((*name).to_string())
        })
        .collect();
    if cached_shinzen_catalog(false).is_some() {
        warmed.push("shinzen-work-catalog".to_string());
    }
    if cached_shinzen_catalog(true).is_some() {
        warmed.push("shoku-shinzen-work-catalog".to_string());
    }
    warmed
}

fn execute_query(q: DaemonQuery) -> anyhow::Result<String> {
    match q {
        DaemonQuery::CbetaSearch {
            query,
            max_results,
            offset,
            max_matches_per_file,
            sort,
            json,
        } => {
            let root = cbeta_root();
            if !root.exists() {
                anyhow::bail!("Cbeta data unavailable; run buddha init or install the corpus");
            }
            let order = sort.parse::<GrepOrder>().map_err(anyhow::Error::msg)?;
            let compiled = compile_query(&query, FuzzyMode::CjkVariant, false, false).0;
            let (results, total) = cbeta_grep_ordered_page(
                &root,
                &cbeta_match_pattern(&query, &compiled),
                offset,
                max_results,
                max_matches_per_file,
                order,
            );
            corpus_grep_summary_to_string(
                "cbeta-fetch",
                Some(total),
                &compiled,
                &query,
                &results,
                "Use cbeta-fetch with the file_id and recommended parts to get full content",
                json,
                SearchExtra::RecommendedParts,
                None,
                offset,
                serde_json::json!({
                    "query": query,
                    "maxResults": max_results,
                    "maxMatchesPerFile": max_matches_per_file,
                    "sort": match order {
                        GrepOrder::Canon => "canon",
                        GrepOrder::Matches => "matches",
                        GrepOrder::Smart => "smart",
                    }
                }),
            )
        }
        DaemonQuery::GretilSearch {
            query,
            loose,
            max_results,
            offset,
            max_matches_per_file,
            json,
        } => {
            let root = gretil_root();
            if !root.exists() {
                anyhow::bail!("Gretil data unavailable; run buddha init or install the corpus");
            }
            let pat = buddha_core::text_utils::indic_query_pattern(&query, loose);
            let results = gretil_grep(&root, &pat, usize::MAX, max_matches_per_file);
            let (results, total) = paginate_grep_results(results, offset, max_results);
            corpus_grep_summary_to_string(
                "gretil-fetch",
                Some(total),
                &pat,
                &query,
                &results,
                "Use gretil-fetch with the file_id to get full content",
                json,
                SearchExtra::None,
                Some(loose),
                offset,
                serde_json::json!({"query":query,"maxResults":max_results,"maxMatchesPerFile":max_matches_per_file,"loose":loose}),
            )
        }
        DaemonQuery::SaritSearch {
            query,
            loose,
            max_results,
            offset,
            max_matches_per_file,
            json,
        } => {
            let root = sarit_root();
            if !root.exists() {
                anyhow::bail!("Sarit data unavailable; run buddha init or install the corpus");
            }
            let pat = buddha_core::text_utils::indic_query_pattern(&query, loose);
            let results = sarit_grep(&root, &pat, usize::MAX, max_matches_per_file);
            let (results, total) = paginate_grep_results(results, offset, max_results);
            corpus_grep_summary_to_string(
                "sarit-fetch",
                Some(total),
                &pat,
                &query,
                &results,
                "Use sarit-fetch with the file_id to get full content",
                json,
                SearchExtra::None,
                Some(loose),
                offset,
                serde_json::json!({"query":query,"maxResults":max_results,"maxMatchesPerFile":max_matches_per_file,"loose":loose}),
            )
        }
        DaemonQuery::MuktabodhaSearch {
            query,
            loose,
            max_results,
            offset,
            max_matches_per_file,
            json,
        } => {
            let root = muktabodha_root();
            if !root.exists() {
                anyhow::bail!("Muktabodha data unavailable; run buddha init or install the corpus");
            }
            let pat = buddha_core::text_utils::indic_query_pattern(&query, loose);
            let results = muktabodha_grep(&root, &pat, usize::MAX, max_matches_per_file);
            let (results, total) = paginate_grep_results(results, offset, max_results);
            corpus_grep_summary_to_string(
                "muktabodha-fetch",
                Some(total),
                &pat,
                &query,
                &results,
                "Use muktabodha-fetch with the file_id to get full content",
                json,
                SearchExtra::None,
                Some(loose),
                offset,
                serde_json::json!({"query":query,"maxResults":max_results,"maxMatchesPerFile":max_matches_per_file,"loose":loose}),
            )
        }
        DaemonQuery::ResearchSearch {
            query,
            collection,
            loose,
            max_results,
            offset,
            max_matches_per_file,
            json,
        } => {
            let root = research_root();
            if !root.exists() {
                anyhow::bail!("Research data unavailable; run buddha init or install the corpus");
            }
            let pat = buddha_core::text_utils::indic_query_pattern(&query, loose);
            let results = research_grep(
                &root,
                &pat,
                collection.as_deref(),
                usize::MAX,
                max_matches_per_file,
            );
            let (results, total) = paginate_grep_results(results, offset, max_results);
            let mut cont = serde_json::json!({
                "query": query,
                "maxResults": max_results,
                "maxMatchesPerFile": max_matches_per_file,
                "loose": loose
            });
            if let Some(col) = collection.as_deref().filter(|s| !s.trim().is_empty()) {
                cont["collection"] = serde_json::json!(col);
            }
            corpus_grep_summary_to_string(
                "research-fetch",
                Some(total),
                &pat,
                &query,
                &results,
                "Use research-fetch with the RS:... file_id to read the full content",
                json,
                SearchExtra::None,
                Some(loose),
                offset,
                cont,
            )
        }
        DaemonQuery::TipitakaSearch {
            query,
            loose,
            max_results,
            offset,
            max_matches_per_file,
            json,
        } => {
            let root = tipitaka_root();
            if !root.exists() {
                anyhow::bail!("Tipitaka data unavailable; run buddha init or install the corpus");
            }
            let pat = buddha_core::text_utils::indic_query_pattern(&query, loose);
            let results = tipitaka_grep(&root, &pat, usize::MAX, max_matches_per_file);
            let (results, total) = paginate_grep_results(results, offset, max_results);
            corpus_grep_summary_to_string(
                "tipitaka-fetch",
                Some(total),
                &pat,
                &query,
                &results,
                "Use tipitaka-fetch with the file_id to get full content",
                json,
                SearchExtra::Structure,
                Some(loose),
                offset,
                serde_json::json!({"query":query,"maxResults":max_results,"maxMatchesPerFile":max_matches_per_file,"loose":loose}),
            )
        }
        DaemonQuery::ShinzenSearch {
            query,
            max_results,
            offset,
            max_matches_per_file,
            json,
        } => {
            if !shinzen_library_available() {
                anyhow::bail!("SHINZEN data unavailable; run buddha init or install the corpus");
            }
            let results = shinzen_grep(
                &shinzen_kunten_tei_root(),
                &query,
                usize::MAX,
                max_matches_per_file,
            );
            let (mut results, total) = paginate_grep_results(results, offset, max_results);
            if !results.is_empty() {
                if let Some(cat) = cached_shinzen_catalog(false) {
                    apply_shinzen_work_titles(&mut results, &cat, false);
                }
            }
            corpus_grep_summary_to_string(
                "shinzen-fetch",
                Some(total),
                &query,
                &query,
                &results,
                "Use shinzen-fetch with id + lineNumber for context",
                json,
                SearchExtra::None,
                None,
                offset,
                serde_json::json!({"query":query,"maxResults":max_results,"maxMatchesPerFile":max_matches_per_file}),
            )
        }
        DaemonQuery::ShokuShinzenSearch {
            query,
            max_results,
            offset,
            max_matches_per_file,
            json,
        } => {
            if !shoku_shinzen_library_available() {
                anyhow::bail!(
                    "SHOKU_SHINZEN data unavailable; run buddha init or install the corpus"
                );
            }
            let results = shoku_shinzen_grep(
                &shoku_shinzen_kunten_tei_root(),
                &query,
                usize::MAX,
                max_matches_per_file,
            );
            let (mut results, total) = paginate_grep_results(results, offset, max_results);
            if !results.is_empty() {
                if let Some(cat) = cached_shinzen_catalog(true) {
                    apply_shinzen_work_titles(&mut results, &cat, true);
                }
            }
            corpus_grep_summary_to_string(
                "shoku-shinzen-fetch",
                Some(total),
                &query,
                &query,
                &results,
                "Use shoku-shinzen-fetch with id + lineNumber for context",
                json,
                SearchExtra::None,
                None,
                offset,
                serde_json::json!({"query":query,"maxResults":max_results,"maxMatchesPerFile":max_matches_per_file}),
            )
        }
        DaemonQuery::Search {
            query,
            source,
            max_results,
            offset,
            loose,
            max_matches_per_file,
            json,
        } => {
            if buddha_core::text_utils::looks_like_user_regex(&query) {
                regex::Regex::new(&query).map_err(|e| anyhow::anyhow!("invalid argument: {e}"))?;
            }
            let val = buddha_core::operations::search_all(
                &query,
                source.as_deref() == Some("all"),
                max_results,
                offset,
                loose,
                max_matches_per_file,
            );
            operation_to_string(val, json)
        }
        DaemonQuery::BatchSearch {
            queries,
            source,
            loose,
            max_results,
            max_matches_per_file,
            json,
        } => {
            let val = buddha_core::operations::batch_search(
                &queries,
                source.as_deref(),
                max_results,
                max_matches_per_file,
                loose,
            );
            operation_to_string(val, json)
        }
        DaemonQuery::Outline {
            id,
            source,
            depth,
            query,
            json,
        } => {
            let val = buddha_core::operations::outline_local(
                &id,
                source.as_deref(),
                depth,
                query.as_deref(),
            )
            .map_err(anyhow::Error::msg)?;
            operation_to_string(val, json)
        }
        DaemonQuery::Fetch {
            ids,
            source,
            max_chars,
            lb,
            line_number,
            context_before,
            context_after,
            start_char,
            json,
        } => {
            let source = source.map(|s| s.replace('-', "_"));
            let options = buddha_core::operations::FetchOptions {
                lb,
                line_number,
                context_before,
                context_after,
                start_char,
            };
            let val = if ids.len() == 1 {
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
            operation_to_string(val, json)
        }
        DaemonQuery::Verify {
            id,
            quote,
            lb,
            line_number,
            source,
            include_notes,
            json,
        } => {
            let val = buddha_core::operations::verify_with_options(
                &id,
                &quote,
                lb.as_deref(),
                line_number,
                source.as_deref(),
                include_notes,
            )
            .map_err(anyhow::Error::msg)?;
            operation_to_string(val, json)
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    fn send_request(req: &DaemonRequest) -> std::io::Result<DaemonResponse> {
        let mut stream = UnixStream::connect(socket_path())?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut payload = serde_json::to_string(req).map_err(std::io::Error::other)?;
        payload.push('\n');
        stream.write_all(payload.as_bytes())?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        serde_json::from_str(&line).map_err(std::io::Error::other)
    }

    pub fn try_forward(query: DaemonQuery) -> Option<(i32, String, String)> {
        if std::env::var_os("BUDDHA_NO_DAEMON").is_some()
            || std::env::var_os("BUDDHA_DISABLE_PHOTON").is_some()
            || std::env::var_os("BUDDHA_DISABLE_BLOOM").is_some()
        {
            return None;
        }
        if !socket_path().exists() {
            return None;
        }
        let resp = send_request(&DaemonRequest::Query { payload: query }).ok()?;
        Some((resp.exit_code, resp.stdout, resp.stderr))
    }

    pub fn run_foreground(json: bool) -> anyhow::Result<()> {
        let sock = socket_path();
        let pid_file = pid_path();
        if let Some(parent) = sock.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // If an existing daemon responds to ping, avoid clobbering it.
        if sock.exists() {
            if let Ok(resp) = send_request(&DaemonRequest::Ping) {
                if resp.ok {
                    let msg = serde_json::json!({
                        "status": "already_running",
                        "pid": resp.pid,
                        "socket": sock.to_string_lossy(),
                        "warmed": resp.warmed,
                    });
                    if json {
                        println!("{}", serde_json::to_string(&msg)?);
                    } else {
                        println!(
                            "buddha daemon already running (pid {:?}, socket {})",
                            resp.pid,
                            sock.display()
                        );
                    }
                    return Ok(());
                }
            }
            let _ = std::fs::remove_file(&sock);
        }

        let warmed = Arc::new(warm_indexes());
        let listener = UnixListener::bind(&sock)?;
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
        let pid = std::process::id();
        let _ = std::fs::write(&pid_file, format!("{pid}\n"));

        let started = Instant::now();
        let shutdown = Arc::new(AtomicBool::new(false));

        for incoming in listener.incoming() {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            match incoming {
                Ok(stream) => {
                    let _ = stream.set_nonblocking(false);
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let warmed_c = warmed.clone();
                    let shutdown_c = shutdown.clone();
                    let sock_c = sock.clone();
                    std::thread::spawn(move || {
                        handle_client(stream, pid, started, &warmed_c, &shutdown_c, &sock_c);
                    });
                }
                Err(_) => {
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                }
            }
        }

        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(&pid_file);
        Ok(())
    }

    fn handle_client(
        mut stream: UnixStream,
        pid: u32,
        started: Instant,
        warmed: &[String],
        shutdown: &AtomicBool,
        sock_path: &std::path::Path,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream);
            if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                return;
            }
        }
        let mut is_shutdown = false;
        let resp = match serde_json::from_str::<DaemonRequest>(&line) {
            Ok(DaemonRequest::Ping) => DaemonResponse {
                ok: true,
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                pid: Some(pid),
                uptime_secs: Some(started.elapsed().as_secs()),
                warmed: Some(warmed.to_vec()),
            },
            Ok(DaemonRequest::Shutdown) => {
                is_shutdown = true;
                shutdown.store(true, Ordering::SeqCst);
                DaemonResponse {
                    ok: true,
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    pid: Some(pid),
                    uptime_secs: Some(started.elapsed().as_secs()),
                    warmed: None,
                }
            }
            Ok(DaemonRequest::Query { payload }) => match execute_query(payload) {
                Ok(out) => DaemonResponse {
                    ok: true,
                    exit_code: 0,
                    stdout: out,
                    stderr: String::new(),
                    pid: None,
                    uptime_secs: None,
                    warmed: None,
                },
                Err(err) => {
                    let (code_str, exit_code) = crate::classify_error(&err);
                    let msg = format!("{:#}", err);
                    DaemonResponse {
                        ok: false,
                        exit_code,
                        stdout: String::new(),
                        stderr: format!("error ({code_str}): {msg}\n"),
                        pid: None,
                        uptime_secs: None,
                        warmed: None,
                    }
                }
            },
            Err(e) => DaemonResponse {
                ok: false,
                exit_code: 2,
                stdout: String::new(),
                stderr: format!("invalid daemon request: {e}\n"),
                pid: None,
                uptime_secs: None,
                warmed: None,
            },
        };
        if let Ok(mut out) = serde_json::to_string(&resp) {
            out.push('\n');
            let _ = stream.write_all(out.as_bytes());
            let _ = stream.flush();
        }
        drop(stream);
        if is_shutdown {
            // Wake blocking `listener.incoming()` immediately so the daemon exits cleanly.
            let _ = UnixStream::connect(sock_path);
        }
    }

    pub fn start_background(json: bool) -> anyhow::Result<()> {
        let sock = socket_path();
        if sock.exists() {
            if let Ok(resp) = send_request(&DaemonRequest::Ping) {
                if resp.ok {
                    let msg = serde_json::json!({
                        "status": "already_running",
                        "pid": resp.pid,
                        "socket": sock.to_string_lossy(),
                        "warmed": resp.warmed,
                    });
                    if json {
                        println!("{}", serde_json::to_string(&msg)?);
                    } else {
                        println!(
                            "buddha daemon already running (pid {:?}, socket {})",
                            resp.pid,
                            sock.display()
                        );
                    }
                    return Ok(());
                }
            }
            let _ = std::fs::remove_file(&sock);
        }

        let exe = std::env::current_exe()?;
        let child = std::process::Command::new(exe)
            .args(["daemon", "start"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let child_pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ping_resp = None;
        while Instant::now() < deadline {
            if let Ok(r) = send_request(&DaemonRequest::Ping) {
                if r.ok {
                    ping_resp = Some(r);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let Some(resp) = ping_resp else {
            anyhow::bail!(
                "buddha daemon (pid {}) failed to start listening at {}",
                child_pid,
                sock.display()
            );
        };
        let msg = serde_json::json!({
            "status": "started",
            "pid": resp.pid.unwrap_or(child_pid),
            "socket": sock.to_string_lossy(),
            "warmed": resp.warmed.unwrap_or_default(),
        });
        if json {
            println!("{}", serde_json::to_string(&msg)?);
        } else {
            println!(
                "buddha daemon started (pid {}, socket {}, warmed: {})",
                resp.pid.unwrap_or(child_pid),
                sock.display(),
                msg["warmed"]
                    .as_array()
                    .map(|a| a
                        .iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", "))
                    .unwrap_or_default()
            );
        }
        Ok(())
    }

    pub fn stop(json: bool) -> anyhow::Result<()> {
        let sock = socket_path();
        let pid_file = pid_path();
        let stopped_pid = match send_request(&DaemonRequest::Shutdown) {
            Ok(resp) if resp.ok => {
                // Wait briefly for socket cleanup
                for _ in 0..40 {
                    if !sock.exists() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                resp.pid
            }
            _ => {
                if sock.exists() {
                    let _ = std::fs::remove_file(&sock);
                }
                if pid_file.exists() {
                    let _ = std::fs::remove_file(&pid_file);
                }
                None
            }
        };
        let msg = serde_json::json!({
            "status": if stopped_pid.is_some() { "stopped" } else { "not_running" },
            "pid": stopped_pid,
            "socket": sock.to_string_lossy(),
        });
        if json {
            println!("{}", serde_json::to_string(&msg)?);
        } else if let Some(p) = stopped_pid {
            println!("buddha daemon stopped (pid {p})");
        } else {
            println!("buddha daemon was not running");
        }
        Ok(())
    }

    pub fn status(json: bool) -> anyhow::Result<()> {
        let sock = socket_path();
        match send_request(&DaemonRequest::Ping) {
            Ok(resp) if resp.ok => {
                let msg = serde_json::json!({
                    "running": true,
                    "pid": resp.pid,
                    "uptimeSecs": resp.uptime_secs,
                    "socket": sock.to_string_lossy(),
                    "warmed": resp.warmed.unwrap_or_default(),
                });
                if json {
                    println!("{}", serde_json::to_string(&msg)?);
                } else {
                    println!(
                        "running (pid {:?}, uptime {}s, socket {}, warmed: {})",
                        resp.pid,
                        resp.uptime_secs.unwrap_or(0),
                        sock.display(),
                        msg["warmed"]
                            .as_array()
                            .map(|a| a
                                .iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(", "))
                            .unwrap_or_default()
                    );
                }
            }
            _ => {
                let msg = serde_json::json!({
                    "running": false,
                    "socket": sock.to_string_lossy(),
                });
                if json {
                    println!("{}", serde_json::to_string(&msg)?);
                } else {
                    println!("stopped (socket {})", sock.display());
                }
            }
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod unix_impl {
    use super::*;

    pub fn try_forward(_query: DaemonQuery) -> Option<(i32, String, String)> {
        None
    }

    pub fn run_foreground(_json: bool) -> anyhow::Result<()> {
        anyhow::bail!("buddha daemon requires a Unix platform")
    }

    pub fn start_background(_json: bool) -> anyhow::Result<()> {
        anyhow::bail!("buddha daemon requires a Unix platform")
    }

    pub fn stop(_json: bool) -> anyhow::Result<()> {
        anyhow::bail!("buddha daemon requires a Unix platform")
    }

    pub fn status(_json: bool) -> anyhow::Result<()> {
        anyhow::bail!("buddha daemon requires a Unix platform")
    }
}

pub use unix_impl::{run_foreground, start_background, status, stop, try_forward};
