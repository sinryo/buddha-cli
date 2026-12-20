//! SATi — 大正新脩大蔵経図像部 (Taishō Shinshū Daizōkyō Zuzōbu, vols. 1–12 + 16 besshi plates)
//! Searches and fetches CC BY-SA 4.0 IIIF Presentation v2 manifests & JPEG page scans from
//! `https://dzkimgs.l.u-tokyo.ac.jp/SATi/images.php` / `https://dzkimgs.l.u-tokyo.ac.jp/iiif/zuzoubu/`.

use buddha_core::path_resolver::cache_dir;
use buddha_core::text_utils::{fold_cjk_variants, normalized};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

pub const SATI_VOLUMES: &[(&str, &str)] = &[
    ("01", "大正新脩大藏經図像部第1巻"),
    ("02", "大正新脩大藏經図像部第2巻"),
    ("03", "大正新脩大藏經図像部第3巻"),
    ("04", "大正新脩大藏經図像部第4巻"),
    ("05", "大正新脩大藏經図像部第5巻"),
    ("06", "大正新脩大藏經図像部第6巻"),
    ("07", "大正新脩大藏經図像部第7巻"),
    ("08", "大正新脩大藏經図像部第8巻"),
    ("09", "大正新脩大藏經図像部第9巻"),
    ("10", "大正新脩大藏經図像部第10巻"),
    ("11", "大正新脩大藏經図像部第11巻"),
    ("12", "大正新脩大藏經図像部第12巻"),
    ("01b", "別紙 金剛界九會大曼荼羅（一印會）"),
    ("01b01", "別紙 大悲胎蔵大曼荼羅（長谷寺版）"),
    ("01b02", "別紙 大悲胎蔵大曼荼羅（石山寺版）"),
    ("01b03", "別紙 大悲胎蔵大曼荼羅（石山寺本）"),
    ("01b04", "別紙 大悲胎蔵大曼荼羅（高野山勸學院版）"),
    ("01b05", "別紙 大悲胎蔵三昧耶略曼荼羅（其表）"),
    ("01b06", "別紙 六"),
    ("01b09", "別紙 疏曼荼羅"),
    ("01b10", "別紙 胎蔵界曼荼羅"),
    ("01b11", "別紙 金剛界九會大曼荼羅（長谷寺版）"),
    ("01b12", "別紙 金剛界九會大曼荼羅（石山寺版）"),
    ("01b13", "別紙 金剛界八十一尊大曼荼羅（石山寺本）"),
    ("01b14", "別紙 金剛界九會大曼荼羅（高野山勸學院版）"),
    ("07b", "別紙 火羅圖"),
    ("12b01", "別紙 金剛界曼荼羅（子島寺蔵本）"),
    ("12b02", "別紙 胎蔵界曼荼羅（子島寺蔵本）"),
];

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SatiCanvasEntry {
    pub id: String,
    pub vol: String,
    pub canvas_index: usize,
    pub page_token: String,
    pub work_title: String,
    pub raw_label: String,
    pub viewer_url: String,
    pub service_url: String,
    pub full_image_url: String,
    pub width: u64,
    pub height: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SatiVolumeIndex {
    version: u32,
    vol: String,
    vol_title: String,
    manifest_url: String,
    license: String,
    canvases: Vec<SatiCanvasEntry>,
}

const SATI_CACHE_VERSION: u32 = 1;

fn sati_http_client() -> &'static reqwest::blocking::Client {
    static CLI: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLI.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(25))
            .user_agent(concat!("buddha-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap()
    })
}

fn sati_cache_dir() -> PathBuf {
    cache_dir().join("sati")
}

pub fn normalize_sati_vol(raw: &str) -> Option<String> {
    let t = raw
        .trim()
        .trim_start_matches(|c: char| matches!(c, 'v' | 'V'))
        .trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    // Accept Taishō 86..=97 alias -> 01..=12
    if let Ok(n) = lower.trim_start_matches('t').parse::<u8>() {
        if (1..=12).contains(&n) {
            return Some(format!("{:02}", n));
        }
        if (86..=97).contains(&n) {
            return Some(format!("{:02}", n - 85));
        }
    }
    for &(code, _) in SATI_VOLUMES {
        if code.eq_ignore_ascii_case(&lower) {
            return Some(code.to_string());
        }
    }
    None
}

