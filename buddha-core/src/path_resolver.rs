use crate::IndexEntry;
use glob::glob;
use ignore::WalkBuilder;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub fn buddha_home() -> PathBuf {
    // BUDDHA_DIR takes priority
    if let Ok(p) = std::env::var("BUDDHA_DIR") {
        return PathBuf::from(p);
    }
    // Fallback: legacy DAIZO_DIR
    if let Ok(p) = std::env::var("DAIZO_DIR") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let new_dir = home.join(".buddha");
    let old_dir = home.join(".daizo");
    // ~/.daizo → ~/.buddha migration
    if !new_dir.exists() && old_dir.exists() {
        let _ = std::fs::rename(&old_dir, &new_dir);
    }
    if !new_dir.exists() {
        let _ = std::fs::create_dir_all(&new_dir);
    }
    new_dir
}

pub fn cbeta_root() -> PathBuf {
    buddha_home().join("xml-p5")
}
pub fn tipitaka_root() -> PathBuf {
    buddha_home().join("tipitaka-xml").join("romn")
}
pub fn gretil_root() -> PathBuf {
    buddha_home().join("GRETIL").join("1_sanskr").join("tei")
}
pub fn sarit_root() -> PathBuf {
    buddha_home().join("SARIT-corpus")
}
pub fn muktabodha_root() -> PathBuf {
    buddha_home().join("MUKTABODHA")
}
pub fn research_root() -> PathBuf {
    if let Ok(p) = std::env::var("BUDDHA_RESEARCH_DIR") {
        return PathBuf::from(p);
    }
    buddha_home().join("RESEARCH")
}
pub fn shinzen_root() -> PathBuf {
    if let Ok(p) = std::env::var("BUDDHA_SHINZEN_DIR") {
        return PathBuf::from(p);
    }
    buddha_home().join("SHINZEN")
}
pub fn shinzen_kunten_tei_root() -> PathBuf {
    shinzen_root().join("kunten_tei_xml")
}

/// 続真言宗全書(SHOKU_SHINZEN)。SHINZEN と同一の volme_XX_page_YYY.xml 形式。
pub fn shoku_shinzen_root() -> PathBuf {
    if let Ok(p) = std::env::var("BUDDHA_SHOKU_SHINZEN_DIR") {
        return PathBuf::from(p);
    }
    buddha_home().join("SHOKU_SHINZEN")
}
pub fn shoku_shinzen_kunten_tei_root() -> PathBuf {
    shoku_shinzen_root().join("kunten_tei_xml")
}
pub fn shoku_shinzen_library_available() -> bool {
    let root = shoku_shinzen_kunten_tei_root();
    if !root.is_dir() {
        return false;
    }
    WalkBuilder::new(root)
        .max_depth(Some(1))
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .build()
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry.file_type().is_some_and(|ft| ft.is_file())
                && entry
                    .path()
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case("xml"))
                    .unwrap_or(false)
        })
}
pub fn shinzen_library_available() -> bool {
    let root = shinzen_kunten_tei_root();
    if !root.is_dir() {
        return false;
    }
    WalkBuilder::new(root)
        .max_depth(Some(1))
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .build()
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            entry.file_type().is_some_and(|ft| ft.is_file())
                && entry
                    .path()
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.eq_ignore_ascii_case("xml"))
                    .unwrap_or(false)
        })
}
pub fn cache_dir() -> PathBuf {
    buddha_home().join("cache")
}

pub fn find_in_dir(root: &Path, stem_hint: &str) -> Option<PathBuf> {
    let hint = stem_hint.to_lowercase();
    let result: Mutex<Option<PathBuf>> = Mutex::new(None);

    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .build_parallel()
        .run(|| {
            let hint = hint.clone();
            let result = &result;
            Box::new(move |entry| {
                if result.lock().unwrap().is_some() {
                    return ignore::WalkState::Quit;
                }
                if let Ok(e) = entry {
                    if e.file_type().is_some_and(|ft| ft.is_file()) {
                        if let Some(stem) = e.path().file_stem().and_then(|s| s.to_str()) {
                            if stem.to_lowercase().contains(&hint)
                                && e.path().extension().and_then(|s| s.to_str()) == Some("xml")
                            {
                                *result.lock().unwrap() = Some(e.path().to_path_buf());
                                return ignore::WalkState::Quit;
                            }
                        }
                    }
                }
                ignore::WalkState::Continue
            })
        });

    result.into_inner().unwrap()
}

pub fn find_exact_file_by_name(root: &Path, filename: &str) -> Option<PathBuf> {
    let target = filename.to_lowercase();
    let result: Mutex<Option<PathBuf>> = Mutex::new(None);

    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .build_parallel()
        .run(|| {
            let target = target.clone();
            let result = &result;
            Box::new(move |entry| {
                if result.lock().unwrap().is_some() {
                    return ignore::WalkState::Quit;
                }
                if let Ok(e) = entry {
                    if e.file_type().is_some_and(|ft| ft.is_file()) {
                        if let Some(name) = e.path().file_name().and_then(|s| s.to_str()) {
                            if name.to_lowercase() == target {
                                *result.lock().unwrap() = Some(e.path().to_path_buf());
                                return ignore::WalkState::Quit;
                            }
                        }
                    }
                }
                ignore::WalkState::Continue
            })
        });

    result.into_inner().unwrap()
}

/// Fast direct path resolution for CBETA using glob patterns.
/// This avoids expensive directory traversal when the ID format is known.
pub fn resolve_cbeta_path_direct(id: &str) -> Option<PathBuf> {
    resolve_cbeta_path_direct_at(&cbeta_root(), id)
}

