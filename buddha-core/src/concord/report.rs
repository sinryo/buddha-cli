//! 検索の結果を、CLI と MCP が使う形（`GrepResult`）にする。

use super::index::{Index, Kind};
use super::meta::Scope;
use super::passage::{self, Passage};
use super::query::{self, DocHits, Facet, Hit, Mode, Options, Order, Outcome, Query, Shown};
use crate::article::Article;
use crate::{print_corpus, FetchHints, GrepMatch, GrepResult};
use rayon::prelude::*;
use serde::Serialize;

/// 一つのコーパスへの検索の指定。
#[derive(Debug, Clone, Default)]
pub struct Request<'a> {
    pub query: &'a str,
    pub loose: bool,
    /// `relevance`・`canon`・`date`・`matches`。空なら検索語に合わせて選ぶ。
    pub sort: Option<&'a str>,
    pub offset: usize,
    pub max_results: usize,
    pub max_matches: usize,
    pub within: Option<usize>,
    pub scope: &'a [String],
    /// 研究資料の収録集（`OEAW` など）。
    pub collection: Option<&'a str>,
}

/// 件数のほかに、絞り込みや引き直しの手がかりになる情報。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail {
    pub match_mode: Mode,
    pub sort: Order,
    pub total_matches: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub divisions: Vec<Facet>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub eras: Vec<Facet>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ignored_diacritics: bool,
}

#[derive(Debug, Clone)]
pub struct Page {
    pub results: Vec<GrepResult>,
    pub total: usize,
    /// 索引を使わずに引いたときは無い。
    pub detail: Option<Detail>,
}

/// 指定どおりの当たりが無いときに見せる、いちばん近い箇所。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Closest {
    pub match_mode: &'static str,
    pub total_files: usize,
    pub results: Vec<GrepResult>,
    /// `results` と同じ並びの、字句の近さ（1 で同文）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub similarity: Vec<f64>,
    /// 検索語のうち、本文に実在するひと続きの部分と件数。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attested: Vec<Attested>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Attested {
    pub text: String,
    pub count: usize,
}

const DIVISIONS_SHOWN: usize = 8;

pub fn context_for(index: &Index, q: &str) -> usize {
    let latin =
        !crate::operations::is_cjk_source(&index.source) && !q.chars().any(super::fold::is_cjk);
    if latin {
        140
    } else {
        36
    }
}

fn options(r: &Request<'_>, q: &Query, index: &Index) -> Result<Options, String> {
    let order = match r.sort {
        Some(s) => Order::parse(s)
            .ok_or_else(|| format!("Unknown sort: {s}. Valid: relevance, canon, date, matches."))?,
        None => q.natural_order(),
    };
    Ok(Options {
        order,
        offset: r.offset,
        limit: r.max_results,
        max_matches: r.max_matches.max(1),
        within: r.within,
        scope: Scope::parse(r.scope)
            .within_collection(r.collection)
            .installed(&index.source),
        loose: r.loose,
        context: context_for(index, r.query),
    })
}

pub fn grep(index: &Index, r: &Request<'_>) -> Result<Page, String> {
    let q = Query::parse(r.query, r.loose)?;
    let o = options(r, &q, index)?;
    let Some(found) = query::search(index, &q, &o)? else {
        return Ok(Page {
            results: Vec::new(),
            total: 0,
            detail: Some(Detail {
                match_mode: q.mode(),
                sort: o.order,
                total_matches: 0,
                divisions: Vec::new(),
                eras: Vec::new(),
                ignored_diacritics: false,
            }),
        });
    };
    let results = rows(index, &found, o.context);
    let Outcome {
        mode,
        total_files,
        total_matches,
        mut divisions,
        eras,
        ignored_diacritics,
        ..
    } = found;
    divisions.truncate(DIVISIONS_SHOWN);
    // 1ページに収まる件数なら、内訳は要らない。
    let crowded = total_files > r.max_results.max(5);
    Ok(Page {
        results,
        total: total_files,
        detail: Some(Detail {
            match_mode: mode,
            sort: o.order,
            total_matches,
            divisions: if crowded { divisions } else { Vec::new() },
            eras: if crowded { eras } else { Vec::new() },
            ignored_diacritics,
        }),
    })
}