pub fn parse_sati_id(raw: &str) -> Option<(String, String)> {
    let t = raw.trim();
    let body = if t.len() > 5 && t[..5].eq_ignore_ascii_case("SATI:") {
        &t[5..]
    } else if t.len() > 2 && t[..2].eq_ignore_ascii_case("TZ") {
        &t[2..]
    } else {
        return None;
    };
    if let Some((v, p)) = body.split_once('/') {
        let vol = normalize_sati_vol(v)?;
        let page = p.trim().trim_start_matches(['p', 'P']).trim();
        if !page.is_empty() {
            return Some((vol, page.to_string()));
        }
    }
    // Split at 'p' or 'P' (note: volume may contain 'b' like `01b01`, never `p`)
    if let Some(pos) = body.find(['p', 'P']) {
        let vol = normalize_sati_vol(&body[..pos])?;
        let page = body[pos + 1..].trim();
        if !page.is_empty() {
            return Some((vol, page.to_string()));
        }
    }
    None
}

fn parse_canvas_label(raw_label: &str, canvas_id: &str, idx_1based: usize) -> (String, String) {
    let clean = raw_label.replace('\u{00a0}', " ").trim().to_string();
    let tail_token = canvas_id
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim_start_matches('p')
        .to_string();
    if let Some((left, right)) = clean.split_once(':') {
        let p_tok = left.trim().trim_start_matches("p.").trim();
        let page_token = if !tail_token.is_empty() {
            tail_token
        } else if !p_tok.is_empty() {
            if p_tok.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(n) = p_tok.parse::<usize>() {
                    format!("{:04}", n)
                } else {
                    p_tok.to_string()
                }
            } else {
                p_tok.to_string()
            }
        } else {
            format!("{:04}", idx_1based)
        };
        (page_token, right.trim().to_string())
    } else {
        let p_tok = clean.trim_start_matches("p.").trim();
        let looks_like_bare_page = !p_tok.is_empty()
            && p_tok
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == '_');
        let page_token = if !tail_token.is_empty() {
            tail_token
        } else if looks_like_bare_page {
            p_tok.to_string()
        } else {
            format!("{:04}", idx_1based)
        };
        let work_title = if looks_like_bare_page {
            String::new()
        } else {
            clean
        };
        (page_token, work_title)
    }
}

fn manifest_url_for(vol: &str) -> String {
    format!(
        "https://dzkimgs.l.u-tokyo.ac.jp/iiif/zuzoubu/{}/manifestm3.json",
        vol
    )
}