/// Accepts the usual ways people write a CBETA number and maps them to the file:
/// `T0235`, `T235`, `T8n235`, `T08n0235`, `T0924A` / `T924A` (lettered sub-texts),
/// `T0924` (falls back to the first lettered part when no plain file exists),
/// `J19nB044`, `GA021n0019`.
fn resolve_cbeta_path_direct_at(root: &Path, id: &str) -> Option<PathBuf> {
    static ID_RE: OnceLock<Regex> = OnceLock::new();
    let re = ID_RE.get_or_init(|| {
        Regex::new(r"^([A-Za-z]{1,2})(?:(\d{1,3})[nN])?([A-Za-z]?)(\d{1,4})([A-Za-z]?)$").unwrap()
    });
    let c = re.captures(id.trim())?;
    let canon = c[1].to_uppercase();
    let vol: Option<u32> = c.get(2).and_then(|m| m.as_str().parse().ok());
    let pre = c
        .get(3)
        .map(|m| m.as_str().to_uppercase())
        .unwrap_or_default();
    let digits = &c[4];
    let suf = c.get(5).map(|m| m.as_str()).unwrap_or("");
    let width = 4usize.saturating_sub(pre.len());
    let num = format!("{}{:0>width$}", pre, digits, width = width);

    // O(1) direct stat fast path when volume is explicitly specified (e.g. T08n0235, T09n0262)
    if let Some(v) = vol {
        for vwidth in [2usize, 3usize] {
            let vdir = format!("{}{:0>vwidth$}", canon, v, vwidth = vwidth);
            let dir = root.join(&canon).join(&vdir);
            if !dir.is_dir() {
                continue;
            }
            let exact_file = dir.join(format!("{}n{}{}.xml", vdir, num, suf));
            if exact_file.is_file() {
                return Some(exact_file);
            }
            if !suf.is_empty() {
                let alt_suf = if suf.chars().all(|ch| ch.is_ascii_uppercase()) {
                    suf.to_ascii_lowercase()
                } else {
                    suf.to_ascii_uppercase()
                };
                let alt_file = dir.join(format!("{}n{}{}.xml", vdir, num, alt_suf));
                if alt_file.is_file() {
                    return Some(alt_file);
                }
            }
        }
    }

    let pattern = format!(
        "{}/{}/{}*/{}*n{}*.xml",
        root.display(),
        canon,
        canon,
        canon,
        num
    );
    let mut exact: Vec<PathBuf> = Vec::new();
    let mut lettered: Vec<PathBuf> = Vec::new();
    for path in glob(&pattern).ok()?.filter_map(|e| e.ok()) {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let Some((head, tail)) = stem.split_once('n') else {
            continue;
        };
        let file_vol: Option<u32> = head[canon.len().min(head.len())..].parse().ok();
        if vol.is_some() && file_vol != vol {
            continue;
        }
        let Some(rest) = tail.strip_prefix(num.as_str()) else {
            continue;
        };
        // No suffix asked: a lettered part (T0924 → T19n0924A) is the fallback.
        // Suffix asked: tolerate case (T0236A → T08n0236a).
        let lettered_part = if suf.is_empty() {
            rest.len() == 1 && rest.chars().all(|c| c.is_ascii_alphabetic())
        } else {
            rest.eq_ignore_ascii_case(suf)
        };
        if rest == suf {
            exact.push(path);
        } else if lettered_part {
            lettered.push(path);
        }
    }
    exact.sort();
    lettered.sort();
    exact
        .into_iter()
        .next()
        .or_else(|| lettered.into_iter().next())
}

/// Why a CBETA id may be missing locally, for the not-found message. The bundled
/// CBETA XML has Taishō vols. 1–55 and 85; vols. 56–84 (nos. 2185–2731, Japanese
/// works such as Kūkai's) must be read through SAT, or SHINZEN for Shingon works.
pub fn cbeta_missing_hint(id: &str) -> Option<String> {
    let re = Regex::new(r"^[Tt](?:\d{1,3}[nN])?0*(\d{1,4})[A-Za-z]?$").ok()?;
    let no: u32 = re.captures(id.trim())?[1].parse().ok()?;
    (2185..=2731).contains(&no).then(|| {
        format!(
            "T{:04} is in Taishō vols. 56–84 (Japanese works), which local CBETA does not include; \
             use sat-search/sat-fetch, or shinzen-work-catalog for Shingon works",
            no
        )
    })
}

/// Resolve CBETA path by canonical id, trying fast glob first, then fallback scan.
pub fn resolve_cbeta_path_by_id(id: &str) -> Option<PathBuf> {
    // Try fast direct resolution first
    if let Some(path) = resolve_cbeta_path_direct(id) {
        return Some(path);
    }

    let root = cbeta_root();

    // fallback: anywhere *id*.xml
    let id_lower = id.to_lowercase();
    let result: Mutex<Option<PathBuf>> = Mutex::new(None);

    WalkBuilder::new(&root)
        .hidden(false)
        .git_ignore(false)
        .build_parallel()
        .run(|| {
            let id_lower = id_lower.clone();
            let result = &result;
            Box::new(move |entry| {
                if result.lock().unwrap().is_some() {
                    return ignore::WalkState::Quit;
                }
                if let Ok(e) = entry {
                    if e.file_type().is_some_and(|ft| ft.is_file()) {
                        let name = e.file_name().to_string_lossy().to_lowercase();
                        if name.contains(&id_lower) && name.ends_with(".xml") {
                            *result.lock().unwrap() = Some(e.path().to_path_buf());
                            return ignore::WalkState::Quit;
                        }
                    }
                }
                ignore::WalkState::Continue
            })
        });

    result.into_inner().unwrap()
}