/// 条件を緩めて探す。語が近くに集まった所、同じ文献にある所、字句の似た所の順に試す。
pub fn closest(index: &Index, r: &Request<'_>) -> Option<Closest> {
    let q = Query::parse(r.query, true).ok()?;
    let o = Options {
        offset: 0,
        order: Order::Relevance,
        limit: r.max_results.clamp(1, 10),
        max_matches: r.max_matches.clamp(1, 3),
        ..options(r, &q, index).ok()?
    };
    for (relaxed, within) in q.relaxed(r.query) {
        if o.within
            .is_some_and(|w| within != query::ANYWHERE && within <= w)
        {
            continue;
        }
        let looser = Options {
            within: Some(within),
            ..o.clone()
        };
        if let Ok(Some(found)) = query::search(index, &relaxed, &looser) {
            return Some(Closest {
                match_mode: if found.mode == Mode::SameText {
                    "same-text"
                } else {
                    "near"
                },
                total_files: found.total_files,
                results: rows(index, &found, o.context),
                similarity: Vec::new(),
                attested: Vec::new(),
            });
        }
    }
    if !q.is_phrase() || r.query.contains('|') {
        return None;
    }
    let found = passage::similar(index, r.query, &o.scope, o.limit, 0.6);
    let attested: Vec<Attested> = passage::attested_parts(index, r.query, 2)
        .into_iter()
        .take(4)
        .map(|(text, count)| Attested { text, count })
        .collect();
    if found.is_empty() && attested.is_empty() {
        return None;
    }
    Some(Closest {
        match_mode: "similar",
        total_files: found.len(),
        similarity: found.iter().map(|p| round(p.similarity)).collect(),
        results: found
            .iter()
            .map(|p| passage_row(index, p, o.context))
            .collect(),
        attested,
    })
}

pub fn round(x: f32) -> f64 {
    (f64::from(x) * 100.0).round() / 100.0
}

fn rows(index: &Index, found: &Outcome, context: usize) -> Vec<GrepResult> {
    let page = found.page.par_iter().with_max_len(1);
    page.map(|d| row(index, d, context)).collect()
}

pub fn passage_row(index: &Index, p: &Passage, context: usize) -> GrepResult {
    row(
        index,
        &DocHits {
            doc: p.doc,
            hits: vec![Hit {
                start: p.start,
                end: p.end,
            }],
            total: 1,
            score: p.similarity,
            primary: true,
        },
        context,
    )
}

fn row(index: &Index, d: &DocHits, context: usize) -> GrepResult {
    let doc = index.doc(d.doc);
    let path = index.doc_path(d.doc);
    let text = (index.source == "research")
        .then(|| super::read_text(&path))
        .flatten();
    let article = text.as_deref().and_then(Article::parse);
    let matches: Vec<GrepMatch> = d
        .hits
        .iter()
        .map(|h| {
            let shown = query::show(index, h, context);
            let from = shown.line_number.unwrap_or(1);
            let to = shown.label_end.parse().unwrap_or(from);
            GrepMatch {
                printed_page: article.as_ref().and_then(|a| a.printed(from, to)),
                ..grep_match(index, shown)
            }
        })
        .collect();
    let mut hints = FetchHints {
        recommended_parts: Vec::new(),
        total_content_size: Some(format!("{}KB", doc.size / 1024)),
        structure_info: Vec::new(),
    };
    let mut title = doc.title.to_string();
    if let Some(a) = &article {
        title = a.citation(matches.first().and_then(|m| m.printed_page.as_deref()));
    }
    let mut biblio = None;
    if let Some(corpus) = print_corpus::corpus(&index.source) {
        if let Some((volume, page)) = print_corpus::parse_page_stem(&crate::stem_from(&path)) {
            let line = matches.iter().filter_map(|m| m.line_number).min();
            let b = corpus.bibliography_at(&index.root, &volume, &page, line);
            title.clone_from(&b.citation);
            hints.structure_info = vec![format!("volume={volume}"), format!("page={page}")];
            biblio = Some(b);
        }
    }
    GrepResult {
        file_path: path.to_string_lossy().into_owned(),
        file_id: doc.id.to_string(),
        title,
        biblio,
        matches,
        total_matches: d.total,
        fetch_hints: hints,
    }
}

fn grep_match(index: &Index, s: Shown) -> GrepMatch {
    let cbeta = index.source == "cbeta";
    let variant = s.kind == Some(Kind::Variant);
    let witness = (variant && !s.witness.is_empty() && s.witness != "sic")
        .then(|| format!("{} ", s.witness))
        .unwrap_or_default();
    GrepMatch {
        context: format!("{witness}{}{}{}", s.before, s.text, s.after),
        highlight: s.text,
        section: variant.then(|| "apparatus".to_string()),
        line_number: s.line_number,
        lb_end: (cbeta && s.label_end != s.label).then_some(s.label_end),
        lb: (cbeta && !s.label.is_empty()).then_some(s.label),
        matched_in: match s.kind {
            Some(Kind::Note | Kind::Joined) => Some("note".to_string()),
            Some(Kind::Variant) if s.witness == "sic" => Some("sic".to_string()),
            Some(Kind::Variant) => Some("variant".to_string()),
            _ => None,
        },
        ..GrepMatch::default()
    }
}