fn load_or_fetch_volume(vol: &str) -> anyhow::Result<SatiVolumeIndex> {
    let dir = sati_cache_dir();
    let _ = fs::create_dir_all(&dir);
    let parsed_cache = dir.join(format!("index_{}.json", vol));
    if let Ok(bytes) = fs::read(&parsed_cache) {
        if let Ok(idx) = serde_json::from_slice::<SatiVolumeIndex>(&bytes) {
            if idx.version == SATI_CACHE_VERSION && !idx.canvases.is_empty() {
                return Ok(idx);
            }
        }
    }

    let url = manifest_url_for(vol);
    let raw_json: serde_json::Value = crate::cmd::common::send_with_retry(
        || sati_http_client().get(&url),
        |resp| {
            let txt = resp.text().ok()?;
            serde_json::from_str::<serde_json::Value>(&txt).ok()
        },
        4,
        600,
        |status| status.as_u16() == 429 || status.is_server_error(),
    )
    .ok_or_else(|| {
        anyhow::anyhow!(
            "network error: failed to fetch SATi IIIF manifest {} from dzkimgs.l.u-tokyo.ac.jp",
            url
        )
    })?;

    let default_title = SATI_VOLUMES
        .iter()
        .find(|(code, _)| *code == vol)
        .map(|(_, title)| *title)
        .unwrap_or("大正新脩大藏經図像部");
    let vol_title = raw_json
        .get("label")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_title)
        .to_string();
    let license = raw_json
        .get("license")
        .and_then(|v| v.as_str())
        .unwrap_or("http://creativecommons.org/licenses/by-sa/4.0/")
        .to_string();

    let raw_canvases = raw_json
        .pointer("/sequences/0/canvases")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("invalid SATi manifest structure for vol {}", vol))?;

    let mut canvases = Vec::with_capacity(raw_canvases.len());
    let mut last_work = String::new();
    for (i, c) in raw_canvases.iter().enumerate() {
        let canvas_id = c.get("@id").and_then(|v| v.as_str()).unwrap_or("");
        let raw_label = c.get("label").and_then(|v| v.as_str()).unwrap_or("");
        let (page_token, mut work_title) = parse_canvas_label(raw_label, canvas_id, i + 1);
        if work_title.is_empty() && !last_work.is_empty() {
            work_title = last_work.clone();
        } else if !work_title.is_empty() {
            last_work = work_title.clone();
        }
        let res = c.pointer("/images/0/resource");
        let full_image_url = res
            .and_then(|r| r.get("@id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let service_url = res
            .and_then(|r| r.pointer("/service/@id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let width = c.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
        let height = c.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
        let viewer_url = format!(
            "https://dzkimgs.l.u-tokyo.ac.jp/SATi/images.php?vol={}&page={}",
            vol, page_token
        );
        let id = format!("TZ{}p{}", vol, page_token);
        canvases.push(SatiCanvasEntry {
            id,
            vol: vol.to_string(),
            canvas_index: i + 1,
            page_token,
            work_title,
            raw_label: raw_label.to_string(),
            viewer_url,
            service_url,
            full_image_url,
            width,
            height,
        });
    }

    let index = SatiVolumeIndex {
        version: SATI_CACHE_VERSION,
        vol: vol.to_string(),
        vol_title,
        manifest_url: url,
        license,
        canvases,
    };
    if let Ok(serialized) = serde_json::to_vec(&index) {
        let _ = fs::write(&parsed_cache, serialized);
    }
    Ok(index)
}

fn norm_cjk(s: &str) -> String {
    normalized(&fold_cjk_variants(s))
}

#[derive(Serialize, Debug, Clone)]
pub struct SatiSectionSpan {
    pub vol: String,
    pub vol_title: String,
    pub work_title: String,
    pub start_id: String,
    pub end_id: String,
    pub start_page: String,
    pub end_page: String,
    pub page_count: usize,
    pub viewer_url: String,
}

fn group_volume_sections(v: &SatiVolumeIndex) -> Vec<SatiSectionSpan> {
    let mut spans: Vec<SatiSectionSpan> = Vec::new();
    for c in &v.canvases {
        let title = if c.work_title.is_empty() {
            c.raw_label.as_str()
        } else {
            c.work_title.as_str()
        };
        if let Some(last) = spans.last_mut() {
            if last.work_title == title {
                last.end_id = c.id.clone();
                last.end_page = c.page_token.clone();
                last.page_count += 1;
                continue;
            }
        }
        spans.push(SatiSectionSpan {
            vol: v.vol.clone(),
            vol_title: v.vol_title.clone(),
            work_title: title.to_string(),
            start_id: c.id.clone(),
            end_id: c.id.clone(),
            start_page: c.page_token.clone(),
            end_page: c.page_token.clone(),
            page_count: 1,
            viewer_url: c.viewer_url.clone(),
        });
    }
    spans
}

pub fn sati_search(
    query: Option<&str>,
    vol: Option<&str>,
    toc: bool,
    pages: bool,
    limit: usize,
    json: bool,
) -> anyhow::Result<()> {
    let target_vols: Vec<String> = if let Some(v) = vol {
        let mut out = Vec::new();
        for part in v.split(',') {
            let norm = normalize_sati_vol(part).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid argument: unknown SATi volume {:?} (expected 01..12, T86..T97, or besshi like 01b01)",
                    part
                )
            })?;
            if !out.contains(&norm) {
                out.push(norm);
            }
        }
        out
    } else if toc {
        // Default --toc without --vol lists main volumes 01..12
        SATI_VOLUMES
            .iter()
            .take(12)
            .map(|(code, _)| (*code).to_string())
            .collect()
    } else {
        SATI_VOLUMES
            .iter()
            .map(|(code, _)| (*code).to_string())
            .collect()
    };

    let q_raw = query.unwrap_or("").trim();
    if !toc && q_raw.is_empty() {
        anyhow::bail!("invalid argument: sati-search requires --query <TERM> or --toc");
    }
    let q_norm = norm_cjk(q_raw);

    // Fetch/load up to 4 volumes concurrently via std::thread::scope to stay polite to SATi server.
    let mut indices = Vec::with_capacity(target_vols.len());
    for chunk in target_vols.chunks(4) {
        let batch: Vec<anyhow::Result<SatiVolumeIndex>> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|v| s.spawn(move || load_or_fetch_volume(v)))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for res in batch {
            indices.push(res?);
        }
    }

    if pages && !toc {
        let mut matched_pages = Vec::new();
        for idx in &indices {
            let vol_norm = norm_cjk(&idx.vol_title);
            for c in &idx.canvases {
                let hay = format!(
                    "{} {} {}",
                    vol_norm,
                    norm_cjk(&c.work_title),
                    norm_cjk(&c.raw_label)
                );
                if hay.contains(&q_norm) {
                    matched_pages.push(c.clone());
                }
            }
        }
        let total = matched_pages.len();
        matched_pages.truncate(limit);
        if json {
            let meta = serde_json::json!({
                "query": q_raw,
                "mode": "pages",
                "totalMatched": total,
                "displayedCount": matched_pages.len(),
                "results": matched_pages,
            });
            let text = format!("{} SATi matching pages", total);
            let env = serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "result": {"content": [{"type": "text", "text": text}], "_meta": meta}
            });
            println!("{}", serde_json::to_string(&env)?);
        } else {
            println!("# SATi (大正新脩大蔵経図像部): {} matching pages", total);
            for c in &matched_pages {
                println!(
                    "{}  [vol {}] {}  ({})",
                    c.id, c.vol, c.raw_label, c.viewer_url
                );
                println!("  fetch: buddha sati-fetch --id {} --download --text", c.id);
            }
        }
        return Ok(());
    }

    let mut matched_spans = Vec::new();
    for idx in &indices {
        let vol_norm = norm_cjk(&idx.vol_title);
        for span in group_volume_sections(idx) {
            if toc {
                if q_norm.is_empty()
                    || norm_cjk(&span.work_title).contains(&q_norm)
                    || vol_norm.contains(&q_norm)
                {
                    matched_spans.push(span);
                }
            } else {
                let hay = format!("{} {}", vol_norm, norm_cjk(&span.work_title));
                if hay.contains(&q_norm) {
                    matched_spans.push(span);
                }
            }
        }
    }

    let total = matched_spans.len();
    matched_spans.truncate(limit);
    if json {
        let next_actions: Vec<serde_json::Value> = matched_spans
            .iter()
            .take(5)
            .map(|s| {
                serde_json::json!({
                    "tool": "sati_fetch",
                    "args": {"id": s.start_id, "download": true}
                })
            })
            .collect();
        let meta = serde_json::json!({
            "query": q_raw,
            "toc": toc,
            "mode": "sections",
            "totalMatched": total,
            "displayedCount": matched_spans.len(),
            "results": matched_spans,
            "nextActions": next_actions,
            "note": "SATi indexes section/iconography titles in IIIF manifests; fetch目次 (table of contents) pages with --download to inspect detailed internal headings visually."
        });
        let text = format!("{} SATi matching sections", total);
        let env = serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "result": {"content": [{"type": "text", "text": text}], "_meta": meta}
        });
        println!("{}", serde_json::to_string(&env)?);
    } else {
        println!(
            "# SATi (大正新脩大蔵経図像部): {} matching sections{}",
            total,
            if total > matched_spans.len() {
                format!(" (showing {})", matched_spans.len())
            } else {
                String::new()
            }
        );
        for s in &matched_spans {
            let range_str = if s.start_id == s.end_id {
                s.start_id.clone()
            } else {
                format!("{}..{}", s.start_id, s.end_id)
            };
            println!(
                "{}  {}『{}』 ({} pages)",
                range_str, s.vol_title, s.work_title, s.page_count
            );
            println!(
                "  fetch: buddha sati-fetch --id {} --download --text",
                s.start_id
            );
        }
        if total == 0 {
            println!(
                "# Tip: SATi manifests label major works/plates (e.g. 覺禪鈔, 阿娑縛抄, 別尊雜記, 図像抄, 法華法本尊). Use `buddha sati-search --vol 05 --toc --text` and fetch `目次` pages with `--download` to inspect detailed sub-headings."
            );
        }
    }
    Ok(())
}

