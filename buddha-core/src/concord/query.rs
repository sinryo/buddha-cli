//! 検索語の読み取り、照合、順位付け。

use super::fold::{
    self, fold_str, harvard_kyoto_to_ascii, is_cjk, is_latin_folded, MARK_PUNCT, MARK_SENTENCE,
};
use super::index::{Index, Kind, ShownLine, Span};
use super::meta::{self, Scope, Titles};
use super::pattern::{self, Pattern};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    /// 題名・密度・本文か注か、句読点をまたぐかを見た順。
    #[default]
    Relevance,
    /// 蔵の順。
    Canon,
    /// 訳者・撰者の王朝の古い順。
    Date,
    /// 当たりの多い順。
    Matches,
}

impl Order {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "relevance" | "smart" => Self::Relevance,
            "canon" => Self::Canon,
            "date" => Self::Date,
            "matches" => Self::Matches,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub order: Order,
    pub offset: usize,
    pub limit: usize,
    pub max_matches: usize,
    /// 空白で区切った語が、互いに何字以内にあれば当たりとするか。
    pub within: Option<usize>,
    pub scope: Scope,
    /// ローマ字の発音記号の違いを問わない。
    pub loose: bool,
    /// 前後に付ける本文の字数。
    pub context: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            order: Order::Relevance,
            offset: 0,
            limit: 20,
            max_matches: 5,
            within: None,
            scope: Scope::default(),
            loose: false,
            context: 40,
        }
    }
}

/// どう照合して当たったか。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Phrase,
    Regex,
    /// 空白で区切った語が近くに集まっている。
    Near,
    /// 語がすべて同じ文献にあるが、近くにはない。
    SameText,
}

#[derive(Debug, Clone)]
struct Term {
    /// 畳んだ綴り。どれか一つに当たればよい。
    spellings: Vec<String>,
    /// 発音記号まで一致させるときの綴り。
    exact: Vec<String>,
}

#[derive(Debug, Clone)]
enum Plan {
    Terms { all: Vec<Term>, not: Vec<Term> },
    Regex(Box<Pattern>),
}

/// `within` に渡すと、近さを問わず同じ文献にあればよいとする。
pub const ANYWHERE: usize = usize::MAX;

/// 読み取った検索語。
#[derive(Debug, Clone)]
pub struct Query {
    plan: Plan,
    /// 題名と突き合わせる畳んだ語。
    title_words: Vec<String>,
}

/// 正規表現として読むべき書き方か。文末の `.` や `?` は含めない。
pub fn is_regex(q: &str) -> bool {
    let q = q.trim();
    if q.len() > 2 && q.starts_with('/') && q.ends_with('/') {
        return true;
    }
    if q.contains(['[', ']', '(', ')', '{', '}', '*', '+', '\\', '^', '$']) {
        return true;
    }
    let chars: Vec<char> = q.chars().collect();
    (0..chars.len()).any(|i| match chars[i] {
        '.' => chars.get(i + 1).is_some_and(|n| *n == '?' || is_cjk(*n)),
        '?' => i > 0 && is_cjk(chars[i - 1]) && i + 1 < chars.len(),
        _ => false,
    })
}