/// Fast direct path resolution for Tipitaka using Nikāya codes or file stems.
/// Supports: DN, MN, SN, AN, KN (e.g., "DN1", "MN1", "SN1.1") or direct file stems (e.g., "s0101m.mul")
pub fn resolve_tipitaka_path_direct(id: &str) -> Option<PathBuf> {
    let root = tipitaka_root();
    // Try direct file stem match first (e.g., "s0101m.mul" -> "s0101m.mul.xml")
    let direct_path = root.join(format!("{}.xml", id));
    if direct_path.exists() {
        return Some(direct_path);
    }

    // Try with common suffixes (fastest path for known file stems)
    for suffix in &[".mul.xml", ".att.xml", ".tik.xml", ".nrf.xml"] {
        let path = root.join(format!("{}{}", id, suffix));
        if path.exists() {
            return Some(path);
        }
    }

    // Recognized Nikāya IDs are exact aliases, never partial filename queries.
    if let Some(result) = resolve_nikaya_id(&root, id) {
        return result;
    }
    None
}

/// Some(None) means a recognized but nonexistent alias; do not fall back to fuzzy matching.
fn resolve_nikaya_id(root: &Path, id: &str) -> Option<Option<PathBuf>> {
    let upper = id.trim().to_ascii_uppercase();
    let re = Regex::new(r"^(DN|MN|SN|AN|KN)\s*(\d+)?(?:\.(\d+))?$").ok()?;
    let caps = re.captures(&upper)?;
    let nikaya = &caps[1];
    let number = caps
        .get(2)
        .map(|m| m.as_str().parse::<usize>().unwrap_or(usize::MAX))
        .unwrap_or(1);
    let sub = caps
        .get(3)
        .map(|m| m.as_str().parse::<usize>().unwrap_or(usize::MAX));
    if number == 0 || sub == Some(0) {
        return Some(None);
    }
    let code = match nikaya {
        "DN" => "01",
        "MN" => "02",
        "SN" => "03",
        "AN" => "04",
        _ => "05",
    };
    // DN/MN have continuous canonical sutta numbering across their three volumes.
    if matches!(nikaya, "DN" | "MN") {
        if sub.is_some() {
            return Some(None);
        }
        let bounds = if nikaya == "DN" {
            [13, 23, 34]
        } else {
            [50, 100, 152]
        };
        let Some(volume) = bounds.iter().position(|end| number <= *end).map(|n| n + 1) else {
            return Some(None);
        };
        let path = root.join(format!("s{code}{volume:02}m.mul.xml"));
        return Some(path.is_file().then_some(path));
    }
    let pattern = format!("{}/s{}*m*.xml", root.display(), code);
    let mut paths: Vec<_> = glob(&pattern)
        .ok()?
        .filter_map(Result::ok)
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            !name.contains(".toc.") && (name.contains(".mul") || name.contains(".nrf"))
        })
        .collect();
    paths.sort();
    let division = Regex::new(r#"<div\b[^>]*\btype="samyutta"[^>]*>"#).unwrap();
    let numbered = Regex::new(
        r#"<(?:p|head)\b[^>]*\brend="subhead"[^>]*>\s*(\d+)(?:[-–](\d+))?\.\s*[^<]*[Ss]utt"#,
    )
    .unwrap();
    let mut previous = 0;
    let mut remaining = sub;
    for path in paths {
        let xml = crate::read_file_with_encoding(&path)?;
        let section = if nikaya == "SN" {
            let divisions: Vec<_> = division.find_iter(&xml).collect();
            let index = number.saturating_sub(previous + 1);
            previous += divisions.len();
            if number > previous {
                continue;
            }
            let start = divisions.get(index)?.end();
            &xml[start
                ..divisions
                    .get(index + 1)
                    .map(|m| m.start())
                    .unwrap_or(xml.len())]
        } else {
            let book = Regex::new(&format!(
                r#"<div\b[^>]*\bid="{}{}"[^>]*>"#,
                nikaya.to_ascii_lowercase(),
                number
            ))
            .unwrap();
            if !book.is_match(&xml) {
                continue;
            }
            &xml
        };
        if let Some(n) = remaining {
            let count: usize = if nikaya == "AN" && number == 1 {
                let paras = Regex::new(r#"<p\b[^>]*\bn="(\d+)""#).unwrap();
                paras
                    .captures_iter(section)
                    .filter_map(|c| c[1].parse::<usize>().ok())
                    .max()
                    .unwrap_or(0)
            } else {
                numbered
                    .captures_iter(section)
                    .map(|c| {
                        let first = c[1].parse::<usize>().unwrap_or(0);
                        c.get(2)
                            .and_then(|m| m.as_str().parse::<usize>().ok())
                            .unwrap_or(first)
                            .saturating_sub(first)
                            + 1
                    })
                    .sum()
            };
            if n > count {
                if nikaya == "AN" {
                    remaining = Some(n - count);
                    continue;
                }
                return Some(None);
            }
        }
        return Some(Some(path));
    }
    Some(None)
}

/// Nearby installed Nikāya aliases for a failed exact ID lookup (not replacement text).
pub fn tipitaka_nearby_ids(id: &str) -> Vec<String> {
    let re = Regex::new(r"(?i)^(DN|MN|SN|AN|KN)\s*(\d+)(?:\.\d+)?$").unwrap();
    let Some(c) = re.captures(id.trim()) else {
        return Vec::new();
    };
    let prefix = c[1].to_ascii_uppercase();
    let maximum = match prefix.as_str() {
        "DN" => 34,
        "MN" => 152,
        "SN" => 56,
        "AN" => 11,
        _ => 19,
    };
    let wanted = c[2].parse::<usize>().unwrap_or(usize::MAX);
    let mut numbers: Vec<usize> = (1..=maximum).collect();
    numbers.sort_by_key(|n| (n.abs_diff(wanted), *n));
    numbers
        .into_iter()
        .filter_map(|n| {
            let candidate = format!("{prefix}{n}");
            resolve_tipitaka_path_direct(&candidate).map(|_| candidate)
        })
        .take(3)
        .collect()
}

/// For Tipitaka, find the smallest numeric-sequence file that shares the same base.
pub fn find_tipitaka_content_for_base(base: &str) -> Option<PathBuf> {
    let root = tipitaka_root();
    let base_lower = base.to_lowercase();
    let best: Mutex<Option<(u32, PathBuf)>> = Mutex::new(None);

    WalkBuilder::new(&root)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .build_parallel()
        .run(|| {
            let base_lower = base_lower.clone();
            let best = &best;
            Box::new(move |entry| {
                if let Ok(e) = entry {
                    if e.file_type().is_some_and(|ft| ft.is_file()) {
                        let p = e.path();
                        if p.extension().and_then(|s| s.to_str()) != Some("xml") {
                            return ignore::WalkState::Continue;
                        }
                        let name = p
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_lowercase();
                        if !name.contains(&base_lower) {
                            return ignore::WalkState::Continue;
                        }
                        if name.contains("toc") || name.contains("sitemap") || name.contains("tree")
                        {
                            return ignore::WalkState::Continue;
                        }
                        let num = name
                            .trim_end_matches(".xml")
                            .chars()
                            .rev()
                            .take_while(|c| c.is_ascii_digit())
                            .collect::<String>();
                        let n = num.chars().rev().collect::<String>();
                        let rank = if n.is_empty() {
                            u32::MAX
                        } else {
                            n.parse::<u32>().unwrap_or(u32::MAX)
                        };
                        let mut guard = best.lock().unwrap();
                        if guard.as_ref().map(|(bn, _)| rank < *bn).unwrap_or(true) {
                            *guard = Some((rank, p.to_path_buf()));
                        }
                    }
                }
                ignore::WalkState::Continue
            })
        });

    best.into_inner().unwrap().map(|(_, p)| p)
}

/// Resolve a Tipitaka XML path by id (stem) using fast direct resolution first, then index fallbacks.
pub fn resolve_tipitaka_by_id(index: &[IndexEntry], id: &str) -> Option<PathBuf> {
    // Try fast direct resolution first (no index needed)
    if let Some(path) = resolve_tipitaka_path_direct(id) {
        return Some(path);
    }

    if resolve_nikaya_id(&tipitaka_root(), id).is_some() {
        return None;
    }

    // Fallback: exact stem match in index
    for e in index.iter() {
        if Path::new(&e.path)
            .file_stem()
            .map(|s| s == id)
            .unwrap_or(false)
        {
            return Some(PathBuf::from(&e.path));
        }
    }
    // sequential variant (id + digits)
    let mut best_seq: Option<(u32, PathBuf)> = None;
    for e in index.iter() {
        if let Some(stem) = Path::new(&e.path).file_stem().and_then(|s| s.to_str()) {
            if let Some(rest) = stem.strip_prefix(id) {
                let digits = rest
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>();
                if !digits.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(n) = digits.parse::<u32>() {
                        if best_seq.as_ref().map(|(bn, _)| n < *bn).unwrap_or(true) {
                            best_seq = Some((n, PathBuf::from(&e.path)));
                        }
                    }
                }
            }
        }
    }
    if let Some((_, p)) = best_seq {
        return Some(p);
    }
    // base-content fallback
    if let Some(p) = find_tipitaka_content_for_base(id) {
        return Some(p);
    }
    // exact filename fallback
    find_exact_file_by_name(&tipitaka_root(), &format!("{}.xml", id))
}