fn match_canvas_by_page<'a>(
    v: &'a SatiVolumeIndex,
    page_query: &str,
) -> Option<(usize, &'a SatiCanvasEntry)> {
    let pq = page_query.trim().trim_start_matches(['p', 'P', '.']);
    // 1. Exact page_token match (e.g. "0834" or "0859-0860")
    if let Some((i, c)) = v
        .canvases
        .iter()
        .enumerate()
        .find(|(_, c)| c.page_token.eq_ignore_ascii_case(pq))
    {
        return Some((i, c));
    }
    // 2. Numeric match against single page or multi-page spread `0859-0860`
    if let Ok(target_num) = pq.parse::<usize>() {
        let padded = format!("{:04}", target_num);
        if let Some((i, c)) = v
            .canvases
            .iter()
            .enumerate()
            .find(|(_, c)| c.page_token == padded)
        {
            return Some((i, c));
        }
        for (i, c) in v.canvases.iter().enumerate() {
            let parts: Vec<usize> = c
                .page_token
                .split('-')
                .filter_map(|s| s.parse::<usize>().ok())
                .collect();
            if parts.len() == 2 && target_num >= parts[0] && target_num <= parts[1] {
                return Some((i, c));
            }
            if parts.len() == 1 && parts[0] == target_num {
                return Some((i, c));
            }
        }
        // Fallback: 1-based canvas index
        if target_num >= 1 && target_num <= v.canvases.len() {
            return Some((target_num - 1, &v.canvases[target_num - 1]));
        }
    }
    None
}

