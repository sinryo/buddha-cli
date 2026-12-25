//! 手元の叢書を一つ引く `<叢書>-search`。直接の実行と常駐 process が同じ道を通る。

use super::common::{annotate_indic_search, annotate_search_page, cli_actions, cli_json};
use super::common::{no_results_hint, render_grep_text, search_page_content, SearchExtra};
use buddha_core::concord::report::Request;
use buddha_core::operations;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// 検索を絞り込み、並べ替える引数。
#[derive(clap::Args, Debug, Clone, Default, Serialize, Deserialize)]
pub struct RefineArgs {
    /// Search only these works. Repeatable or comma-separated: a canon or volume (T, T18, X), a text
    /// number (T0848), a division (密教部), a dynasty or translator (唐, 不空), or a word of the title.
    /// Prefix with - to exclude.
    #[arg(long = "in", value_name = "SCOPE", allow_hyphen_values = true)]
    #[serde(default)]
    pub scope: Vec<String>,
    /// How close space-separated words must be, in characters (default 30)
    #[arg(long, value_name = "CHARS")]
    #[serde(default)]
    pub within: Option<usize>,
    /// Order of files: relevance, canon (Taishō first), date (oldest dynasty first), or matches.
    /// Default: canon for a long quotation, relevance otherwise.
    #[arg(long, value_parser = ["relevance", "canon", "date", "matches", "smart"])]
    #[serde(default)]
    pub sort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalSearch {
    pub source: String,
    pub query: String,
    pub loose: bool,
    pub max_results: usize,
    pub offset: usize,
    pub max_matches_per_file: usize,
    pub collection: Option<String>,
    pub refine: RefineArgs,
    pub json: bool,
}

impl LocalSearch {
    /// 続きを読むときに渡す引数。
    fn arguments(&self) -> serde_json::Value {
        let mut args = json!({
            "query": self.query,
            "maxResults": self.max_results,
            "maxMatchesPerFile": self.max_matches_per_file,
        });
        if !buddha_core::operations::is_cjk_source(&self.source) {
            args["loose"] = json!(self.loose);
        }
        if let Some(c) = self.collection.as_deref().filter(|s| !s.trim().is_empty()) {
            args["collection"] = json!(c);
        }
        if let Some(s) = &self.refine.sort {
            args["sort"] = json!(s);
        }
        if let Some(w) = self.refine.within {
            args["within"] = json!(w);
        }
        if !self.refine.scope.is_empty() {
            args["in"] = json!(self.refine.scope);
        }
        args
    }

    pub fn run(&self) -> anyhow::Result<String> {
        let root = operations::root(&self.source)
            .filter(|p| p.is_dir())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} data unavailable; run buddha init or install the corpus",
                    self.source
                )
            })?;
        if self.source == "research" {
            require_papers(self.collection.as_deref(), &self.refine.scope)?;
        }
        let request = Request {
            query: &self.query,
            loose: self.loose,
            sort: self.refine.sort.as_deref(),
            offset: self.offset,
            max_results: self.max_results,
            max_matches: self.max_matches_per_file,
            within: self.refine.within,
            scope: &self.refine.scope,
            collection: self.collection.as_deref(),
        };
        let page = operations::grep_page(&self.source, &root, &request)
            .map_err(|e| anyhow::anyhow!("invalid argument: {e}"))?;
        let mut closest = (page.total == 0)
            .then(|| operations::closest(&self.source, &root, &request))
            .flatten()
            .map(|c| json!([c]));
        let slug = self.source.replace('_', "-");
        let fetch = format!("{slug}-fetch");
        let indic = !operations::is_cjk_source(&self.source);
        let is_regex = buddha_core::text_utils::looks_like_user_regex(&self.query)
            || (indic && self.query.contains('|'));
        // 索引を使わない検索では、正規表現が行をまたがない。
        let by_line = is_regex && page.detail.is_none();
        let hint = if page.total == 0 {
            no_results_hint(&fetch).to_string()
        } else if buddha_core::print_corpus::corpus(&self.source).is_some() {
            format!("Use {fetch} with id + lineNumber for context")
        } else {
            format!("Use {fetch} with the file_id and lb or lineNumber to read the passage")
        };
        if self.json {
            let mut meta = json!({
                "searchPattern": self.query,
                "query": self.query,
                "results": page.results,
                "hint": hint,
                "queryMode": if is_regex { "regex" } else { "phrase" },
            });
            if indic {
                annotate_indic_search(&mut meta, &self.query, self.loose, page.total == 0);
            }
            if by_line {
                meta["warnings"] = json!([super::common::BY_LINE]);
            } else if let Some(m) = meta.as_object_mut() {
                m.remove("warnings");
            }
            if let Some(d) = &page.detail {
                if let (Some(m), Some(d)) =
                    (meta.as_object_mut(), serde_json::to_value(d)?.as_object())
                {
                    m.extend(d.clone());
                }
            }
            if let Some(c) = closest {
                meta["closest"] = c;
            }
            annotate_search_page(
                &mut meta,
                &format!("{}_search", self.source),
                self.arguments(),
                self.offset,
                page.total,
                page.results.len(),
            );
            let summary = format!(
                "Found {} files with matches for '{}'",
                page.results.len(),
                self.query
            );
            let envelope = json!({
                "jsonrpc":"2.0","id": null,
                "result": { "content": [{"type":"text","text": summary}], "_meta": meta, "structuredContent": search_page_content(&meta) }
            });
            return Ok(format!("{}\n", cli_json(&envelope)?));
        }
        let mut out = String::new();
        if by_line {
            out.push_str(&format!("# {}\n", super::common::BY_LINE));
        }
        if let Some(d) = &page.detail {
            out.push_str(&operations::render_detail(&serde_json::to_value(d)?));
        }
        let extra = match self.source.as_str() {
            "cbeta" => SearchExtra::RecommendedParts,
            "tipitaka" => SearchExtra::Structure,
            _ => SearchExtra::None,
        };
        out.push_str(&render_grep_text(
            &fetch,
            Some(page.total),
            &page.results,
            extra,
            self.offset,
        ));
        if page.total == 0 {
            if indic && !self.loose && !is_regex && self.query.is_ascii() && page.detail.is_none() {
                out.push_str("# No matches. Retry with --loose to ignore diacritics and case.\n");
            }
            out.push_str(&format!("# {hint}\n"));
        }
        if let Some(c) = &mut closest {
            cli_actions(c);
            out.push_str(&operations::render_closest(c));
        }
        Ok(out)
    }
}

/// J-STAGE だけを引く指定で、論文が手元に無ければ断る。
pub fn require_papers(collection: Option<&str>, scope: &[String]) -> anyhow::Result<()> {
    if buddha_core::article::jstage_missing(collection, scope) {
        anyhow::bail!("J-STAGE data unavailable; import the papers with scripts/import-jstage.py");
    }
    Ok(())
}

/// 横断検索。
pub fn search_all(
    query: String,
    source: Option<String>,
    max_results: usize,
    offset: usize,
    loose: bool,
    max_matches: usize,
    refine: RefineArgs,
) -> anyhow::Result<serde_json::Value> {
    operations::search(&operations::SearchRequest {
        query,
        source,
        max_results,
        offset,
        loose,
        max_matches,
        sort: refine.sort,
        within: refine.within,
        scope: refine.scope,
    })
    .map_err(|e| anyhow::anyhow!("invalid argument: {e}"))
}
