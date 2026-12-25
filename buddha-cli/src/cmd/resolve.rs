use crate::{
    best_match, best_match_gretil, load_or_build_cbeta_index_cli, load_or_build_gretil_index_cli,
    load_or_build_muktabodha_index_cli, load_or_build_research_index_cli,
    load_or_build_sarit_index_cli, load_or_build_tipitaka_index_cli, ScoredHit,
};
use serde_json::json;
use std::path::Path;

fn format_title_candidates(
    source: &str,
    hits: impl Iterator<Item = (f32, String, String, String)>,
    min_score: f32,
    prefer_source: Option<&str>,
) -> Vec<(f32, serde_json::Value)> {
    let mut out: Vec<(f32, serde_json::Value)> = Vec::new();
    let bias = if prefer_source == Some(source) {
        0.02
    } else {
        0.0
    };
    let tool_name = format!("{}_fetch", source);
    for (score, raw_id, title, path) in hits {
        if score < min_score {
            continue;
        }
        let id = if source == "tipitaka" {
            Path::new(&path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&raw_id)
                .to_string()
        } else {
            raw_id
        };
        let v = json!({
            "source": source,
            "id": &id,
            "title": &title,
            "score": score,
            "path": &path,
            "fetch": {"tool": &tool_name, "args": {"id": &id}},
            "resolvedBy": "title-index"
        });
        out.push((score + bias, v));
    }
    out
}

fn resolve_title_candidates(
    source: &str,
    entries: &[buddha_core::IndexEntry],
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
    use_sanskrit: bool,
) -> Vec<(f32, serde_json::Value)> {
    let hits: Vec<ScoredHit> = if use_sanskrit {
        best_match_gretil(entries, q, limit_per_source)
    } else {
        best_match(entries, q, limit_per_source)
    };
    format_title_candidates(
        source,
        hits.into_iter().map(|h| {
            (
                h.score,
                h.entry.id.clone(),
                h.entry.title.clone(),
                h.entry.path.clone(),
            )
        }),
        min_score,
        prefer_source,
    )
}

fn resolve_title_candidates_fast(
    source: &str,
    json_name: &str,
    validator: buddha_core::fast_search::IndexValidator,
    fallback_loader: fn() -> Vec<buddha_core::IndexEntry>,
    q: &str,
    limit_per_source: usize,
    min_score: f32,
    prefer_source: Option<&str>,
    use_sanskrit: bool,
) -> Vec<(f32, serde_json::Value)> {
    let json_path = buddha_core::path_resolver::cache_dir().join(json_name);
    let hits = if source == "research" && !buddha_core::article::jstage_available() {
        None
    } else {
        buddha_core::fast_search::search_index_bin_best_match(
            &json_path,
            q,
            limit_per_source,
            use_sanskrit,
            validator,
        )
    };
    if let Some(hits) = hits {
        return format_title_candidates(
            source,
            hits.into_iter()
                .map(|(score, e)| (score, e.id, e.title, e.path)),
            min_score,
            prefer_source,
        );
    }
    let idx = fallback_loader();
    resolve_title_candidates(
        source,
        &idx,
        q,
        limit_per_source,
        min_score,
        prefer_source,
        use_sanskrit,
    )
}

/// Resolve candidate for a curated common name; non-local Taishō works point to SAT.
pub(crate) fn common_title_candidate(
    c: &buddha_core::common_titles::CommonTitle,
) -> serde_json::Value {
    if c.is_local() {
        json!({
            "source": "cbeta",
            "id": c.id,
            "title": c.title,
            "score": 1.0,
            "fetch": {"tool": "cbeta_fetch", "args": {"id": c.id}},
            "resolvedBy": "common-name"
        })
    } else {
        json!({
            "source": "sat",
            "id": c.id,
            "title": c.title,
            "score": 1.0,
            "fetch": {"tool": "sat_search", "args": {"query": c.title}},
            "note": "this Taishō vols. 56–84 work has not been imported: read via SAT, or SHINZEN for Shingon works",
            "resolvedBy": "common-name"
        })
    }
}