/// Fast direct path resolution for GRETIL using direct file access or glob patterns.
/// Supports: full file stem (e.g., "sa_saddharmapuNDarIka") or partial name (e.g., "saddharmapuNDarIka")
pub fn resolve_gretil_path_direct(id: &str) -> Option<PathBuf> {
    let root = gretil_root();

    // Try exact file stem match first (fastest path)
    let exact_path = root.join(format!("{}.xml", id));
    if exact_path.exists() {
        return Some(exact_path);
    }

    // Try with "sa_" prefix if not present
    if !id.starts_with("sa_") {
        let prefixed_path = root.join(format!("sa_{}.xml", id));
        if prefixed_path.exists() {
            return Some(prefixed_path);
        }
    }

    // Try glob pattern for partial matches (e.g., "saddharmapuNDarIka" -> "sa_saddharmapuNDarIka*.xml")
    let pattern = if id.starts_with("sa_") {
        format!("{}/{}*.xml", root.display(), id)
    } else {
        format!("{}/sa_{}*.xml", root.display(), id)
    };

    if let Ok(paths) = glob(&pattern) {
        let mut found: Vec<PathBuf> = paths
            .filter_map(|e| e.ok())
            .filter(|p| {
                // Filter out commentary and alternative versions if main text available
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                !name.contains("-comm") && !name.contains("-alt")
            })
            .collect();
        // Sort to get consistent results
        found.sort();
        if let Some(first) = found.first() {
            return Some(first.clone());
        }

        // If no non-commentary found, try again including all matches
        let pattern_all = if id.starts_with("sa_") {
            format!("{}/{}*.xml", root.display(), id)
        } else {
            format!("{}/sa_{}*.xml", root.display(), id)
        };
        if let Ok(paths) = glob(&pattern_all) {
            let mut found_all: Vec<PathBuf> = paths.filter_map(|e| e.ok()).collect();
            found_all.sort();
            if let Some(first) = found_all.first() {
                return Some(first.clone());
            }
        }
    }

    // Case-insensitive glob pattern fallback
    let pattern_ci = format!("{}/sa_*{}*.xml", root.display(), id.to_lowercase());
    if let Ok(paths) = glob(&pattern_ci) {
        let mut found: Vec<PathBuf> = paths
            .filter_map(|e| e.ok())
            .filter(|p| {
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                name.contains(&id.to_lowercase())
            })
            .collect();
        found.sort();
        if let Some(first) = found.first() {
            return Some(first.clone());
        }
    }

    None
}

