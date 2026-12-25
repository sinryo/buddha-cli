//! Lightweight local Unix-domain-socket resident daemon (`buddha daemon start|stop|status`).
//!
//! Keeps the full-text indexes and work catalogs memory-mapped and warm across
//! repeated CLI invocations, eliminating repeated mmap page-fault and regex/setup overhead.
//! All supported commands render to `String` with zero global stdout mutation so concurrent
//! connections never race.

use crate::cmd::common::operation_to_string;
use crate::cmd::local_search::{LocalSearch, RefineArgs};
use buddha_core::path_resolver::{
    cache_dir, cbeta_root, gretil_root, muktabodha_root, research_root, sarit_root, tipitaka_root,
};
use buddha_core::photon_index::{load_inverted_index, load_norm_stream};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonQuery {
    LocalSearch(LocalSearch),
    Trace {
        text: String,
        source: Option<String>,
        scope: Vec<String>,
        max_results: usize,
        by_date: bool,
        json: bool,
    },
    Search {
        query: String,
        source: Option<String>,
        max_results: usize,
        offset: usize,
        loose: bool,
        max_matches_per_file: usize,
        refine: RefineArgs,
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

/// 要求や応答の中身が変わったら上げる。入れ替え前から動いている古い常駐 process に
/// 新しい CLI の問いを渡して、古い答えを受け取ることを防ぐ。
const PROTOCOL: u32 = 3;

pub fn socket_path() -> PathBuf {
    cache_dir().join(format!("buddha-v{PROTOCOL}.sock"))
}

pub fn pid_path() -> PathBuf {
    cache_dir().join(format!("buddha-v{PROTOCOL}.pid"))
}

/// Pre-warm all installed PHOTON inverted/normalized mmap indexes and work catalogs in parallel.
pub fn warm_indexes() -> Vec<String> {
    let mut sources: Vec<(&str, PathBuf, bool)> = vec![
        ("cbeta", cbeta_root(), true),
        ("tipitaka", tipitaka_root(), true),
        ("gretil", gretil_root(), true),
        ("sarit", sarit_root(), true),
        ("muktabodha", muktabodha_root(), true),
        ("research", research_root(), true),
    ];
    sources.extend(
        buddha_core::print_corpus::PRINT_CORPORA
            .iter()
            .map(|c| (c.source, c.tei_root(), false)),
    );
    let mut warmed: Vec<String> = sources
        .par_iter()
        .filter_map(|(name, root, has_norm)| {
            if !root.is_dir() {
                return None;
            }
            // 全文索引があれば、題名の表まで読んでおく。無いときだけ旧い索引を開く。
            if let Some(index) = buddha_core::concord::open(name) {
                index.titles();
                return Some((*name).to_string());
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
    for corpus in buddha_core::print_corpus::PRINT_CORPORA {
        if !corpus.catalog().works.is_empty() {
            warmed.push(format!("{}-work-catalog", corpus.slug));
        }
    }
    warmed
}

fn execute_query(q: DaemonQuery) -> anyhow::Result<String> {
    match q {
        DaemonQuery::LocalSearch(search) => search.run(),
        DaemonQuery::Trace {
            text,
            source,
            scope,
            max_results,
            by_date,
            json,
        } => {
            let val = buddha_core::operations::trace(
                &text,
                source.as_deref(),
                &scope,
                max_results,
                by_date,
            )
            .map_err(anyhow::Error::msg)?;
            operation_to_string(val, json)
        }
        DaemonQuery::Search {
            query,
            source,
            max_results,
            offset,
            loose,
            max_matches_per_file,
            refine,
            json,
        } => operation_to_string(
            super::local_search::search_all(
                query,
                source,
                max_results,
                offset,
                loose,
                max_matches_per_file,
                refine,
            )?,
            json,
        ),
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

        buddha_core::concord::stay_resident();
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
