//! 字句の似た箇所を探す。句が一字違いで当たらないときの代わりと、出典・類句の追跡に使う。
//!
//! 短い種（検索語の部分文字列）の位置を接尾辞配列から集め、近くに集まった所だけを
//! 編集距離で確かめる。

use super::fold::{fold_str, is_latin_folded, Folder};
use super::index::{Index, Kind, Span};
use super::meta::{Filter, Scope};
use rayon::prelude::*;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct Passage {
    pub doc: u32,
    pub start: u32,
    pub end: u32,
    /// 1 なら（句読点・字体を除いて）同文。
    pub similarity: f32,
    /// この箇所が検索文のどこに当たるか（畳んだ文の字の範囲）。
    pub covers: (usize, usize),
}

struct Needle {
    text: String,
    /// 各字の始まるバイト位置。末尾に全長を足す。
    at: Vec<usize>,
}

impl Needle {
    fn new(raw: &str) -> Self {
        let text = fold_str(raw);
        let mut at: Vec<usize> = text.char_indices().map(|c| c.0).collect();
        at.push(text.len());
        Self { text, at }
    }

    fn chars(&self) -> usize {
        self.at.len() - 1
    }

    /// 種を始めてよい位置。ラテン文字は語頭だけ（接尾辞配列がそこにしかない）。
    fn starts(&self) -> Vec<usize> {
        let b = self.text.as_bytes();
        (0..self.chars())
            .filter(|i| {
                let p = self.at[*i];
                b[p] >= 0x80
                    || (b[p].is_ascii_alphanumeric()
                        && (p == 0 || !b[p - 1].is_ascii_alphanumeric()))
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Seed {
    /// 検索文の中の字の範囲。
    from: usize,
    to: usize,
    p: u32,
}

/// 検索文と一致する部分を、数が `cap` 以下に絞れる長さまで伸ばしながら集める。
fn seeds(index: &Index, n: &Needle, shortest: usize, cap: usize) -> Vec<Seed> {
    let f = index.text();
    let q = n.text.as_bytes();
    // 同じ並びを繰り返す文では、同じ種を何度も集めない。
    let mut repeats: HashMap<&str, usize> = HashMap::new();
    let mut starts = n.starts();
    starts.retain(|i| {
        let to = (i + shortest).min(n.chars());
        let times = repeats.entry(&n.text[n.at[*i]..n.at[to]]).or_default();
        *times += 1;
        *times <= 8
    });
    let mut out: Vec<Seed> = starts
        .into_par_iter()
        .flat_map_iter(|i| {
            let from = n.at[i];
            let longest = index.longest(&q[from..]);
            let max = n.at.partition_point(|b| *b <= from + longest) - 1;
            let mut found = Vec::new();
            let mut to = i + shortest;
            while to <= max {
                let (lo, hi) = index.range(&n.text[from..n.at[to]]);
                if hi - lo <= cap {
                    for k in lo..hi {
                        let p = index.sa(k);
                        // 種より先も一致していれば、そこまでを一つの種とする。
                        let same = f[p..]
                            .iter()
                            .zip(&q[from..])
                            .take_while(|(a, b)| a == b)
                            .count();
                        let end = n.at.partition_point(|b| *b <= from + same) - 1;
                        found.push(Seed {
                            from: i,
                            to: end,
                            p: p as u32,
                        });
                    }
                    break;
                }
                to += 1;
            }
            found
        })
        .collect();
    out.par_sort_unstable_by_key(|s| (s.p, s.from));
    out
}

/// 近くに集まった種をまとめ、検索文をどれだけ覆うかを数える。
fn clusters(index: &Index, n: &Needle, seeds: &[Seed], least: f32) -> Vec<Passage> {
    let reach = (n.text.len() * 3 / 2).max(24) as u32;
    let total = n.chars() as f32;
    let mut out: Vec<Passage> = Vec::new();
    let mut i = 0;
    let mut covered = vec![false; n.chars()];
    while i < seeds.len() {
        let span = index.span(index.span_index(seeds[i].p as usize));
        // 検索文の頭から順に当たる種で始め、窓の終わりまでに覆う字数を数える。
        let base = seeds[i].p.saturating_sub(n.at[seeds[i].from] as u32);
        let limit = (base + reach).min(span.end as u32);
        covered.iter_mut().for_each(|c| *c = false);
        let mut j = i;
        let (mut a, mut b) = (usize::MAX, 0);
        let mut end = seeds[i].p;
        while j < seeds.len() && seeds[j].p < limit {
            let s = seeds[j];
            covered[s.from..s.to].iter_mut().for_each(|c| *c = true);
            a = a.min(s.from);
            b = b.max(s.to);
            end = end.max(s.p + (n.at[s.to] - n.at[s.from]) as u32);
            j += 1;
        }
        let coverage = covered.iter().filter(|c| **c).count() as f32 / total;
        if coverage >= least {
            out.push(Passage {
                doc: span.doc,
                start: seeds[i].p,
                end: end.min(span.end as u32),
                similarity: coverage,
                covers: (a, b),
            });
            // 同じ所を二度数えないよう、次の窓は覆った所の先から始める。
            while i < j && seeds[i].p < end {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

/// 検索文の全体を、窓の中のどこかに合わせたときの編集距離（半点単位）と、その範囲。
fn align(q: &[char], window: &[(char, u32)]) -> (u32, usize, usize) {
    // 送り仮名や読み添えの有無は、字の違いより軽く数える。
    let gap = |c: char| {
        if matches!(c as u32, 0x30a0..=0x30ff) {
            1u32
        } else {
            2
        }
    };
    let mut row: Vec<(u32, usize)> = Vec::with_capacity(q.len() + 1);
    let mut acc = 0;
    row.push((0, 0));
    for c in q {
        acc += gap(*c);
        row.push((acc, 0));
    }
    let mut best = (row[q.len()].0, 0, 0);
    for (j, (w, _)) in window.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = (0, j + 1);
        for i in 1..=q.len() {
            let differs = match (q[i - 1], *w) {
                (a, b) if a == b => 0,
                ('〓', _) | (_, '〓') => 1,
                _ => 2,
            };
            let up = row[i];
            let choice = [
                (diagonal.0 + differs, diagonal.1),
                (up.0 + gap(*w), up.1),
                (row[i - 1].0 + gap(q[i - 1]), row[i - 1].1),
            ]
            .into_iter()
            .min_by_key(|c| c.0)
            .unwrap_or(diagonal);
            diagonal = up;
            row[i] = choice;
        }
        let d = row[q.len()];
        if d.0 < best.0 {
            best = (d.0, d.1, j + 1);
        }
    }
    best
}

fn refine(index: &Index, n: &Needle, q: &[char], p: &Passage) -> Passage {
    let span: Span = index.span(index.span_index(p.start as usize));
    let margin = n.text.len() / 2 + 12;
    let head = n.at[p.covers.0];
    let from = (p.start as usize)
        .saturating_sub(head + margin)
        .max(span.start);
    let to = (p.start as usize + n.text.len() + margin).min(span.end);
    let from = index.char_start(from);
    let text = index.slice(from, to);
    let mut at = from;
    let window: Vec<(char, u32)> = text
        .chars()
        .map(|c| {
            let here = at as u32;
            at += c.len_utf8();
            (c, here)
        })
        .collect();
    let (distance, a, b) = align(q, &window);
    if b <= a {
        return p.clone();
    }
    let last = window[b - 1];
    Passage {
        start: window[a].1,
        end: last.1 + last.0.len_utf8() as u32,
        similarity: 1.0 - distance as f32 / (2.0 * q.len() as f32),
        ..p.clone()
    }
}

/// 句読点と字体を除いて同文の、本文の箇所。文献ごとに初めの一つを、叢書の順に返す。
pub fn exact(index: &Index, raw: &str, limit: usize) -> Vec<Passage> {
    let latin = fold_str(raw).starts_with(is_latin_folded);
    exact_in(index, raw, &Scope::default(), if latin { 12 } else { 5 })
        .take(limit)
        .collect()
}

/// `exact` と同じ。範囲を限るので、`least` で短い句も探せる。
pub fn exact_in<'a>(
    index: &'a Index,
    raw: &str,
    scope: &'a Scope,
    least: usize,
) -> impl Iterator<Item = Passage> + 'a {
    let q = fold_str(raw);
    let count = q.chars().count();
    let found = if count < least {
        Vec::new()
    } else {
        index.positions(&q)
    };
    let mut seen = std::collections::HashSet::new();
    let mut filter = Filter::new(index, scope);
    let length = q.len() as u32;
    found
        .into_iter()
        .map(|start| (start, index.span(index.span_index(start as usize))))
        .filter(move |(start, span)| {
            span.kind == Kind::Main
                && !seen.contains(&span.doc)
                && filter.accepts(span.doc, *start, start + length)
                && seen.insert(span.doc)
        })
        .map(move |(start, span)| Passage {
            doc: span.doc,
            start,
            end: start + length,
            similarity: 1.0,
            covers: (0, count),
        })
}

/// 句の近似検索。似ている順に、文献ごとの最も近い箇所を返す。
pub fn similar(index: &Index, raw: &str, scope: &Scope, limit: usize, least: f32) -> Vec<Passage> {
    let n = Needle::new(raw);
    let latin = n.text.starts_with(is_latin_folded);
    if n.chars() < if latin { 12 } else { 5 } || n.chars() > 400 {
        return Vec::new();
    }
    let shortest = match (latin, n.chars()) {
        (true, _) => 5,
        (_, ..=12) => 2,
        (_, ..=40) => 3,
        _ => 5,
    };
    let found = seeds(index, &n, shortest, 20_000);
    let mut spots = clusters(index, &n, &found, 0.45);
    let mut filter = Filter::new(index, scope);
    spots.retain(|p| filter.accepts(p.doc, p.start, p.end));
    spots.sort_by(|a, b| b.similarity.total_cmp(&a.similarity));
    spots.truncate(4000);
    let q: Vec<char> = n.text.chars().collect();
    let mut refined: Vec<Passage> = spots
        .par_iter()
        .map(|p| refine(index, &n, &q, p))
        .filter(|p| p.similarity >= least)
        .collect();
    refined.sort_by(|a, b| {
        b.similarity
            .total_cmp(&a.similarity)
            .then(a.start.cmp(&b.start))
    });
    let mut seen = std::collections::HashSet::new();
    refined.retain(|p| seen.insert(p.doc));
    refined.truncate(limit);
    refined
}

/// 文章の出典・類句を探す。文献ごとに、最も長く重なる箇所を返す。
///
/// `similarity` は、検索文のうちその箇所で言い当てられる字の割合。
pub fn trace(index: &Index, raw: &str, scope: &Scope, limit: usize) -> Vec<Passage> {
    let n = Needle::new(raw);
    let latin = n.text.starts_with(is_latin_folded);
    let count = n.chars();
    if count < if latin { 12 } else { 4 } {
        return Vec::new();
    }
    let shortest = match (latin, count) {
        (true, _) => 8,
        (_, ..=12) => 3,
        (_, ..=40) => 4,
        _ => 5,
    };
    // 長い文章では、種を長めに取って数を抑える。
    let cap = (4_000_000 / count).clamp(200, 4_000);
    let found = seeds(index, &n, shortest, cap);
    // 長い文章は、その一部だけを引く文献も出典になり得る。
    let least = (8.0 / count as f32).clamp(0.02, 0.45);
    let mut spots = clusters(index, &n, &found, least);
    spots.sort_by(|a, b| {
        b.similarity
            .total_cmp(&a.similarity)
            .then(a.start.cmp(&b.start))
    });
    let mut seen = std::collections::HashSet::new();
    let mut filter = Filter::new(index, scope);
    spots.retain(|p| {
        !seen.contains(&p.doc) && filter.accepts(p.doc, p.start, p.end) && seen.insert(p.doc)
    });
    spots.truncate(limit);
    spots
}

/// 検索文の中で、本文に実在するひと続きの部分と、その件数。長い順。
pub fn attested_parts(index: &Index, raw: &str, least: usize) -> Vec<(String, usize)> {
    let n = Needle::new(raw);
    let q = n.text.as_bytes();
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut reached = 0;
    for i in n.starts() {
        let end = n.at[i] + index.longest(&q[n.at[i]..]);
        let to = n.at.partition_point(|b| *b <= end) - 1;
        if to > reached && to - i >= least {
            let part = n.text[n.at[i]..n.at[to]].trim().to_string();
            let (lo, hi) = index.range(&part);
            out.push((part, hi - lo));
            reached = to;
        }
    }
    out.sort_by_key(|p| std::cmp::Reverse(p.0.chars().count()));
    out
}

/// 畳んだ文の字の範囲を、もとの文の部分に戻す。
pub fn original_part(raw: &str, range: (usize, usize)) -> String {
    let mut folder = Folder::default();
    let mut count = 0usize;
    let mut out = String::new();
    for c in raw.chars() {
        let before = count;
        if c == '\n' {
            folder.newline(&mut |e| count += 1 + usize::from(e.space));
        } else {
            folder.push(c, &mut |e| count += 1 + usize::from(e.space));
        }
        let shown = if count > before { count - 1 } else { count };
        if shown >= range.0 && (count > before || !out.is_empty()) && shown < range.1 {
            out.push(c);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_finds_the_closest_stretch() {
        let q: Vec<char> = "應無所住而生其心".chars().collect();
        let w: Vec<(char, u32)> = "不應住法應無住而生其心云云"
            .chars()
            .enumerate()
            .map(|(i, c)| (c, i as u32))
            .collect();
        let (d, a, b) = align(&q, &w);
        assert_eq!((d, a, b), (2, 4, 11));
    }

    #[test]
    fn kana_differences_cost_less_than_kanji() {
        let q: Vec<char> = "六大無礙ニシテ常".chars().collect();
        let w = |s: &str| {
            s.chars()
                .enumerate()
                .map(|(i, c)| (c, i as u32))
                .collect::<Vec<_>>()
        };
        assert_eq!(align(&q, &w("六大無礙常")).0, 3);
        assert_eq!(align(&q, &w("六大無礙ニシテ〓")).0, 1);
    }

    #[test]
    fn parts_map_back_to_the_original_text() {
        assert_eq!(original_part("應無所住，而生其心。", (4, 8)), "而生其心");
        assert_eq!(original_part("evaṃ me sutaṃ", (0, 4)), "evaṃ");
    }
}