pub(crate) fn resolve(
    query: &str,
    sources: &[String],
    limit_per_source: usize,
    limit_total: usize,
    prefer_source: Option<&str>,
    min_score: f32,
    fast: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    let q = query.trim();
    if q.is_empty() {
        if json_out {
            println!(
                "{}",
                json!({"jsonrpc":"2.0","id":null,"result":{"content":[{"type":"text","text":"query is empty"}],"_meta":{"query":q,"count":0,"candidates":[]}}})
            );
        } else {
            eprintln!("query is empty");
        }
        return Ok(());
    }

    let default_sources: Vec<String> = vec![
        "cbeta".into(),
        "tipitaka".into(),
        "gretil".into(),
        "sarit".into(),
        "muktabodha".into(),
        "shinzen".into(),
        "shoku_shinzen".into(),
        "kobo_zenshu".into(),
        "teihon_kobo_zenshu".into(),
        "research".into(),
    ];
    let sources = if sources.is_empty() {
        &default_sources
    } else {
        sources
    };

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
                let bias = if prefer_source == Some("cbeta") {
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
                if buddha_core::path_resolver::resolve_cbeta_path_direct(&id_norm).is_none() {
                    cand.as_object_mut().unwrap().remove("fetch");
                    cand["score"] = json!(0.0);
                    cand["resolvedBy"] = json!("unavailable-id");
                    cand["note"] = json!(buddha_core::path_resolver::cbeta_missing_hint(&id_norm).unwrap_or_else(|| "Not in local CBETA; try SAT or a title search, and shinzen-work-catalog for Shingon works.".to_string()));
                    cand["next"] =
                        json!({"command":format!("buddha sat-search --query {}", id_norm)});
                }
                cands_scored.push((1.20 + bias, cand));
                direct_id_mode = true;
            }
        }
    }

    // 活字叢書の作品 ID・頁 ID
    let print_ids = buddha_core::operations::resolve_print_ids(q, sources, prefer_source);
    direct_id_mode |= !print_ids.is_empty();
    cands_scored.extend(print_ids);

    // Tipitaka: DN/MN/SN/AN/KN + digits
    if sources.iter().any(|s| s == "tipitaka") {
        for pref in ["DN", "MN", "SN", "AN", "KN"] {
            if q_upper.starts_with(pref) {
                let rest = q_upper[pref.len()..].to_string();
                // Take only the contiguous leading digits (mirror the CBETA path).
                // `filter` grabbed digits anywhere in `rest`, so e.g. "Anguttara 5"
                // (-> "ANGUTTARA5") was mis-resolved to a bogus direct ID.
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() {
                    if let Ok(n) = digits.parse::<u32>() {
                        let id_norm = format!("{}{}", pref, n);
                        let bias = if prefer_source == Some("tipitaka") {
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
    if sources.iter().any(|s| s == "tipitaka") && q_nospace.contains(".mul") {
        let stem = q_nospace.clone();
        let bias = if prefer_source == Some("tipitaka") {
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

    cands_scored.extend(buddha_mcp::server::resolve_crosswalk_candidates(
        q,
        sources,
        prefer_source,
    ));

    // Common scripture names (法華経, 大日経, 十住心論 …) that title indexes miss.
    if !direct_id_mode {
        for c in buddha_core::common_titles::common_title_matches(q) {
            cands_scored.push((1.15, common_title_candidate(c)));
        }
    }

    // Confidence-gated early exit (`--fast`): skip full 8-corpus title scan when a curated
    // common-name or crosswalk match already resolved with confidence 1.0.
    let early_exit = fast
        && cands_scored.iter().any(|(s, v)| {
            *s >= 1.05
                && matches!(
                    v.get("resolvedBy").and_then(|x| x.as_str()),
                    Some("direct-id" | "common-name" | "crosswalk")
                )
        });

    // Title index resolution (parallelize across corpora)
    if !direct_id_mode && !early_exit {
        let do_cbeta = sources.iter().any(|s| s == "cbeta");
        let do_tipitaka = sources.iter().any(|s| s == "tipitaka");
        let do_gretil = sources.iter().any(|s| s == "gretil");
        let do_sarit = sources.iter().any(|s| s == "sarit");
        let do_muktabodha = sources.iter().any(|s| s == "muktabodha");
        let do_research = sources.iter().any(|s| s == "research");

        use buddha_core::fast_search::IndexValidator;
        std::thread::scope(|scope| {
            let h_cbeta = if do_cbeta {
                Some(scope.spawn(|| {
                    resolve_title_candidates_fast(
                        "cbeta",
                        "cbeta-index.json",
                        IndexValidator::Basic,
                        load_or_build_cbeta_index_cli,
                        q,
                        limit_per_source,
                        min_score,
                        prefer_source,
                        false,
                    )
                }))
            } else {
                None
            };
            let h_tipitaka = if do_tipitaka {
                Some(scope.spawn(|| {
                    resolve_title_candidates_fast(
                        "tipitaka",
                        "tipitaka-index.json",
                        IndexValidator::Tipitaka,
                        load_or_build_tipitaka_index_cli,
                        q,
                        limit_per_source,
                        min_score,
                        prefer_source,
                        false,
                    )
                }))
            } else {
                None
            };
            let h_gretil = if do_gretil {
                Some(scope.spawn(|| {
                    resolve_title_candidates_fast(
                        "gretil",
                        "gretil-index.json",
                        IndexValidator::Basic,
                        load_or_build_gretil_index_cli,
                        q,
                        limit_per_source,
                        min_score,
                        prefer_source,
                        true,
                    )
                }))
            } else {
                None
            };
            let h_sarit = if do_sarit {
                Some(scope.spawn(|| {
                    resolve_title_candidates_fast(
                        "sarit",
                        "sarit-index.json",
                        IndexValidator::Basic,
                        load_or_build_sarit_index_cli,
                        q,
                        limit_per_source,
                        min_score,
                        prefer_source,
                        true,
                    )
                }))
            } else {
                None
            };
            let h_muktabodha = if do_muktabodha {
                Some(scope.spawn(|| {
                    resolve_title_candidates_fast(
                        "muktabodha",
                        "muktabodha-index.json",
                        IndexValidator::Basic,
                        load_or_build_muktabodha_index_cli,
                        q,
                        limit_per_source,
                        min_score,
                        prefer_source,
                        false,
                    )
                }))
            } else {
                None
            };
            let h_research = if do_research && buddha_core::path_resolver::research_root().is_dir()
            {
                Some(scope.spawn(|| {
                    resolve_title_candidates_fast(
                        "research",
                        "research-index.json",
                        IndexValidator::Research,
                        load_or_build_research_index_cli,
                        q,
                        limit_per_source,
                        min_score,
                        prefer_source,
                        false,
                    )
                }))
            } else {
                None
            };

            for h in [
                h_cbeta,
                h_tipitaka,
                h_gretil,
                h_sarit,
                h_muktabodha,
                h_research,
            ] {
                if let Some(handle) = h {
                    cands_scored.extend(handle.join().unwrap_or_default());
                }
            }
        });
        cands_scored.extend(buddha_core::operations::resolve_print_titles(
            q,
            sources,
            limit_per_source,
            min_score,
            prefer_source,
        ));
    }

    // Sort and deduplicate
    for (_, candidate) in &mut cands_scored {
        buddha_core::operations::check_direct_candidate(candidate);
    }
    buddha_core::operations::rank_resolve_candidates(&mut cands_scored, q);
    let mut candidates: Vec<serde_json::Value> = Vec::new();
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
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

    if json_out {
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
            summary.push_str("0 candidates. Try a shorter title, variant or traditional characters, or another corpus; works of Taisho volumes 56–84 that are not installed: SAT; Shingon works: shinzen-work-catalog.\n");
        }

        let meta = json!({
            "query": q,
            "sources": sources,
            "count": candidates.len(),
            "candidates": candidates,
            "pick": pick
        });
        let envelope = json!({
            "jsonrpc": "2.0",
            "id": null,
            "result": {
                "content": [{"type": "text", "text": summary}],
                "_meta": meta
            }
        });
        println!("{}", super::common::cli_json(&envelope)?);
    } else {
        println!("Candidates for '{}':", q);
        for (i, c) in candidates.iter().enumerate() {
            let src = c.get("source").and_then(|v| v.as_str()).unwrap_or("");
            let cid = c.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let title = c.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let sc = c.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if title.is_empty() {
                println!("{}. [{}] {} (score {:.3})", i + 1, src, cid, sc);
            } else {
                println!("{}. [{}] {}  {} (score {:.3})", i + 1, src, cid, title, sc);
            }
        }
        if candidates.is_empty() {
            println!("0 candidates. Try a shorter title, variant or traditional characters, or another corpus; works of Taisho volumes 56–84 that are not installed: SAT; Shingon works: shinzen-work-catalog.");
        }
    }
    Ok(())
}