/// Fast direct path resolution for SARIT using direct file access.
/// Supports: file stem (e.g., "asvaghosa-buddhacarita") and tries both repository root
/// and "transliterated/" subdir.
pub fn resolve_sarit_path_direct(id: &str) -> Option<PathBuf> {
    // Avoid accidental path traversal; SARIT IDs should be file stems.
    if id.contains('/') || id.contains('\\') {
        return None;
    }
    let root = sarit_root();

    let fname = if id.ends_with(".xml") {
        id.to_string()
    } else {
        format!("{}.xml", id)
    };

    let p0 = root.join(&fname);
    if p0.exists() {
        return Some(p0);
    }
    let p1 = root.join("transliterated").join(&fname);
    if p1.exists() {
        return Some(p1);
    }
    None
}

/// Resolve a SARIT TEI path by id (file stem) using fast direct resolution first, then index fallbacks.
pub fn resolve_sarit_by_id(index: &[IndexEntry], id: &str) -> Option<PathBuf> {
    if let Some(path) = resolve_sarit_path_direct(id) {
        return Some(path);
    }
    // exact stem match via index first
    for e in index.iter() {
        if Path::new(&e.path)
            .file_stem()
            .map(|s| s == id)
            .unwrap_or(false)
        {
            return Some(PathBuf::from(&e.path));
        }
    }
    // directory scan fallback (can be expensive)
    if let Some(p) = find_in_dir(&sarit_root(), id) {
        return Some(p);
    }
    // exact filename fallback
    find_exact_file_by_name(&sarit_root(), &format!("{}.xml", id)).or_else(|| {
        find_exact_file_by_name(&sarit_root().join("transliterated"), &format!("{}.xml", id))
    })
}