/// 発音記号を残し、書き分けだけをそろえた綴り。
fn exact_latin(s: &str) -> String {
    let romanised = fold::nagari_to_iast(s);
    romanised
        .nfc()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ṁ' { 'ṃ' } else { c })
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// 同じ語の綴りの揺れ（saṃgha と saṅgha、sattva と satva、京都ハーバード式）。
fn spellings(word: &str) -> Vec<String> {
    let mut out = vec![fold_str(word)];
    let hk: Vec<String> = word
        .split_whitespace()
        .map(|w| harvard_kyoto_to_ascii(w).unwrap_or_else(|| w.to_string()))
        .collect();
    out.push(fold_str(&hk.join(" ")));
    if out[0].len() >= 5 {
        let base: Vec<u8> = out[0].bytes().collect();
        let nasal: Vec<usize> = (0..base.len().saturating_sub(1))
            .filter(|i| matches!(base[*i], b'm' | b'n') && b"kgcjtdpbsyrlvh".contains(&base[i + 1]))
            .take(3)
            .collect();
        for bits in 1..1u32 << nasal.len() {
            let mut b = base.clone();
            for (k, i) in nasal.iter().enumerate() {
                if bits >> k & 1 == 1 {
                    b[*i] = if b[*i] == b'm' { b'n' } else { b'm' };
                }
            }
            out.extend(String::from_utf8(b));
        }
        for (a, b) in [("ttv", "tv"), ("cch", "ch")] {
            for w in out.clone() {
                if w.contains(a) {
                    out.push(w.replace(a, b));
                } else if w.contains(b) {
                    out.push(w.replace(b, a));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out.retain(|s| !s.is_empty());
    out
}

impl Term {
    fn new(raw: &str, loose: bool) -> Self {
        let mut spells: Vec<String> = Vec::new();
        let mut exact = Vec::new();
        for alt in raw.split('|').map(str::trim).filter(|a| !a.is_empty()) {
            if alt.chars().any(is_cjk) {
                spells.push(fold_str(alt));
                continue;
            }
            spells.extend(spellings(alt));
            if !loose && alt.nfd().any(|c| !c.is_ascii()) {
                exact.push(exact_latin(alt));
            } else {
                exact.push(String::new());
            }
        }
        // 記号なしで書いた語が一つでもあれば、記号は問わない。
        if exact.iter().any(String::is_empty) {
            exact.clear();
        }
        spells.sort();
        spells.dedup();
        spells.retain(|s| !s.is_empty());
        Self {
            spellings: spells,
            exact,
        }
    }

    fn is_latin(&self) -> bool {
        self.spellings
            .iter()
            .any(|s| s.starts_with(is_latin_folded))
    }
}

/// 引用符で囲んだ部分はひと続きの語として、残りを空白で分ける。
fn tokens(q: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut had_quote = false;
    for c in q.chars() {
        if matches!(c, '"' | '“' | '”') {
            if quoted || !cur.trim().is_empty() {
                out.push((std::mem::take(&mut cur), quoted));
            }
            quoted = !quoted;
            had_quote = true;
        } else if c.is_whitespace() && !quoted {
            if !cur.is_empty() {
                out.push((std::mem::take(&mut cur), false));
            }
        } else {
            cur.push(c);
        }
    }
    out.push((cur, quoted && had_quote));
    out.retain(|(s, _)| !s.trim().is_empty());
    out
}

impl Query {
    pub fn parse(raw: &str, loose: bool) -> Result<Self, String> {
        let raw = raw.trim();
        if is_regex(raw) {
            return Ok(Self {
                plan: Plan::Regex(Box::new(Pattern::new(raw)?)),
                title_words: Vec::new(),
            });
        }
        let toks = tokens(raw);
        let any_cjk = raw.chars().any(is_cjk);
        let quoted = toks.iter().any(|t| t.1);
        // `A|B C|D` は、`|` を優先して語句の選択とみなす。
        let split = (any_cjk || quoted) && !(raw.contains('|') && !quoted);
        let (mut all, mut not) = (Vec::new(), Vec::new());
        if split {
            for (t, quoted) in &toks {
                match t
                    .strip_prefix(['-', '−'])
                    .filter(|r| !quoted && !r.is_empty())
                {
                    Some(r) => not.push(Term::new(r, loose)),
                    None => all.push(Term::new(t, loose)),
                }
            }
        } else {
            all.push(Term::new(raw, loose));
        }
        all.retain(|t| !t.spellings.is_empty());
        not.retain(|t| !t.spellings.is_empty());
        if all.is_empty() {
            return Err("The query has no searchable characters.".into());
        }
        Ok(Self {
            title_words: all.iter().flat_map(|t| t.spellings.clone()).collect(),
            plan: Plan::Terms { all, not },
        })
    }

    pub fn is_phrase(&self) -> bool {
        matches!(&self.plan, Plan::Terms { all, .. } if all.len() == 1)
    }

    /// ひと続きの語句なら、その畳んだ形。
    pub fn phrase(&self) -> Option<&str> {
        match &self.plan {
            Plan::Terms { all, .. } if all.len() == 1 => {
                all[0].spellings.first().map(String::as_str)
            }
            _ => None,
        }
    }

    /// 当たりが無かったときに試す、条件を緩めた検索と、語の近さ。
    pub fn relaxed(&self, raw: &str) -> Vec<(Self, usize)> {
        let near = |all: Vec<Term>| Self {
            title_words: all.iter().flat_map(|t| t.spellings.clone()).collect(),
            plan: Plan::Terms {
                all,
                not: Vec::new(),
            },
        };
        match &self.plan {
            Plan::Regex(p) if p.required.len() > 1 => {
                let words = p
                    .required
                    .iter()
                    .filter(|set| set.iter().all(|w| w.chars().count() > 1));
                let all: Vec<Term> = words
                    .map(|set| Term {
                        spellings: set.clone(),
                        exact: Vec::new(),
                    })
                    .collect();
                if all.len() > 1 {
                    vec![(near(all), 150)]
                } else {
                    Vec::new()
                }
            }
            Plan::Regex(_) => Vec::new(),
            Plan::Terms { all, not } if all.len() > 1 => {
                let same = Self {
                    plan: Plan::Terms {
                        all: all.clone(),
                        not: not.clone(),
                    },
                    title_words: self.title_words.clone(),
                };
                vec![(same.clone(), 300), (same, ANYWHERE)]
            }
            Plan::Terms { .. } => {
                let words: Vec<Term> = raw
                    .split_whitespace()
                    .map(|w| Term::new(w, true))
                    .filter(|t| !t.spellings.is_empty())
                    .collect();
                if words.len() > 1 && !raw.contains('|') {
                    vec![(near(words), 300)]
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// 読み取った引き方。
    pub fn mode(&self) -> Mode {
        match &self.plan {
            Plan::Regex(_) => Mode::Regex,
            Plan::Terms { all, .. } if all.len() > 1 => Mode::Near,
            Plan::Terms { .. } => Mode::Phrase,
        }
    }

    /// 並べ方の指定がないときの順。長い引用は蔵の順（古い本文が先）、短い語は関連の深い順。
    pub fn natural_order(&self) -> Order {
        match self.phrase() {
            Some(p) if p.chars().count() >= 8 && p.chars().any(is_cjk) => Order::Canon,
            _ => Order::Relevance,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub start: u32,
    pub end: u32,
}

/// 一つの文献の当たり。
#[derive(Debug, Clone)]
pub struct DocHits {
    pub doc: u32,
    pub hits: Vec<Hit>,
    pub total: usize,
    pub score: f32,
    /// 本文か割注に当たっている（校勘記の異読だけではない）。
    pub primary: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Facet {
    pub name: String,
    pub files: usize,
    pub matches: usize,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub mode: Mode,
    /// 絞り込みと並べ替えを済ませた、表示する範囲の文献。
    pub page: Vec<DocHits>,
    pub total_files: usize,
    pub total_matches: usize,
    /// 部類（活字叢書は作品、研究資料は集録）ごとの内訳。
    pub divisions: Vec<Facet>,
    pub eras: Vec<Facet>,
    /// 発音記号を問わずに照合した（記号どおりの当たりが無かった）。
    pub ignored_diacritics: bool,
}

fn occurrences(index: &Index, term: &Term, latin_corpus: bool) -> Vec<Hit> {
    let hits = |q: &str, p: Vec<u32>| {
        let n = q.len() as u32;
        p.into_iter().map(move |s| Hit {
            start: s,
            end: s + n,
        })
    };
    let mut out: Vec<Hit> = Vec::new();
    let mut unordered = term.spellings.len() > 1;
    if latin_corpus && term.is_latin() {
        // 複合語の途中にも当てるため、本文を端から読む。
        out = scan_any(index, &term.spellings);
    } else {
        for q in &term.spellings {
            out.extend(hits(q, index.positions(q)));
        }
        if crate::print_corpus::corpus(&index.source).is_some() {
            for q in &term.spellings {
                let more = with_okurigana(index, q);
                unordered |= !more.is_empty();
                out.extend(more);
            }
        }
    }
    if unordered {
        out.sort_unstable_by_key(|h| (h.start, std::cmp::Reverse(h.end)));
        out.dedup_by_key(|h| h.start);
    }
    out
}

/// 送り仮名を付けて書いた問い（`心月輪ニ觀`）。本文の送り仮名は照合で読み飛ばすので、
/// 漢字だけで引いてから、表示の本文と突き合わせる。
fn with_okurigana(index: &Index, q: &str) -> Vec<Hit> {
    let kana = |c: &char| matches!(*c as u32, 0x30a1..=0x30ff);
    let kanji: String = q.chars().filter(|c| !kana(c)).collect();
    if kanji.len() == q.len() || kanji.chars().count() < 2 {
        return Vec::new();
    }
    let n = kanji.len() as u32;
    index
        .positions(&kanji)
        .par_iter()
        .map(|s| Hit {
            start: *s,
            end: s + n,
        })
        .filter(|h| {
            let (a, b) = (h.start as usize, h.end as usize);
            let mut shown = String::new();
            for l in index
                .lines(a, b)
                .iter()
                .filter(|l| l.end > a && l.start < b)
            {
                let (from, _) = display_range(l, a, b);
                // 語の後に付く送り仮名までを含める。
                let next = l.map.partition_point(|m| (m.1 as usize) < b);
                let to = l.map.get(next).map_or(l.text.len(), |m| m.0 as usize);
                shown.push_str(&l.text[from..to.max(from)]);
            }
            fold::fold_str(&clean(&shown)).contains(q)
        })
        .collect()
}

/// `words` のどれかが現れる位置。語の間の空白は、連声でつながっていてもよい。
fn scan_any(index: &Index, words: &[String]) -> Vec<Hit> {
    match words {
        [one] if !one.contains(' ') => {
            let n = one.len() as u32;
            index
                .scan(one)
                .into_iter()
                .map(|s| Hit {
                    start: s,
                    end: s + n,
                })
                .collect()
        }
        _ => scan_words(index, words),
    }
}

fn scan_words(index: &Index, words: &[String]) -> Vec<Hit> {
    // 一方が他方の頭になっている綴りは、長いほうを先に試す。
    let mut words: Vec<&String> = words.iter().collect();
    words.sort_by_key(|w| std::cmp::Reverse(w.len()));
    let alternatives: Vec<String> = words
        .iter()
        .map(|w| regex::escape(w).replace(' ', " ?"))
        .collect();
    let Ok(re) = regex::bytes::Regex::new(&alternatives.join("|")) else {
        return Vec::new();
    };
    let f = index.text();
    let overlap = words.iter().map(|w| w.len()).max().unwrap_or(1) - 1;
    let chunk = 1 << 22;
    (0..f.len().div_ceil(chunk))
        .into_par_iter()
        .flat_map_iter(|c| {
            let from = c * chunk;
            let end = (from + chunk).min(f.len());
            re.find_iter(&f[from..(end + overlap).min(f.len())])
                .map(|m| Hit {
                    start: (from + m.start()) as u32,
                    end: (from + m.end()) as u32,
                })
                .filter(|h| (h.start as usize) < end)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// 発音記号まで合う当たりだけを残す。
fn keep_exact(index: &Index, hits: &[Hit], exact: &[String]) -> Vec<Hit> {
    hits.par_chunks(32)
        .flat_map_iter(|chunk| {
            let mut lines: Vec<ShownLine> = Vec::new();
            chunk
                .iter()
                .filter(|h| {
                    let (a, b) = (h.start as usize, h.end as usize);
                    let covered = lines.first().is_some_and(|l| l.start <= a)
                        && lines.last().is_some_and(|l| l.end >= b);
                    if !covered {
                        lines = index.lines(a, b);
                    }
                    let shown = exact_latin(&shown_text(&lines, a, b));
                    exact.iter().any(|e| shown.contains(e.as_str()))
                })
                .copied()
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `[start, end)` に対応する表示の文字列。
fn shown_text(lines: &[ShownLine], start: usize, end: usize) -> String {
    let mut out = String::new();
    for l in lines.iter().filter(|l| l.end > start && l.start < end) {
        let (a, b) = display_range(l, start, end);
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&l.text[a..b]);
    }
    out
}

/// 1行の中で `[start, end)` に当たる表示の範囲（バイト）。
pub(super) fn display_range(l: &ShownLine, start: usize, end: usize) -> (usize, usize) {
    let first = l.map.partition_point(|m| (m.1 as usize) < start);
    let next = l.map.partition_point(|m| (m.1 as usize) < end);
    let a = l.map.get(first).map_or(l.text.len(), |m| m.0 as usize);
    let b = match (next > 0).then(|| l.map[next - 1].0 as usize) {
        // 最後の字とそれに続く結合記号まで。
        Some(last) if last >= a => {
            let mut b = last;
            for (i, c) in l.text[last..].char_indices() {
                if i > 0 && !unicode_normalization::char::is_combining_mark(c) {
                    break;
                }
                b = last + i + c.len_utf8();
            }
            b
        }
        _ => a,
    };
    (a.min(l.text.len()), b)
}

fn near(index: &Index, all: &[Vec<Hit>], reach: usize) -> Vec<Hit> {
    let Some((rare, _)) = all.iter().enumerate().min_by_key(|(_, v)| v.len()) else {
        return Vec::new();
    };
    let others: Vec<&Vec<Hit>> = (0..all.len())
        .filter(|i| *i != rare)
        .map(|i| &all[i])
        .collect();
    let mut out: Vec<Hit> = all[rare]
        .par_chunks(2048)
        .flat_map_iter(|chunk| {
            chunk.iter().filter_map(|h| {
                let (mut a, mut b) = (h.start, h.end);
                for o in &others {
                    let i = o.partition_point(|x| x.start < h.start);
                    let gap = |x: &Hit| {
                        x.start
                            .saturating_sub(h.end)
                            .max(h.start.saturating_sub(x.end))
                    };
                    let best = o[i.saturating_sub(1)..(i + 1).min(o.len())]
                        .iter()
                        .min_by_key(|x| gap(x))?;
                    a = a.min(best.start);
                    b = b.max(best.end);
                }
                ((b - a) as usize <= reach).then_some(Hit { start: a, end: b })
            })
        })
        .collect();
    out.sort_unstable_by_key(|h| (h.start, h.end));
    // 重なる当たりは、短いほうを残す。
    let mut kept: Vec<Hit> = Vec::with_capacity(out.len());
    for h in out {
        match kept.last_mut() {
            Some(last) if h.start < last.end => {
                if h.end - h.start < last.end - last.start {
                    *last = h;
                }
            }
            _ => kept.push(h),
        }
    }
    kept.retain(|h| {
        let s = index.span(index.span_index(h.start as usize));
        h.end as usize <= s.end
    });
    kept
}

/// 正規表現の当たりの上限。`.` のような式で、記憶域を使い尽くさないようにする。
const MOST_REGEX_HITS: usize = 20_000_000;

fn run_regex(index: &Index, p: &Pattern, latin_corpus: bool) -> Result<Vec<Hit>, String> {
    let f = index.text();
    let total = AtomicUsize::new(0);
    let find = |from: usize, to: usize| -> Vec<Hit> {
        if total.load(Relaxed) > MOST_REGEX_HITS {
            return Vec::new();
        }
        let found: Vec<Hit> = if p.restore == 0 {
            p.re.find_iter(&f[from..to])
                .filter(|m| !m.is_empty())
                .map(|m| Hit {
                    start: (from + m.start()) as u32,
                    end: (from + m.end()) as u32,
                })
                .collect()
        } else {
            let (w, at) = pattern::restore(f, from, to, |q| index.marks_at(q), p.restore);
            p.re.find_iter(&w)
                .filter(|m| !m.is_empty())
                .map(|m| Hit {
                    start: at[m.start()],
                    end: at[m.end()],
                })
                .collect()
        };
        total.fetch_add(found.len(), Relaxed);
        found
    };
    let checked = |hits: Vec<Hit>| {
        if total.load(Relaxed) > MOST_REGEX_HITS {
            return Err(format!(
                "The pattern matches more than {MOST_REGEX_HITS} places. Make it more specific."
            ));
        }
        Ok(hits)
    };
    let cost = |set: &Vec<String>| -> usize {
        set.iter()
            .map(|w| {
                let (a, b) = index.range(w);
                b - a
            })
            .sum()
    };
    let best = p.required.iter().min_by_key(|set| {
        // ラテン文字は語の途中の数が分からないので、長い語を選ぶ。
        if latin_corpus && Pattern::is_latin(set) {
            1_000_000usize.saturating_sub(set.iter().map(String::len).min().unwrap_or(0) * 1000)
        } else {
            cost(set)
        }
    });
    if let Some(set) = best {
        let at: Vec<Hit> = if latin_corpus && Pattern::is_latin(set) {
            scan_any(index, set)
        } else {
            let mut v: Vec<Hit> = set
                .iter()
                .flat_map(|w| {
                    let n = w.len() as u32;
                    index.positions(w).into_iter().map(move |s| Hit {
                        start: s,
                        end: s + n,
                    })
                })
                .collect();
            v.sort_unstable_by_key(|h| h.start);
            v
        };
        let mut windows: Vec<(usize, usize)> = Vec::new();
        for h in &at {
            let from = (h.start as usize).saturating_sub(p.reach);
            let to = (h.end as usize + p.reach).min(f.len());
            match windows.last_mut() {
                Some(w) if w.1 >= from => w.1 = to.max(w.1),
                _ => windows.push((from, to)),
            }
        }
        let hits = windows
            .par_iter()
            .flat_map_iter(|(a, b)| find(index.char_start(*a), index.char_start(*b)));
        return checked(hits.collect());
    }
    let hits = (0..index.range_count()).into_par_iter().flat_map_iter(|i| {
        let s = index.span(i);
        find(s.start, s.end)
    });
    checked(hits.collect())
}

fn weight(index: &Index, span: &Span, h: &Hit, phrase: bool) -> f32 {
    let base = match span.kind {
        Kind::Main => 1.0,
        Kind::Note | Kind::Joined => 0.6,
        Kind::Variant => 0.25,
    };
    if !phrase {
        // 近接の当たりは、近いほど重い。
        let chars = (h.end - h.start) as f32 / 3.0;
        return base * (1.0 / (1.0 + chars / 40.0)) + 0.1;
    }
    let (a, b) = (h.start as usize, h.end as usize);
    if index.crosses(a, b, MARK_SENTENCE) {
        // 短い語が文をまたぐのは、たいてい偶然の並び。
        return base * if b - a <= 12 { 0.05 } else { 0.7 };
    }
    if index.crosses(a, b, MARK_PUNCT) {
        return base * if b - a <= 9 { 0.4 } else { 0.9 };
    }
    base
}

/// 一つのコーパスを引く。
pub fn search(index: &Index, query: &Query, o: &Options) -> Result<Option<Outcome>, String> {
    let latin_corpus = !crate::operations::is_cjk_source(&index.source);
    let mut ignored_diacritics = false;
    let (hits, mode) = match &query.plan {
        Plan::Regex(p) => (run_regex(index, p, latin_corpus)?, Mode::Regex),
        Plan::Terms { all, not } => {
            let mut lists: Vec<Vec<Hit>> = Vec::with_capacity(all.len());
            for t in all {
                let found = occurrences(index, t, latin_corpus);
                if found.is_empty() {
                    return Ok(None);
                }
                let exact = if t.exact.is_empty() || !latin_corpus {
                    Vec::new()
                } else {
                    keep_exact(index, &found, &t.exact)
                };
                if exact.is_empty() {
                    ignored_diacritics |= !t.exact.is_empty() && latin_corpus;
                    lists.push(found);
                } else {
                    lists.push(exact);
                }
            }
            let (mut hits, mode) = if lists.len() == 1 {
                (lists.pop().unwrap_or_default(), Mode::Phrase)
            } else {
                let latin = all.iter().all(Term::is_latin);
                let within = o.within.unwrap_or(if latin { 300 } else { 60 });
                if within == ANYWHERE {
                    (same_text(index, &lists), Mode::SameText)
                } else {
                    let unit = if latin { 1 } else { 3 };
                    (near(index, &lists, within.saturating_mul(unit)), Mode::Near)
                }
            };
            if !not.is_empty() {
                let mut banned: Vec<u32> = not
                    .iter()
                    .flat_map(|t| occurrences(index, t, latin_corpus))
                    .map(|h| index.span(index.span_index(h.start as usize)).doc)
                    .collect();
                banned.sort_unstable();
                banned.dedup();
                hits.retain(|h| {
                    let doc = index.span(index.span_index(h.start as usize)).doc;
                    banned.binary_search(&doc).is_err()
                });
            }
            (hits, mode)
        }
    };
    let titles = index.titles();
    let phrase = mode == Mode::Phrase || mode == Mode::Regex;
    let mut docs = group(index, &hits, phrase);
    if !o.scope.is_empty() {
        let mut filter = meta::Filter::new(index, &o.scope);
        docs.retain_mut(|d| {
            let shared = titles.shared.contains_key(&d.doc);
            let looked = if shared { usize::MAX } else { 1 };
            let kept: Vec<Hit> = d
                .hits()
                .take(looked)
                .filter(|h| filter.accepts(d.doc, h.start, h.end))
                .collect();
            let any = !kept.is_empty();
            if shared {
                d.total = kept.len();
                d.runs = vec![Cow::Owned(kept)];
            }
            any
        });
    }
    if docs.is_empty() {
        return Ok(None);
    }
    let total_files = docs.len();
    let total_matches = docs.iter().map(|d| d.total).sum();
    let (divisions, eras) = facets(index, &docs, titles);
    for d in &mut docs {
        let title = &titles.folded[d.doc as usize];
        let on_topic = query
            .title_words
            .iter()
            .filter(|w| w.chars().count() >= 2 && title.contains(w.as_str()))
            .map(|w| w.len() as f32 / title.len() as f32)
            .fold(0.0f32, f32::max);
        if on_topic > 0.0 {
            d.score += 0.35 + 0.35 * on_topic;
        }
        if index.source == "cbeta" && index.doc(d.doc).id.starts_with('T') {
            d.score += 0.12;
        }
    }
    order(index, &mut docs, o.order, titles);
    let shown = docs.get(o.offset.min(docs.len())..).unwrap_or_default();
    let shown = shown.par_iter().take(o.limit).with_max_len(1);
    let page = shown
        .map(|d| DocHits {
            doc: d.doc,
            hits: choose(index, d, o.max_matches, phrase),
            total: d.total,
            score: d.score,
            primary: d.primary,
        })
        .collect();
    Ok(Some(Outcome {
        mode,
        page,
        total_files,
        total_matches,
        divisions,
        eras,
        ignored_diacritics,
    }))
}

/// 当たりを含む、句としてつながった一続きの範囲。
fn segment(index: &Index, h: &Hit, span: &Span) -> (usize, usize) {
    let f = index.text();
    let within = |p: u32| (p as usize).clamp(span.start, span.end);
    let (a, b) = (within(h.start), within(h.end));
    (
        memchr::memrchr(fold::BREAK, &f[span.start..a]).map_or(span.start, |i| span.start + i + 1),
        memchr::memchr(fold::BREAK, &f[b..span.end]).map_or(span.end, |i| b + i),
    )
}

/// 異読や短い割注に添えた前後の本文だけに当たっている。同じ箇所は本文のほうで数える。
fn only_in_margin(index: &Index, h: &Hit, span: &Span) -> bool {
    if !matches!(span.kind, Kind::Variant | Kind::Joined) {
        return false;
    }
    let f = index.text();
    let (a, b) = (h.start as usize, h.end as usize);
    let (from, to) = segment(index, h, span);
    // ラテン文字は印を1つしか持てず、境が分からない。
    if f[from..to].iter().any(u8::is_ascii_alphanumeric) {
        return false;
    }
    let mut edges =
        (from..to).filter(|p| f[*p] & 0xc0 != 0x80 && index.marks_at(*p) & fold::MARK_LINE != 0);
    match (edges.next(), edges.last()) {
        (Some(first), Some(last)) => b <= first || a >= last,
        // 字を欠く版。欠けた所をまたいだ当たりだけがその版の字句になる。
        (Some(only), None) => b <= only || a >= only,
        _ => false,
    }
}

/// 一つの文献の当たり。何十万件にもなるので、画面に出すと決まるまで写さない。
struct Found<'a> {
    doc: u32,
    runs: Vec<Cow<'a, [Hit]>>,
    total: usize,
    score: f32,
    primary: bool,
}

impl Found<'_> {
    fn hits(&self) -> impl Iterator<Item = Hit> + '_ {
        self.runs.iter().flat_map(|r| r.iter().copied())
    }
}

/// 当たりを文献ごとにまとめ、点を付ける。`hits` は位置の順に並んでいること。
fn group<'a>(index: &Index, hits: &'a [Hit], phrase: bool) -> Vec<Found<'a>> {
    // よくある語は何十万件も当たる。どの範囲に入るかは、範囲ごとに一度だけ調べる。
    let mut runs: Vec<(Span, &[Hit])> = Vec::new();
    let mut rest = hits;
    while let Some(first) = rest.first() {
        let span = index.span(index.span_index(first.start as usize));
        let (own, after) = rest.split_at(rest.partition_point(|h| (h.start as usize) < span.end));
        runs.push((span, own));
        rest = after;
    }
    let scored: Vec<(Cow<'_, [Hit]>, f32)> = runs
        .par_iter()
        .with_min_len(16)
        .map(|(span, own)| {
            let own = match span.kind {
                Kind::Main | Kind::Note => Cow::Borrowed(*own),
                Kind::Variant | Kind::Joined => {
                    let own = own.iter().filter(|h| !only_in_margin(index, h, span));
                    Cow::Owned(own.copied().collect())
                }
            };
            // 密度は、その文献の長さに対する当たりの多さ。多すぎる当たりは初めの64件で足りる。
            let sampled = &own[..own.len().min(64)];
            let w: f32 = sampled.iter().map(|h| weight(index, span, h, phrase)).sum();
            let score = w * own.len() as f32 / sampled.len().max(1) as f32;
            (own, score)
        })
        .collect();
    let mut by_doc: HashMap<u32, Found<'a>> = HashMap::new();
    let mut order = Vec::new();
    for ((span, _), (own, score)) in runs.iter().zip(scored) {
        if own.is_empty() {
            continue;
        }
        let entry = by_doc.entry(span.doc).or_insert_with(|| {
            order.push(span.doc);
            Found {
                doc: span.doc,
                runs: Vec::new(),
                total: 0,
                score: 0.0,
                primary: false,
            }
        });
        entry.total += own.len();
        entry.primary |= span.kind != Kind::Variant;
        entry.score += score;
        entry.runs.push(own);
    }
    order
        .into_iter()
        .filter_map(|d| by_doc.remove(&d))
        .map(|mut d| {
            let tf = d.score;
            let bytes = index.doc_text_len(d.doc) as f32;
            let length = 1.0 + (1.0 + bytes / 30_000.0).ln() * 0.5;
            d.score = tf / (tf + length);
            d
        })
        .collect()
}

fn same_text(index: &Index, lists: &[Vec<Hit>]) -> Vec<Hit> {
    let doc_of = |h: &Hit| index.span(index.span_index(h.start as usize)).doc;
    let mut seen: HashMap<u32, usize> = HashMap::new();
    for (i, list) in lists.iter().enumerate() {
        let mut docs: Vec<u32> = list.iter().map(doc_of).collect();
        docs.dedup();
        docs.sort_unstable();
        docs.dedup();
        for d in docs {
            let n = seen.entry(d).or_default();
            if *n == i {
                *n = i + 1;
            }
        }
    }
    let mut out: Vec<Hit> = lists
        .iter()
        .flat_map(|list| {
            let mut last = None;
            list.iter()
                .filter(|h| {
                    let d = doc_of(h);
                    let first = last != Some(d);
                    last = Some(d);
                    first && seen.get(&d) == Some(&lists.len())
                })
                .copied()
                .collect::<Vec<_>>()
        })
        .collect();
    out.sort_unstable_by_key(|h| h.start);
    out
}

fn facets(index: &Index, docs: &[Found<'_>], titles: &Titles) -> (Vec<Facet>, Vec<Facet>) {
    let mut divisions: HashMap<String, Facet> = HashMap::new();
    let mut eras: HashMap<&str, (i32, Facet)> = HashMap::new();
    let add = |f: &mut Facet, d: &Found<'_>| {
        f.files += 1;
        f.matches += d.total;
    };
    for d in docs {
        let doc = index.doc(d.doc);
        let work = titles.works.get(d.doc as usize);
        let name = match work {
            Some(w) if w.title.is_empty() => continue,
            Some(w) => w.title.clone(),
            None => meta::division(&index.source, doc.id),
        };
        if name.is_empty() {
            continue;
        }
        let f = divisions.entry(name).or_default();
        add(f, d);
        if index.source == "cbeta" {
            if let Some((name, year)) = meta::era(doc.author) {
                let e = eras.entry(name).or_insert((year, Facet::default()));
                e.0 = e.0.min(year);
                add(&mut e.1, d);
            }
        }
    }
    let mut divisions: Vec<Facet> = divisions
        .into_iter()
        .map(|(name, f)| Facet { name, ..f })
        .collect();
    divisions.sort_by(|a, b| b.matches.cmp(&a.matches).then_with(|| a.name.cmp(&b.name)));
    let mut eras: Vec<(i32, Facet)> = eras
        .into_iter()
        .map(|(name, (y, f))| {
            (
                y,
                Facet {
                    name: name.to_string(),
                    ..f
                },
            )
        })
        .collect();
    eras.sort_by_key(|(y, _)| *y);
    (divisions, eras.into_iter().map(|e| e.1).collect())
}

fn order(index: &Index, docs: &mut Vec<Found<'_>>, order: Order, titles: &Titles) {
    match order {
        Order::Canon => docs.sort_by_key(|d| (!d.primary, d.doc)),
        Order::Matches => docs.sort_by(|a, b| b.total.cmp(&a.total).then(a.doc.cmp(&b.doc))),
        Order::Date => docs.sort_by_cached_key(|d| {
            let year = meta::year(index.author(d.doc)).unwrap_or(i32::MAX);
            (!d.primary, year, d.doc)
        }),
        Order::Relevance => {
            docs.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.doc.cmp(&b.doc)));
            if !titles.works.is_empty() {
                // 同じ作品の頁が並び続けないよう、各作品のいちばん良い頁から順に出す。
                let mut rank: HashMap<&str, usize> = HashMap::new();
                let keyed: Vec<usize> = docs
                    .iter()
                    .map(|d| {
                        let key = titles.works[d.doc as usize].key.as_str();
                        let n = rank.entry(key).or_default();
                        *n += 1;
                        *n - 1
                    })
                    .collect();
                let mut paired: Vec<(usize, Found<'_>)> =
                    keyed.into_iter().zip(std::mem::take(docs)).collect();
                paired.sort_by_key(|p| p.0);
                *docs = paired.into_iter().map(|p| p.1).collect();
            }
        }
    }
}

/// 表示する当たりを選ぶ。文をまたがない本文の当たりを先に採り、並びは本文の順に戻す。
fn choose(index: &Index, d: &Found<'_>, max: usize, phrase: bool) -> Vec<Hit> {
    if d.total <= max {
        return d.hits().collect();
    }
    let mut ranked: Vec<(i32, Hit)> = d
        .hits()
        .take(4096)
        .map(|h| {
            let span = index.span(index.span_index(h.start as usize));
            (-(weight(index, &span, &h, phrase) * 1000.0) as i32, h)
        })
        .collect();
    ranked.sort_by_key(|r| (r.0, r.1.start));
    ranked.truncate(max);
    let mut hits: Vec<Hit> = ranked.into_iter().map(|r| r.1).collect();
    hits.sort_unstable_by_key(|h| h.start);
    hits
}

/// 画面に出す一つの当たり。
#[derive(Debug, Clone, Default)]
pub struct Shown {
    pub label: String,
    pub label_end: String,
    /// 元のファイルの行番号。
    pub line_number: Option<usize>,
    /// 校勘記の異読なら、その版の名。
    pub witness: String,
    pub before: String,
    pub text: String,
    pub after: String,
    pub kind: Option<Kind>,
}

/// 当たりの前後を付けて、本文を読める形にする。
pub fn show(index: &Index, h: &Hit, context: usize) -> Shown {
    let span = index.span(index.span_index(h.start as usize));
    let reach = context * 4 + 16;
    let (start, end) = (h.start as usize, h.end as usize);
    let (mut low, mut high) = (span.start, span.end);
    if span.kind == Kind::Main && index.source != "research" {
        // 次の頁へ続く当たりは、その頁の本文も読む。
        if end > high {
            high = index.span(index.span_index(end - 1)).end;
        }
    } else {
        // 異読と注は一行ずつ、論文の書誌と本文も別のもの。隣の行をつなげて見せない。
        (low, high) = segment(index, h, &span);
    }
    let from = start.saturating_sub(reach).max(low);
    let to = (end + reach).min(high);
    let lines = index.lines(from, to);
    let mut all = String::new();
    let (mut a, mut b) = (usize::MAX, 0);
    let (mut label, mut label_end) = (String::new(), String::new());
    for l in &lines {
        if l.end <= low || l.start >= high {
            continue;
        }
        let hit = l.start < end && l.end > start;
        let ends = (all.chars().next_back(), l.text.chars().next());
        if let (Some(x), Some(y)) = ends {
            if !x.is_whitespace() && !is_cjk(x) && !is_cjk(y) && x.is_alphanumeric() {
                all.push(' ');
            }
        }
        let base = all.len();
        all.push_str(&l.text);
        if hit {
            let (x, y) = display_range(l, start, end);
            a = a.min(base + x);
            b = b.max(base + y);
            if label.is_empty() {
                label = l.label.clone();
            }
            label_end = l.label.clone();
        }
    }
    if a == usize::MAX {
        return Shown {
            kind: Some(span.kind),
            ..Shown::default()
        };
    }
    let before = clean(&all[..a]);
    let after = clean(&all[b..]);
    let (label, witness) = label.split_once('|').unwrap_or((&label, ""));
    let (label, number) = match label.split_once('#') {
        Some((l, n)) => (l, n),
        None => (label, label),
    };
    let label_end = label_end.split(['|', '#']).next().unwrap_or("");
    let tail: Vec<char> = before.chars().collect();
    let latin = !all[a..b].chars().any(is_cjk);
    Shown {
        label: label.to_string(),
        label_end: label_end.to_string(),
        line_number: number.parse().ok(),
        witness: witness.to_string(),
        before: trim_to_word(
            tail[tail.len().saturating_sub(context)..].iter().collect(),
            latin && tail.len() > context,
            true,
        ),
        text: clean(&all[a..b]),
        after: trim_to_word(
            after.chars().take(context).collect(),
            latin && after.chars().count() > context,
            false,
        ),
        kind: Some(span.kind),
    }
}

fn trim_to_word(s: String, cut: bool, front: bool) -> String {
    if !cut {
        return s;
    }
    let at = if front { s.find(' ') } else { s.rfind(' ') };
    match (at, front) {
        (Some(i), true) if i < s.len() / 2 => s[i + 1..].to_string(),
        (Some(i), false) if i > s.len() / 2 => s[..i].to_string(),
        _ => s,
    }
}

/// 照合用の印を外し、続いた空白を一つにする。
pub(super) fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            fold::SKIP_OPEN | fold::SKIP_CLOSE | fold::SEGMENT | fold::EDGE | '\u{2016}' => {}
            c if c.is_whitespace() => {
                if !out.ends_with([' ', '　']) {
                    out.push(if c == '　' { '　' } else { ' ' });
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_is_recognised_without_swallowing_plain_sentences() {
        for q in [
            "菩提心.{0,10}大悲",
            "戰馱[哩利]",
            "/五寶/",
            "是平等義.是本誓義",
            "三昧耶?究竟",
        ] {
            assert!(is_regex(q), "{q}");
        }
        for q in [
            "Thus have I heard.",
            "Who is he?",
            "護摩 智火",
            "四身|三身",
            "云何為定？",
        ] {
            assert!(!is_regex(q), "{q}");
        }
    }

    #[test]
    fn spellings_cover_nasals_and_geminates() {
        let s = spellings("saṃgha");
        assert!(s.contains(&"samgha".into()) && s.contains(&"sangha".into()));
        assert!(spellings("bodhisattva").contains(&"bodhisatva".into()));
        assert!(spellings("saJjJA").contains(&"sannna".into()) || spellings("saJjJA").len() > 1);
    }

    #[test]
    fn query_splits_words_only_when_it_should() {
        let count = |q: &str| match Query::parse(q, false).unwrap().plan {
            Plan::Terms { all, not } => (all.len(), not.len()),
            Plan::Regex(_) => (0, 0),
        };
        assert_eq!(count("護摩 智火 -如來"), (2, 1));
        assert_eq!(count("evaṃ me sutaṃ"), (1, 0));
        assert_eq!(count("\"rūpa kāya\" dharma"), (2, 0));
        assert_eq!(count("金剛薩埵 身肉色|薩埵肉色"), (1, 0));
        assert!(Query::parse("、。", false).is_err());
    }

    #[test]
    fn exact_spelling_keeps_diacritics_and_reads_devanagari() {
        assert_eq!(exact_latin("Dharma-kāyaṁ"), "dharmakāyaṃ");
        assert_eq!(exact_latin("धर्मकायं"), "dharmakāyaṃ");
    }
}