fn iiif_sized_url(canvas: &SatiCanvasEntry, width: usize) -> String {
    if !canvas.service_url.is_empty() {
        let size_seg = if width == 0 {
            "full".to_string()
        } else {
            format!("{},", width)
        };
        format!("{}/full/{}/0/default.jpg", canvas.service_url, size_seg)
    } else {
        canvas.full_image_url.clone()
    }
}

pub fn sati_fetch(
    id: Option<&str>,
    vol: Option<&str>,
    page: Option<&str>,
    download: bool,
    width: usize,
    json: bool,
) -> anyhow::Result<()> {
    let (vol_norm, page_tok) = if let Some(raw_id) = id {
        parse_sati_id(raw_id).ok_or_else(|| {
            anyhow::anyhow!(
                "invalid argument: unrecognized SATi ID {:?} (expected TZ05p0834 or SATI:05/0834)",
                raw_id
            )
        })?
    } else {
        let v = vol.ok_or_else(|| {
            anyhow::anyhow!("invalid argument: sati-fetch requires --id <TZ05p0834> or --vol <VOL> --page <PAGE>")
        })?;
        let p = page.ok_or_else(|| {
            anyhow::anyhow!("invalid argument: sati-fetch with --vol also requires --page <PAGE>")
        })?;
        let vn = normalize_sati_vol(v)
            .ok_or_else(|| anyhow::anyhow!("invalid argument: unknown SATi volume {:?}", v))?;
        (vn, p.to_string())
    };

    let idx = load_or_fetch_volume(&vol_norm)?;
    let (pos, canvas) = match_canvas_by_page(&idx, &page_tok).ok_or_else(|| {
        anyhow::anyhow!(
            "SATi page not found: vol={} page={} (volume has {} canvases)",
            vol_norm,
            page_tok,
            idx.canvases.len()
        )
    })?;

    let image_url = iiif_sized_url(canvas, width);
    let img_dir = sati_cache_dir().join("images");
    let size_tag = if width == 0 {
        "full".to_string()
    } else {
        format!("w{}", width)
    };
    let local_img_path = img_dir.join(format!("{}_{}.jpg", canvas.id, size_tag));

    if download && !local_img_path.is_file() {
        let _ = fs::create_dir_all(&img_dir);
        let bytes = crate::cmd::common::send_with_retry(
            || sati_http_client().get(&image_url),
            |resp| resp.bytes().ok().map(|b| b.to_vec()),
            4,
            750,
            |status| status.as_u16() == 429 || status.is_server_error(),
        )
        .ok_or_else(|| {
            anyhow::anyhow!(
                "network error: failed to download SATi IIIF image {}",
                image_url
            )
        })?;
        fs::write(&local_img_path, &bytes)?;
    }

    let image_available = local_img_path.is_file();
    let prev_id = pos.checked_sub(1).map(|i| idx.canvases[i].id.clone());
    let next_id = idx.canvases.get(pos + 1).map(|c| c.id.clone());

    if json {
        let meta = serde_json::json!({
            "id": canvas.id,
            "volume": idx.vol,
            "volumeTitle": idx.vol_title,
            "canvasIndex": canvas.canvas_index,
            "totalCanvases": idx.canvases.len(),
            "page": canvas.page_token,
            "workTitle": canvas.work_title,
            "rawLabel": canvas.raw_label,
            "viewerUrl": canvas.viewer_url,
            "iiifImageUrl": image_url,
            "fullImageUrl": canvas.full_image_url,
            "manifestUrl": idx.manifest_url,
            "license": idx.license,
            "width": canvas.width,
            "height": canvas.height,
            "imagePath": image_available.then(|| local_img_path.to_string_lossy().into_owned()),
            "imageAvailable": image_available,
            "prevId": prev_id,
            "nextId": next_id,
        });
        let summary = format!(
            "{}  {} — {} ({})",
            canvas.id, idx.vol_title, canvas.raw_label, canvas.viewer_url
        );
        let env = serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "result": {"content": [{"type": "text", "text": summary}], "_meta": meta}
        });
        println!("{}", serde_json::to_string(&env)?);
    } else {
        println!(
            "# {}  {} — {} (canvas {}/{})",
            canvas.id,
            idx.vol_title,
            canvas.raw_label,
            canvas.canvas_index,
            idx.canvases.len()
        );
        println!("# viewerUrl: {}", canvas.viewer_url);
        println!("# iiifImageUrl: {}", image_url);
        println!("# license: {}", idx.license);
        if image_available {
            println!("# image: {}", local_img_path.display());
        } else {
            println!(
                "# download: buddha sati-fetch --id {} --download --text",
                canvas.id
            );
        }
        if let Some(prev) = &prev_id {
            println!(
                "# prev: buddha sati-fetch --id {}{} --text",
                prev,
                if download { " --download" } else { "" }
            );
        }
        if let Some(next) = &next_id {
            println!(
                "# next: buddha sati-fetch --id {}{} --text",
                next,
                if download { " --download" } else { "" }
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sati_ids_and_taisho_zuzo_volume_aliases() {
        assert_eq!(normalize_sati_vol("5").as_deref(), Some("05"));
        assert_eq!(normalize_sati_vol("T90").as_deref(), Some("05"));
        assert_eq!(normalize_sati_vol("01b01").as_deref(), Some("01b01"));
        assert_eq!(
            parse_sati_id("TZ05p0834"),
            Some(("05".to_string(), "0834".to_string()))
        );
        assert_eq!(
            parse_sati_id("TZ05p0859-0860"),
            Some(("05".to_string(), "0859-0860".to_string()))
        );
        assert_eq!(
            parse_sati_id("TZ01b01p0001"),
            Some(("01b01".to_string(), "0001".to_string()))
        );
        assert_eq!(
            parse_sati_id("SATI:09/128"),
            Some(("09".to_string(), "128".to_string()))
        );
    }
}