/// Fast direct path resolution for MUKTABODHA.
/// Supports: file stem (id) and tries both .xml and .txt under DAIZO_DIR/MUKTABODHA.
pub fn resolve_muktabodha_path_direct(id: &str) -> Option<PathBuf> {
    if id.contains('/') || id.contains('\\') {
        return None;
    }
    let root = muktabodha_root();

    // If the user passed a filename, try it directly.
    let direct = root.join(id);
    if direct.exists() {
        return Some(direct);
    }

    // Otherwise try common extensions.
    for ext in ["xml", "txt"].iter() {
        let p = root.join(format!("{}.{}", id, ext));
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Resolve a MUKTABODHA path by id (file stem) using fast direct resolution first, then index fallbacks.
pub fn resolve_muktabodha_by_id(index: &[IndexEntry], id: &str) -> Option<PathBuf> {
    if let Some(path) = resolve_muktabodha_path_direct(id) {
        return Some(path);
    }
    for e in index.iter() {
        if Path::new(&e.path)
            .file_stem()
            .map(|s| s == id)
            .unwrap_or(false)
        {
            return Some(PathBuf::from(&e.path));
        }
    }

    // Exact filename fallback.
    if let Some(p) = find_exact_file_by_name(&muktabodha_root(), &format!("{}.xml", id)) {
        return Some(p);
    }
    if let Some(p) = find_exact_file_by_name(&muktabodha_root(), &format!("{}.txt", id)) {
        return Some(p);
    }

    // Last resort: scan the directory for a matching stem across xml/txt.
    let id_lower = id.to_lowercase();
    let result: Mutex<Option<PathBuf>> = Mutex::new(None);
    WalkBuilder::new(&muktabodha_root())
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .build_parallel()
        .run(|| {
            let id_lower = id_lower.clone();
            let result = &result;
            Box::new(move |entry| {
                if result.lock().unwrap().is_some() {
                    return ignore::WalkState::Quit;
                }
                if let Ok(e) = entry {
                    if e.file_type().is_some_and(|ft| ft.is_file()) {
                        let p = e.path();
                        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                        if ext != "xml" && ext != "txt" {
                            return ignore::WalkState::Continue;
                        }
                        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                            if stem.to_lowercase() == id_lower {
                                *result.lock().unwrap() = Some(p.to_path_buf());
                                return ignore::WalkState::Quit;
                            }
                        }
                    }
                }
                ignore::WalkState::Continue
            })
        });
    result.into_inner().unwrap()
}

/// Fast direct path resolution for local RESEARCH collections (`$BUDDHA_DIR/RESEARCH`).
/// Accepts optional `RS:` prefix and relative path with or without `.txt` / `.md` / `.xml`.
pub fn resolve_research_path_direct(id: &str) -> Option<PathBuf> {
    let trimmed = id.trim();
    let rel = if trimmed.len() >= 3 && trimmed[..3].eq_ignore_ascii_case("RS:") {
        &trimmed[3..]
    } else {
        trimmed
    };
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() || rel.contains('\\') {
        return None;
    }
    let rel_path = Path::new(rel);
    if rel_path.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return None;
    }
    let root = research_root();
    let direct = root.join(rel_path);
    if direct.is_file() {
        return Some(direct);
    }
    for ext in ["txt", "md", "xml"] {
        let p = root.join(format!("{rel}.{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Resolve a RESEARCH document path by `RS:...` ID or file stem using direct resolution then index fallback.
pub fn resolve_research_by_id(index: &[IndexEntry], id: &str) -> Option<PathBuf> {
    if let Some(path) = resolve_research_path_direct(id) {
        return Some(path);
    }
    let trimmed = id.trim();
    let normalized = if trimmed.len() >= 3 && trimmed[..3].eq_ignore_ascii_case("RS:") {
        trimmed.to_string()
    } else {
        format!("RS:{trimmed}")
    };
    let norm_lower = normalized.to_ascii_lowercase();
    let raw_lower = trimmed.to_ascii_lowercase();
    for e in index {
        if e.id == normalized || e.id.eq_ignore_ascii_case(&norm_lower) {
            let p = PathBuf::from(&e.path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for e in index {
        if Path::new(&e.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case(&raw_lower))
        {
            let p = PathBuf::from(&e.path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn resolve_shinzen_path_direct(id: &str) -> Option<PathBuf> {
    let re = Regex::new(r"^SZ(\d+)p(\d+)$").ok()?;
    let caps = re.captures(id)?;
    let volume = caps.get(1)?.as_str();
    let page_raw = caps.get(2)?.as_str();
    let page_num = page_raw.parse::<usize>().ok()?;
    let filename = format!("volume_{}_page_{:03}.xml", volume, page_num);
    let path = shinzen_kunten_tei_root().join(filename);
    path.exists().then_some(path)
}

pub fn resolve_shinzen_by_id(index: &[IndexEntry], id: &str) -> Option<PathBuf> {
    if let Some(path) = resolve_shinzen_path_direct(id) {
        return Some(path);
    }
    index
        .iter()
        .find(|e| e.id == id)
        .map(|e| PathBuf::from(&e.path))
        .filter(|p| p.exists())
}

/// Candidate roots for local kukai-tei page-image archives (`真言宗全書` / `続真言宗全書_images`).
pub fn kukai_tei_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(custom) = std::env::var("BUDDHA_KUKAI_TEI_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            roots.push(PathBuf::from(trimmed));
        }
    }
    roots.push(buddha_home().join("kukai-tei"));
    roots.push(PathBuf::from("/Volumes/tank/kukai-tei"));
    roots.push(PathBuf::from("/Volumes/commons/kukai-tei"));
    roots
}

fn parse_vol_page_from_graphic_url(raw_url: &str) -> Option<(usize, usize)> {
    static RE_JP: OnceLock<Regex> = OnceLock::new();
    static RE_EN: OnceLock<Regex> = OnceLock::new();
    let re_jp = RE_JP.get_or_init(|| Regex::new(r"第(\d+)巻[^/]*[/\-](?:page_)?(\d+)").unwrap());
    if let Some(c) = re_jp.captures(raw_url) {
        if let (Ok(v), Ok(p)) = (c[1].parse::<usize>(), c[2].parse::<usize>()) {
            return Some((v, p));
        }
    }
    let re_en =
        RE_EN.get_or_init(|| Regex::new(r"(?i)vol(?:ume)?[_-]?(\d+)[/\-](?:page_)?(\d+)").unwrap());
    if let Some(c) = re_en.captures(raw_url) {
        if let (Ok(v), Ok(p)) = (c[1].parse::<usize>(), c[2].parse::<usize>()) {
            return Some((v, p));
        }
    }
    None
}

/// Resolve a SHINZEN or SHOKU_SHINZEN print page image against candidate `kukai-tei` roots.
/// Returns `(resolved_or_original_path, exists_on_disk)`.
pub fn resolve_shinzen_page_image_at(
    roots: &[PathBuf],
    raw_url: Option<&str>,
    volume: Option<&str>,
    page: Option<&str>,
    is_shoku: bool,
) -> (Option<String>, bool) {
    if let Some(raw) = raw_url.map(str::trim).filter(|s| !s.is_empty()) {
        if Path::new(raw).is_file() {
            return (Some(raw.to_string()), true);
        }
        if let Some((_, suffix)) = raw.split_once("/kukai-tei/") {
            for root in roots {
                let candidate = root.join(suffix);
                if candidate.is_file() {
                    return (Some(candidate.to_string_lossy().into_owned()), true);
                }
            }
        }
    }

    let parsed_vp = match (
        volume.and_then(|v| v.trim().parse::<usize>().ok()),
        page.and_then(|p| p.trim().parse::<usize>().ok()),
    ) {
        (Some(v), Some(p)) => Some((v, p)),
        _ => raw_url.and_then(parse_vol_page_from_graphic_url),
    };

    if let Some((vol_num, page_num)) = parsed_vp {
        for root in roots {
            let mut candidates = Vec::new();
            if is_shoku {
                let img_dir = root.join("続真言宗全書_images");
                candidates.push(img_dir.join(format!("第{:02}巻-{:03}.jpg", vol_num, page_num)));
                candidates.push(img_dir.join(format!("第{:02}巻-{:04}.jpg", vol_num, page_num)));
                if vol_num == 42 {
                    candidates.push(img_dir.join(format!("第42巻（解題）-{:03}.jpg", page_num)));
                    candidates.push(img_dir.join(format!("第42巻（解題）-{:04}.jpg", page_num)));
                }
                candidates.push(
                    root.join("続真言宗全書")
                        .join(format!("第{:02}巻", vol_num))
                        .join(format!("page_{:03}.png", page_num)),
                );
                candidates.push(
                    root.join("続真言宗全書")
                        .join(format!("第{:02}巻", vol_num))
                        .join(format!("page_{:03}.jpg", page_num)),
                );
            } else {
                let sz_dir = root.join("真言宗全書");
                candidates.push(
                    sz_dir
                        .join(format!("第{:02}巻", vol_num))
                        .join(format!("page_{:03}.png", page_num)),
                );
                candidates.push(
                    sz_dir
                        .join(format!("第{:02}巻", vol_num))
                        .join(format!("page_{:04}.png", page_num)),
                );
                candidates.push(
                    sz_dir
                        .join(format!("第{:02}巻", vol_num))
                        .join(format!("page_{:03}.jpg", page_num)),
                );
                if vol_num == 42 {
                    candidates.push(
                        sz_dir
                            .join("解題")
                            .join(format!("page_{:03}.png", page_num)),
                    );
                }
            }
            for cand in candidates {
                if cand.is_file() {
                    return (Some(cand.to_string_lossy().into_owned()), true);
                }
            }
        }
    }

    (
        raw_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        false,
    )
}

/// Resolve a SHINZEN or SHOKU_SHINZEN print page image against standard `kukai-tei` roots.
pub fn resolve_shinzen_page_image(
    raw_url: Option<&str>,
    volume: Option<&str>,
    page: Option<&str>,
    is_shoku: bool,
) -> (Option<String>, bool) {
    let roots = kukai_tei_roots();
    resolve_shinzen_page_image_at(&roots, raw_url, volume, page, is_shoku)
}

/// 続真言宗全書: ページID(e.g. SKZ09p0243)から直接パス解決。
pub fn resolve_shoku_shinzen_path_direct(id: &str) -> Option<PathBuf> {
    let re = Regex::new(r"^SKZ(\d+)p(\d+)$").ok()?;
    let caps = re.captures(id)?;
    let volume = caps.get(1)?.as_str();
    let page_num = caps.get(2)?.as_str().parse::<usize>().ok()?;
    let filename = format!("volume_{}_page_{:03}.xml", volume, page_num);
    let path = shoku_shinzen_kunten_tei_root().join(filename);
    path.exists().then_some(path)
}

pub fn resolve_shoku_shinzen_by_id(index: &[IndexEntry], id: &str) -> Option<PathBuf> {
    if let Some(path) = resolve_shoku_shinzen_path_direct(id) {
        return Some(path);
    }
    index
        .iter()
        .find(|e| e.id == id)
        .map(|e| PathBuf::from(&e.path))
        .filter(|p| p.exists())
}

/// Resolve a GRETIL TEI path by id (file stem) using fast direct resolution first, then index fallbacks.
pub fn resolve_gretil_by_id(index: &[IndexEntry], id: &str) -> Option<PathBuf> {
    // Try fast direct resolution first (no index needed)
    if let Some(path) = resolve_gretil_path_direct(id) {
        return Some(path);
    }

    // exact stem match via index first
    for e in index.iter() {
        if Path::new(&e.path)
            .file_stem()
            .map(|s| s == id)
            .unwrap_or(false)
        {
            return Some(PathBuf::from(&e.path));
        }
    }
    // contains match via index
    for e in index.iter() {
        if Path::new(&e.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_lowercase().contains(&id.to_lowercase()))
            .unwrap_or(false)
        {
            return Some(PathBuf::from(&e.path));
        }
    }
    // direct directory scan
    if let Some(p) = find_in_dir(&gretil_root(), id) {
        return Some(p);
    }
    // strict filename fallback
    find_exact_file_by_name(&gretil_root(), &format!("{}.xml", id))
}

#[cfg(test)]
mod tests {
    #[test]
    fn cbeta_ids_resolve_in_every_common_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in [
            "T/T01/T01n0001.xml",
            "T/T08/T08n0235.xml",
            "T/T08/T08n0236a.xml",
            "T/T08/T08n0236b.xml",
            "T/T19/T19n0924A.xml",
            "T/T19/T19n0924B.xml",
            "T/T39/T39n1789.xml",
            "J/J19/J19nB044.xml",
            "GA/GA021/GA021n0019.xml",
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "<TEI/>").unwrap();
        }
        let stem = |id: &str| {
            resolve_cbeta_path_direct_at(root, id)
                .map(|p| p.file_stem().unwrap().to_string_lossy().to_string())
        };
        for id in ["T235", "T0235", "T8n235", "T08n0235", "t0235"] {
            assert_eq!(stem(id).as_deref(), Some("T08n0235"), "{id}");
        }
        assert_eq!(stem("T1").as_deref(), Some("T01n0001"));
        assert_eq!(stem("T0924A").as_deref(), Some("T19n0924A"));
        assert_eq!(stem("T924B").as_deref(), Some("T19n0924B"));
        assert_eq!(stem("T0924").as_deref(), Some("T19n0924A"));
        assert_eq!(stem("T0236").as_deref(), Some("T08n0236a"));
        assert_eq!(stem("J19nB044").as_deref(), Some("J19nB044"));
        assert_eq!(stem("GA21n19").as_deref(), Some("GA021n0019"));
        assert_eq!(stem("T9n235"), None);
        assert!(cbeta_missing_hint("T2425").unwrap().contains("sat-fetch"));
        assert!(cbeta_missing_hint("T0235").is_none());
    }

    use super::*;
    use crate::IndexEntry;
    use std::collections::BTreeMap;
    use std::fs;

    #[test]
    fn find_exact_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("fileA.xml");
        fs::write(&p, "<xml/>").unwrap();
        let f = find_exact_file_by_name(dir.path(), "fileA.xml");
        assert_eq!(f.unwrap().file_name().unwrap(), "fileA.xml");
    }

    #[test]
    fn resolve_cbeta_path_direct_returns_path_for_valid_id() {
        // This test only runs if CBETA data exists
        let root = cbeta_root();
        if !root.exists() {
            return; // Skip if data not available
        }
        // Test with known CBETA ID format
        let result = resolve_cbeta_path_direct("T0001");
        if let Some(path) = result {
            assert!(path.exists());
            assert!(path.to_string_lossy().contains("T01n0001.xml"));
        }
    }

    #[test]
    fn resolve_cbeta_path_direct_returns_none_for_invalid_id() {
        // Invalid ID format should return None quickly
        let result = resolve_cbeta_path_direct("invalid_id_format");
        assert!(result.is_none());
    }

    #[test]
    fn resolve_tipitaka_path_direct_with_nikaya_code() {
        // This test only runs if Tipitaka data exists
        let root = tipitaka_root();
        if !root.exists() {
            return; // Skip if data not available
        }
        // Test DN (Dīghanikāya)
        let result = resolve_tipitaka_path_direct("DN1");
        if let Some(path) = result {
            assert!(path.exists());
            assert!(path.to_string_lossy().contains("s01"));
            assert!(path.to_string_lossy().contains(".mul."));
        }
        // Test MN (Majjhimanikāya)
        let result_mn = resolve_tipitaka_path_direct("MN1");
        if let Some(path) = result_mn {
            assert!(path.exists());
            assert!(path.to_string_lossy().contains("s02"));
        }
    }

    #[test]
    fn resolve_tipitaka_path_direct_with_file_stem() {
        let root = tipitaka_root();
        if !root.exists() {
            return;
        }
        // Test direct file stem
        let result = resolve_tipitaka_path_direct("s0101m.mul");
        if let Some(path) = result {
            assert!(path.exists());
            assert!(path.to_string_lossy().ends_with("s0101m.mul.xml"));
        }
    }

    #[test]
    fn resolve_tipitaka_path_direct_returns_none_for_invalid_id() {
        let result = resolve_tipitaka_path_direct("INVALID123");
        assert!(result.is_none());
    }

    #[test]
    fn resolve_gretil_path_direct_with_file_stem() {
        let root = gretil_root();
        if !root.exists() {
            return;
        }
        // Test with full file stem
        let result = resolve_gretil_path_direct("sa_saddharmapuNDarIka");
        if let Some(path) = result {
            assert!(path.exists());
            assert!(path.to_string_lossy().contains("saddharmapuNDarIka"));
        }
        // Test without sa_ prefix
        let result_short = resolve_gretil_path_direct("saddharmapuNDarIka");
        if let Some(path) = result_short {
            assert!(path.exists());
            assert!(path.to_string_lossy().contains("saddharmapuNDarIka"));
        }
    }

    #[test]
    fn resolve_gretil_path_direct_returns_none_for_invalid_id() {
        let result = resolve_gretil_path_direct("nonexistent_text_12345");
        assert!(result.is_none());
    }

    #[test]
    fn resolve_tipitaka_by_id_prefers_exact_then_seq() {
        let dir = tempfile::tempdir().unwrap();
        let a0 = dir.path().join("base0.xml");
        let a1 = dir.path().join("base1.xml");
        fs::write(&a0, "<xml/>").unwrap();
        fs::write(&a1, "<xml/>").unwrap();
        let idx = vec![
            IndexEntry {
                id: "x".into(),
                title: "t".into(),
                path: a1.to_string_lossy().into_owned(),
                meta: Some(BTreeMap::new()),
            },
            IndexEntry {
                id: "x".into(),
                title: "t".into(),
                path: a0.to_string_lossy().into_owned(),
                meta: Some(BTreeMap::new()),
            },
        ];
        let p = resolve_tipitaka_by_id(&idx, "base").unwrap();
        assert_eq!(p.file_name().unwrap(), "base0.xml");
    }

    #[test]
    fn resolves_shinzen_and_shoku_shinzen_page_images_across_moved_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let sz = root.join("真言宗全書/第15巻/page_094.png");
        let skz = root.join("続真言宗全書_images/第18巻-208.jpg");
        let skz42 = root.join("続真言宗全書_images/第42巻（解題）-005.jpg");
        fs::create_dir_all(sz.parent().unwrap()).unwrap();
        fs::create_dir_all(skz.parent().unwrap()).unwrap();
        fs::write(&sz, b"png").unwrap();
        fs::write(&skz, b"jpg").unwrap();
        fs::write(&skz42, b"jpg").unwrap();

        let (p1, ok1) = resolve_shinzen_page_image_at(
            std::slice::from_ref(&root),
            Some("/Volumes/commons/kukai-tei/真言宗全書/第15巻/page_094.png"),
            Some("15"),
            Some("94"),
            false,
        );
        assert!(ok1);
        assert_eq!(p1.as_deref(), Some(sz.to_string_lossy().as_ref()));

        let (p2, ok2) = resolve_shinzen_page_image_at(
            std::slice::from_ref(&root),
            Some("/home/shinryo/skz_img/vol18/page_208.png"),
            Some("18"),
            Some("208"),
            true,
        );
        assert!(ok2);
        assert_eq!(p2.as_deref(), Some(skz.to_string_lossy().as_ref()));

        let (p3, ok3) = resolve_shinzen_page_image_at(
            std::slice::from_ref(&root),
            None,
            Some("42"),
            Some("005"),
            true,
        );
        assert!(ok3);
        assert_eq!(p3.as_deref(), Some(skz42.to_string_lossy().as_ref()));
    }
}
