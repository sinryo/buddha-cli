//! 各コーパスの XML / テキストから、索引に入れる本文を取り出す。
//!
//! 一つの文献は、本文（`main`）、割注（`notes`）、校勘記の異読（`variants`）に分ける。
//! 異読は、前後の本文を付けた短い行にするので、他の版の字句でもそのまま句として引ける。

use super::fold::{EDGE, SEGMENT, SKIP_CLOSE, SKIP_OPEN};
use crate::print_corpus::PrintCorpus;
use crate::{extract_shinzen_lines, ShinzenLine};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    /// CBETA は頁・段・行と XML の行番号（`0749c22#1214`）、それ以外は行番号。
    /// 異読は `|` の後に版の名。
    pub label: String,
    pub text: String,
    /// 前の行と句としてつながらない。
    pub segment: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Extracted {
    pub title: String,
    pub author: String,
    pub main: Vec<Line>,
    pub notes: Vec<Line>,
    pub variants: Vec<Line>,
    /// 短い割注を、前後の本文とつないだ行。
    pub joined: Vec<Line>,
}

const VARIANT_CONTEXT: usize = 12;
/// これより短い割注は、前後の本文と続けて読まれることがある（`此上過佛剎〔至〕名娑婆`）。
const SHORT_NOTE: usize = 12;

/// 本文の `from..to` を `reading` に置き換えて、前後の本文を添える。
fn in_context(
    chars: impl Fn(std::ops::Range<usize>) -> String,
    len: usize,
    (from, to): (usize, usize),
    (open, reading, close): (char, &str, char),
) -> String {
    let before = chars(from.saturating_sub(VARIANT_CONTEXT)..from);
    let after = chars(to..(to + VARIANT_CONTEXT).min(len));
    if after.is_empty() {
        return format!("{before}{open}{reading}{close}");
    }
    format!("{before}{EDGE}{open}{reading}{EDGE}{close}{after}")
}

/// 真言の読み方の注（二合・引・去聲）。前後と続けて読むものではない。
fn is_phonetic(note: &str) -> bool {
    note.chars().all(|c| {
        c.is_whitespace()
            || "〇一二三四五六七八九十合引上去平入聲反切句呼同下重急長短輕音".contains(c)
    })
}

fn decode_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let n = name.strip_prefix('#')?;
            let cp = match n.strip_prefix(['x', 'X']) {
                Some(h) => u32::from_str_radix(h, 16).ok()?,
                None => n.parse().ok()?,
            };
            char::from_u32(cp)?
        }
    })
}

fn push_text(out: &mut String, raw: &str) {
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        match rest
            .find(';')
            .filter(|n| *n <= 10)
            .and_then(|n| decode_entity(&rest[..n]).map(|c| (n, c)))
        {
            Some((n, c)) => {
                out.push(c);
                rest = &rest[n + 1..];
            }
            None => out.push('&'),
        }
    }
    out.push_str(rest);
}

/// タグの中の属性値。引用符つきの `name="値"` だけを読む。
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(i) = tag[from..].find(name).map(|i| i + from) {
        let before = tag[..i].chars().next_back();
        let after = &tag[i + name.len()..];
        if before.is_some_and(char::is_whitespace) {
            if let Some(v) = after.trim_start().strip_prefix('=') {
                let v = v.trim_start();
                let q = v.chars().next()?;
                if q == '"' || q == '\'' {
                    let v = &v[1..];
                    return v.find(q).map(|e| &v[..e]);
                }
            }
        }
        from = i + name.len();
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Open,
    Close,
    Empty,
}

enum Token<'a> {
    Text(&'a str),
    Tag {
        kind: TagKind,
        name: &'a str,
        raw: &'a str,
    },
}

/// 整形式を求めない、速い読み取り。コメントと処理命令は飛ばす。
struct Tokens<'a> {
    xml: &'a str,
    pos: usize,
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Token<'a>;
    fn next(&mut self) -> Option<Token<'a>> {
        let bytes = self.xml.as_bytes();
        while self.pos < bytes.len() {
            if bytes[self.pos] != b'<' {
                let end =
                    memchr::memchr(b'<', &bytes[self.pos..]).map_or(bytes.len(), |i| self.pos + i);
                let t = &self.xml[self.pos..end];
                self.pos = end;
                return Some(Token::Text(t));
            }
            let rest = &self.xml[self.pos..];
            if rest.starts_with("<!--") {
                self.pos += rest.find("-->").map_or(rest.len(), |i| i + 3);
                continue;
            }
            if rest.starts_with("<![CDATA[") {
                let end = rest.find("]]>").unwrap_or(rest.len());
                let t = &rest[9.min(end)..end];
                self.pos += (end + 3).min(rest.len());
                return Some(Token::Text(t));
            }
            // 途中で切れたファイルの、閉じていないタグは捨てる。
            let Some(end) = memchr::memchr(b'>', rest.as_bytes()) else {
                self.pos = bytes.len();
                return None;
            };
            let inner = &rest[1..end.max(1)];
            self.pos += end + 1;
            if inner.starts_with(['?', '!']) {
                continue;
            }
            let (kind, body) = if let Some(b) = inner.strip_prefix('/') {
                (TagKind::Close, b)
            } else if let Some(b) = inner.strip_suffix('/') {
                (TagKind::Empty, b)
            } else {
                (TagKind::Open, inner)
            };
            let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
            let name = &body[..name_end];
            return Some(Token::Tag {
                kind,
                name: name.rsplit(':').next().unwrap_or(name),
                raw: body,
            });
        }
        None
    }
}

fn tokens(xml: &str) -> Tokens<'_> {
    Tokens { xml, pos: 0 }
}

fn first_text(xml: &str, open: &str, close: &str) -> Option<String> {
    let i = xml.find(open)?;
    let rest = &xml[i..];
    let s = &rest[rest.find('>')? + 1..];
    let mut out = String::new();
    for t in tokens(&s[..s.find(close)?]) {
        if let Token::Text(t) = t {
            push_text(&mut out, t);
        }
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (!out.is_empty()).then_some(out)
}

fn header_end(xml: &str) -> usize {
    xml.find("</teiHeader>").unwrap_or(0)
}

pub fn cbeta(xml: &str, stem: &str) -> Extracted {
    let split = header_end(xml);
    let (header, rest) = xml.split_at(split);
    let mut out = Extracted {
        title: first_text(header, "<title level=\"m\"", "</title>")
            .or_else(|| first_text(header, "<title", "</title>"))
            .unwrap_or_else(|| stem.to_string()),
        author: first_text(header, "<author", "</author>").unwrap_or_default(),
        ..Extracted::default()
    };
    let gaiji: HashMap<String, String> = if rest.contains("<g ref") {
        crate::cbeta_gaiji_map_fast(xml)
    } else {
        HashMap::new()
    };
    let mut witnesses: HashMap<&str, String> = HashMap::new();
    let mut in_witness = None;
    for t in tokens(header) {
        match t {
            Token::Tag { kind, name, raw } if name == "witness" => {
                in_witness = (kind == TagKind::Open)
                    .then(|| attr(raw, "xml:id"))
                    .flatten()
            }
            Token::Text(t) => {
                if let Some(id) = in_witness {
                    witnesses.entry(id).or_default().push_str(t.trim());
                }
            }
            _ => {}
        }
    }
    // 卍續藏などは、別の版の行（`<lb ed="R033">`）も併せて持つ。ファイル名の蔵だけを使う。
    let canon: String = stem
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    let mut body = Body::default();
    let mut skip = 0usize;
    let mut skip_name = "";
    let mut note = 0usize;
    let mut gaiji_depth = 0usize;
    let mut in_body = false;
    let mut back = Vec::new();
    let mut toks = tokens(rest);
    let mut number = header.bytes().filter(|b| *b == b'\n').count() + 1;
    let mut last = 0usize;
    while let Some(t) = toks.next() {
        let from = std::mem::replace(&mut last, toks.pos);
        let here = number;
        number += memchr::memchr_iter(b'\n', &rest.as_bytes()[from..toks.pos]).count();
        match t {
            Token::Text(t) => {
                if !in_body || skip > 0 || gaiji_depth > 0 {
                    continue;
                }
                body.text(t, note > 0);
            }
            Token::Tag { kind, name, raw } => {
                if name == "body" {
                    in_body = kind == TagKind::Open;
                    continue;
                }
                if name == "back" && kind == TagKind::Open {
                    back.push(toks.pos);
                    break;
                }
                if !in_body {
                    continue;
                }
                if skip > 0 {
                    if name == skip_name {
                        match kind {
                            TagKind::Open => skip += 1,
                            TagKind::Close => skip -= 1,
                            TagKind::Empty => {}
                        }
                    }
                    continue;
                }
                if name == "lb" {
                    if kind != TagKind::Close
                        && attr(raw, "ed").is_none_or(|e| e == canon || canon.is_empty())
                    {
                        body.line(&format!("{}#{here}", attr(raw, "n").unwrap_or("")));
                    }
                    continue;
                }
                match (name, kind) {
                    ("anchor", TagKind::Empty | TagKind::Open) => {
                        if let Some(id) = attr(raw, "xml:id") {
                            if ["beg", "end", "nkr_note"].iter().any(|p| id.starts_with(p)) {
                                body.anchors.insert(id.to_string(), body.chars.len());
                            }
                        }
                    }
                    ("mulu" | "rdg" | "sic", TagKind::Open) => {
                        skip = 1;
                        skip_name = name;
                    }
                    ("note", TagKind::Open) => {
                        let inline = attr(raw, "place")
                            .is_some_and(|p| p.starts_with("inline") || p == "interlinear");
                        if note == 0 && !inline {
                            skip = 1;
                            skip_name = "note";
                        } else {
                            if note == 0 {
                                body.open_note();
                            }
                            note += 1;
                        }
                    }
                    ("note", TagKind::Close) if note > 0 => {
                        note -= 1;
                        if note == 0 {
                            body.close_note();
                        }
                    }
                    ("g", TagKind::Open | TagKind::Empty) => {
                        if let Some(v) =
                            attr(raw, "ref").and_then(|r| gaiji.get(r.trim_start_matches('#')))
                        {
                            // 中身に字がある `<g>` は中身を使い、ないときだけ外字表から補う。
                            let has_text =
                                kind == TagKind::Open && !toks.xml[toks.pos..].starts_with("</");
                            if !has_text {
                                body.text(v, note > 0);
                            }
                        }
                        gaiji_depth = 0;
                    }
                    ("p" | "head" | "lg" | "div" | "juan" | "item" | "byline", _) => {
                        body.paragraph()
                    }
                    ("l" | "caesura" | "cell" | "t", TagKind::Close | TagKind::Empty) => body.gap(),
                    ("space", _) => body.gap(),
                    _ => {}
                }
            }
        }
    }
    body.finish();
    if let Some(from) = back.first() {
        body.apparatus(&rest[*from..], number, &witnesses, &gaiji);
    }
    out.joined = body.joined();
    out.main = body.main;
    out.notes = body.notes;
    out.variants = body.variants;
    out
}

#[derive(Default)]
struct Body {
    main: Vec<Line>,
    notes: Vec<Line>,
    variants: Vec<Line>,
    label: String,
    cur: String,
    note: String,
    note_open: bool,
    note_segment: bool,
    /// 開いている割注の、`notes` の中の初めの番号。
    note_first: usize,
    /// 短い割注と、本文の中の位置。
    short: Vec<(usize, Line)>,
    /// 本文の全字（割注を除く）と、それぞれの行の番号。異読の前後を切り出すために使う。
    chars: Vec<(char, u32)>,
    anchors: HashMap<String, usize>,
}

impl Body {
    fn text(&mut self, raw: &str, in_note: bool) {
        if raw.bytes().all(|b| b.is_ascii_whitespace()) {
            if !raw.contains('\n') && !raw.is_empty() {
                (if in_note {
                    &mut self.note
                } else {
                    &mut self.cur
                })
                .push(' ');
            }
            return;
        }
        let mut t = String::with_capacity(raw.len());
        push_text(&mut t, raw);
        let line = self.main.len() as u32;
        for c in t.chars().filter(|c| *c != '\n' && *c != '\r' && *c != '\t') {
            if in_note {
                self.note.push(c);
            } else {
                self.chars.push((c, line));
            }
            self.cur.push(c);
        }
    }

    fn flush_note_line(&mut self) {
        let text = std::mem::take(&mut self.note);
        if !text.trim().is_empty() {
            self.notes.push(Line {
                label: self.label.clone(),
                text,
                segment: std::mem::take(&mut self.note_segment),
            });
        }
    }

    fn line(&mut self, label: &str) {
        if self.note_open {
            self.flush_note_line();
            self.cur.push(SKIP_CLOSE);
        }
        let text = std::mem::take(&mut self.cur);
        if !text.trim().is_empty() || !self.label.is_empty() {
            let segment = self.main.is_empty();
            self.main.push(Line {
                label: self.label.clone(),
                text,
                segment,
            });
        }
        self.label = label.to_string();
        if self.note_open {
            self.cur.push(SKIP_OPEN);
        }
    }

    fn open_note(&mut self) {
        self.note_open = true;
        self.note_segment = true;
        self.note_first = self.notes.len();
        self.cur.push(SKIP_OPEN);
        self.cur.push('（');
    }

    fn close_note(&mut self) {
        self.flush_note_line();
        self.note_open = false;
        self.cur.push('）');
        self.cur.push(SKIP_CLOSE);
        let one = self.notes.len() == self.note_first + 1;
        if let Some(n) = self
            .notes
            .pop_if(|n| one && n.text.chars().count() <= SHORT_NOTE && !is_phonetic(&n.text))
        {
            self.short.push((self.chars.len(), n));
        }
    }

    fn slice(&self, r: std::ops::Range<usize>) -> String {
        self.chars[r].iter().map(|c| c.0).collect()
    }

    fn joined(&mut self) -> Vec<Line> {
        std::mem::take(&mut self.short)
            .into_iter()
            .map(|(at, n)| Line {
                text: in_context(
                    |r| self.slice(r),
                    self.chars.len(),
                    (at, at),
                    ('（', &n.text, '）'),
                ),
                ..n
            })
            .collect()
    }

    /// 段落の境目。句としてはつながるが、文の切れ目として印を残す。
    fn paragraph(&mut self) {
        if self.cur.chars().any(|c| !c.is_whitespace()) && !self.cur.ends_with('。') {
            self.cur.push('\u{2016}');
        }
    }

    fn gap(&mut self) {
        if !self.cur.is_empty() && !self.cur.ends_with('　') {
            self.cur.push('　');
        }
    }

    fn finish(&mut self) {
        self.line("");
        self.main
            .retain(|l| !l.label.is_empty() || !l.text.trim().is_empty());
        for l in &mut self.main {
            // 画面に出さない段落の印は、行末のものだけ残せば足りる。
            while l.text.starts_with('\u{2016}') {
                l.text.remove(0);
            }
        }
    }

    fn apparatus(
        &mut self,
        back: &str,
        mut number: usize,
        witnesses: &HashMap<&str, String>,
        gaiji: &HashMap<String, String>,
    ) {
        let mut span: Option<(usize, usize)> = None;
        let mut depth = 0usize;
        let mut rdg: Option<(String, String)> = None;
        let mut note = 0usize;
        // 脚注（底本と CBETA の注）。いま読んでいる注の札・番号・本文。
        let mut foot: Option<(String, &str, String)> = None;
        let mut last_foot: (&str, String) = ("", String::new());
        let mut toks = tokens(back);
        let mut last = 0usize;
        while let Some(t) = toks.next() {
            let from = std::mem::replace(&mut last, toks.pos);
            let here = number;
            number += memchr::memchr_iter(b'\n', &back.as_bytes()[from..toks.pos]).count();
            match t {
                Token::Text(t) => {
                    if let Some((_, _, text)) = foot.as_mut() {
                        push_text(text, t.trim_matches(['\n', '\r']));
                    } else if note == 0 {
                        if let Some((_, text)) = rdg.as_mut() {
                            push_text(text, t.trim());
                        }
                    }
                }
                Token::Tag { kind, name, raw } => match (name, kind) {
                    ("note", TagKind::Open) => {
                        note += 1;
                        if let Some((_, _, text)) = foot.as_mut() {
                            text.push('（');
                        } else if note == 1
                            && depth == 0
                            && attr(raw, "type").is_some_and(|t| !t.starts_with("cf"))
                        {
                            let line = attr(raw, "target")
                                .and_then(|t| self.anchors.get(t.trim_start_matches('#')))
                                .and_then(|at| self.chars.get(*at).or_else(|| self.chars.last()))
                                .and_then(|c| self.main.get(c.1 as usize));
                            let lb = line.and_then(|l| l.label.split('#').next()).unwrap_or("");
                            foot = Some((
                                format!("{lb}#{here}"),
                                attr(raw, "n").unwrap_or(""),
                                String::new(),
                            ));
                        }
                    }
                    ("note", TagKind::Close) => {
                        note = note.saturating_sub(1);
                        if note > 0 {
                            if let Some((_, _, text)) = foot.as_mut() {
                                text.push('）');
                            }
                        } else if let Some((label, n, text)) = foot.take() {
                            // 底本の注（orig）と、それを整えた注（mod）が同じなら一つでよい。
                            let same = last_foot.0 == n && last_foot.1 == text;
                            if !same && !is_collation(&text) {
                                self.notes.push(Line {
                                    label,
                                    text: text.clone(),
                                    segment: true,
                                });
                            }
                            last_foot = (n, text);
                        }
                    }
                    ("g", TagKind::Empty) if foot.is_some() => {
                        if let (Some((_, _, text)), Some(v)) = (
                            foot.as_mut(),
                            attr(raw, "ref").and_then(|r| gaiji.get(r.trim_start_matches('#'))),
                        ) {
                            text.push_str(v);
                        }
                    }
                    ("app", TagKind::Open) => {
                        depth += 1;
                        if depth == 1 {
                            let at = |n: &str| {
                                attr(raw, n)
                                    .and_then(|v| self.anchors.get(v.trim_start_matches('#')))
                                    .copied()
                            };
                            span = at("from").map(|a| (a, at("to").unwrap_or(a).max(a)));
                        }
                    }
                    ("app", TagKind::Close) => depth = depth.saturating_sub(1),
                    // 入れ子の `<app>` は外側と同じ箇所の版ごとの内訳なので、外側だけを読む。
                    ("rdg", TagKind::Open) if depth == 1 => {
                        let wit = attr(raw, "wit")
                            .unwrap_or("")
                            .split_whitespace()
                            .filter_map(|w| witnesses.get(w.trim_start_matches('#')))
                            .map(String::as_str)
                            .collect::<String>();
                        rdg = Some((wit, String::new()));
                    }
                    ("g", TagKind::Empty) => {
                        if let (Some((_, text)), Some(v)) = (
                            rdg.as_mut(),
                            attr(raw, "ref").and_then(|r| gaiji.get(r.trim_start_matches('#'))),
                        ) {
                            text.push_str(v);
                        }
                    }
                    ("rdg", TagKind::Close) if depth == 1 => {
                        if let (Some((wit, text)), Some((a, b))) = (rdg.take(), span) {
                            self.variant(a, b, &text, &wit);
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    fn variant(&mut self, from: usize, to: usize, reading: &str, witness: &str) {
        let (from, to) = (from.min(self.chars.len()), to.min(self.chars.len()));
        let is_same = self.chars[from..to].iter().map(|c| c.0).eq(reading.chars());
        // 章がまるごと別本に差し替わる長い異読は、前後を付けずそのまま入れる。
        if is_same || to - from > 400 {
            return;
        }
        let line = self
            .chars
            .get(from)
            .or_else(|| self.chars.last())
            .map_or(0, |c| c.1);
        let label = self.main.get(line as usize).map_or("", |l| &l.label);
        let line = Line {
            label: format!("{label}|{witness}"),
            text: in_context(
                |r| self.slice(r),
                self.chars.len(),
                (from, to),
                ('〔', reading, '〕'),
            ),
            segment: true,
        };
        self.variants.push(line);
    }
}

/// 版ごとの字の違いだけを記した注（`趣＝起【宮】`）。異読として別に入れるので、注には入れない。
fn is_collation(note: &str) -> bool {
    // 初めの【】は見出しの語（`【十萬億】阿彌陀經云…`）なので、版の名とは見ない。
    let body = note.strip_prefix('【').unwrap_or(note);
    let signs = ['【', '＝', '＋'].iter().any(|c| body.contains(*c))
        || body.contains('〔') && body.contains('－');
    note.trim().is_empty() || signs && note.chars().count() <= 40
}

/// 梵語・パーリ語・英語などの TEI。行番号は元のファイルの行に合わせる。
pub fn tei(xml: &str, stem: &str) -> Extracted {
    let split = header_end(xml);
    let (header, rest) = xml.split_at(split);
    let mut out = Extracted {
        title: first_text(header, "<title", "</title>").unwrap_or_else(|| stem.to_string()),
        author: first_text(header, "<author", "</author>").unwrap_or_default(),
        ..Extracted::default()
    };
    out.notes = header_names(header);
    let mut line = header.bytes().filter(|b| *b == b'\n').count() + 1;
    let mut cur = String::new();
    let mut note = String::new();
    let mut notes = 0usize;
    let mut note_segment = false;
    let mut start_line = line;
    // 序・解題（front）と用語集・注（back）も引けるよう、`<text>` の全体を読む。
    let has_text = rest.contains("<text");
    let mut in_body = !has_text;
    let mut toks = tokens(rest);
    let mut last = 0usize;
    let push = |v: &mut Vec<Line>, text: &mut String, n: usize, segment: bool| {
        let t = std::mem::take(text);
        if !t.trim().is_empty() {
            v.push(Line {
                label: n.to_string(),
                text: t,
                segment,
            });
            return true;
        }
        false
    };
    while let Some(t) = toks.next() {
        let from = std::mem::replace(&mut last, toks.pos);
        match t {
            Token::Text(t) => {
                for (i, part) in t.split('\n').enumerate() {
                    if i > 0 {
                        if in_body {
                            let first = out.main.is_empty();
                            push(&mut out.main, &mut cur, line, first);
                            if notes > 0 && push(&mut out.notes, &mut note, line, note_segment) {
                                note_segment = false;
                            }
                        }
                        line += 1;
                        start_line = line;
                    }
                    if in_body {
                        push_text(
                            if notes > 0 { &mut note } else { &mut cur },
                            part.trim_end_matches('\r'),
                        );
                    }
                }
            }
            Token::Tag { kind, name, .. } => {
                match (name, kind) {
                    ("text", TagKind::Open) => in_body = true,
                    ("text", TagKind::Close) => {
                        in_body = false;
                        let first = out.main.is_empty();
                        push(&mut out.main, &mut cur, line, first);
                    }
                    ("teiHeader" | "facsimile", TagKind::Open) if !has_text => in_body = false,
                    ("teiHeader" | "facsimile", TagKind::Close) if !has_text => in_body = true,
                    ("note" | "gloss", TagKind::Open) => {
                        if notes == 0 {
                            note_segment = true;
                        }
                        notes += 1;
                    }
                    ("note" | "gloss", TagKind::Close) if notes > 0 => {
                        notes -= 1;
                        if notes == 0 {
                            push(&mut out.notes, &mut note, start_line, note_segment);
                        }
                    }
                    ("p" | "l" | "lg" | "head" | "div" | "ab" | "item" | "q", TagKind::Close) => {
                        if notes > 0 {
                            note.push(' ');
                        } else if !cur.trim().is_empty() {
                            cur.push_str(" ‖");
                        }
                    }
                    ("lb" | "pb" | "cell" | "br" | "td" | "term", _) => {
                        (if notes > 0 { &mut note } else { &mut cur }).push(' ');
                    }
                    _ => {}
                }
                line += rest[from..toks.pos].bytes().filter(|b| *b == b'\n').count();
            }
        }
    }
    let first = out.main.is_empty();
    push(&mut out.main, &mut cur, line, first);
    push(&mut out.notes, &mut note, line, true);
    out
}

/// ヘッダーに書かれた題名（別名・各国語名）と、著者・訳者の名。
fn header_names(header: &str) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    let mut open: Option<(&str, usize, String)> = None;
    let mut toks = tokens(header);
    let (mut last, mut line) = (0usize, 1usize);
    while let Some(t) = toks.next() {
        let from = std::mem::replace(&mut last, toks.pos);
        let here = line;
        line += memchr::memchr_iter(b'\n', &header.as_bytes()[from..toks.pos]).count();
        match t {
            Token::Text(t) => {
                if let Some((_, _, text)) = open.as_mut() {
                    push_text(text, t);
                }
            }
            Token::Tag { kind, name, raw } => match kind {
                TagKind::Open if open.is_none() => {
                    let wanted = matches!(name, "title" | "author" | "editor")
                        || name == "note" && attr(raw, "type") == Some("title");
                    open = wanted.then(|| (name, here, String::new()));
                }
                TagKind::Close if open.as_ref().is_some_and(|o| o.0 == name) => {
                    let (_, at, text) = open.take().unwrap_or_default();
                    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !text.is_empty() && !out.iter().any(|l| l.text == text) {
                        out.push(Line {
                            label: at.to_string(),
                            text,
                            segment: true,
                        });
                    }
                }
                _ => {}
            },
        }
    }
    out
}

/// パーリ三蔵。蔵と書名は `<p rend="nikaya">` と `<p rend="book">` にある。
pub fn tipitaka(xml: &str, stem: &str) -> Extracted {
    let mut out = tei(xml, stem);
    let named: Vec<String> = ["nikaya", "book"]
        .iter()
        .filter_map(|r| first_text(xml, &format!("<p rend=\"{r}\""), "</p>"))
        .collect();
    if !named.is_empty() {
        out.title = named.join(" · ");
    }
    out
}

/// ふつうのテキスト。`# 題名` か最初の行を題名の手がかりにする。
pub fn plain(text: &str, stem: &str) -> Extracted {
    let title = text
        .lines()
        .take(12)
        .find_map(|l| {
            let t = l.trim();
            t.starts_with('#')
                .then(|| t.trim_start_matches('#').trim().to_string())
        })
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| stem.to_string());
    let author = text
        .lines()
        .take(12)
        .find_map(|l| {
            l.trim()
                .strip_prefix("author:")
                .map(|a| a.trim().to_string())
        })
        .unwrap_or_default();
    // 経典の「唐 善無畏譯」に合わせ、論文は刊行年を頭に置く。
    let article = crate::article::Article::parse(text);
    let author = match article.as_ref().and_then(|a| a.year()) {
        Some(year) => format!("{year} {author}"),
        None => author,
    };
    let header = text.lines().position(str::is_empty).unwrap_or(0);
    let mut body_begins = false;
    let mut main: Vec<Line> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .filter(|(_, l)| article.is_none() || !crate::article::is_apparatus(l))
        .map(|(i, l)| Line {
            label: (i + 1).to_string(),
            text: l
                .trim_end()
                .trim_start_matches(if article.is_some() && i == 0 {
                    "# "
                } else {
                    ""
                })
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect(),
            // 論文の題名・著者・DOI と本文は、続きの文ではない。
            segment: article.is_some()
                && (i < header || !std::mem::replace(&mut body_begins, true)),
        })
        .collect();
    if let Some(l) = main.first_mut() {
        l.segment = true;
    }
    Extracted {
        title,
        author,
        main,
        ..Extracted::default()
    }
}

/// 活字叢書の1頁。送り仮名・返り点・割注は表示に残し、照合では読み飛ばす。
pub fn print_page(
    corpus: &PrintCorpus,
    page_id: &str,
    xml: &str,
    corrections: &[crate::PageCorrection],
) -> Extracted {
    let of_page: Vec<crate::PageCorrection> = corrections
        .iter()
        .filter(|c| c.page.eq_ignore_ascii_case(page_id))
        .cloned()
        .collect();
    let corrected = |lines: &[ShinzenLine]| {
        crate::apply_page_corrections(lines, page_id, &of_page)
            .into_iter()
            .zip(lines)
            .map(|(t, l)| (l.number, t))
            .collect::<Vec<_>>()
    };
    let shown = corrected(&extract_shinzen_lines(xml));
    let mut out = Extracted::default();
    let marked = mark_skipped(xml);
    let marked: HashMap<usize, String> = corrected(&extract_shinzen_lines(&marked))
        .into_iter()
        .collect();
    let mut open = false;
    for (number, text) in shown {
        let line = marked
            .get(&number)
            .filter(|m| strip_marks(m) == text)
            .cloned()
            // 校訂が印をまたいで当たった行。印なしで入れ、送り仮名も照合の対象に残す。
            .unwrap_or_else(|| text.clone());
        let line = if open {
            format!("{SKIP_OPEN}{line}")
        } else {
            line
        };
        open = line.chars().rfind(|c| *c == SKIP_OPEN || *c == SKIP_CLOSE) == Some(SKIP_OPEN);
        out.main.push(Line {
            label: number.to_string(),
            text: line,
            segment: false,
        });
    }
    (out.notes, out.joined, out.variants) = notes_and_sic(xml);
    out.title = corpus.name.to_string();
    out
}

fn strip_marks(s: &str) -> String {
    s.chars()
        .filter(|c| *c != SKIP_OPEN && *c != SKIP_CLOSE)
        .collect()
}

fn is_reading_aid(name: &str) -> bool {
    matches!(name, "note" | "rdg" | "sic" | "add" | "metamark")
}

/// 照合で飛ばす要素の中身を印で挟んだ XML を作る。
fn mark_skipped(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() + 256);
    let mut depth = 0usize;
    let mut toks = tokens(xml);
    let mut last = 0usize;
    while let Some(t) = toks.next() {
        let from = std::mem::replace(&mut last, toks.pos);
        let raw = &xml[from..toks.pos];
        match t {
            Token::Tag {
                kind: TagKind::Open,
                name,
                ..
            } if is_reading_aid(name) => {
                out.push_str(raw);
                if depth == 0 {
                    out.push(SKIP_OPEN);
                }
                depth += 1;
            }
            Token::Tag {
                kind: TagKind::Close,
                name,
                ..
            } if is_reading_aid(name) && depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    out.push(SKIP_CLOSE);
                }
                out.push_str(raw);
            }
            _ => out.push_str(raw),
        }
    }
    out
}

/// 割注の本文と、短い割注・訂正前の字（どちらも前後の本文つき）。
fn notes_and_sic(xml: &str) -> (Vec<Line>, Vec<Line>, Vec<Line>) {
    let mut notes: Vec<Line> = Vec::new();
    let mut short: Vec<(usize, Line)> = Vec::new();
    let mut body: Vec<char> = Vec::new();
    let mut sics: Vec<(usize, String, String)> = Vec::new();
    let mut label = String::new();
    let mut in_text = false;
    let (mut note, mut aid, mut sic, mut skip) = (0usize, 0usize, 0usize, 0usize);
    let mut buf = String::new();
    let mut sic_buf = String::new();
    let mut segment = false;
    for t in tokens(xml) {
        match t {
            Token::Text(t) => {
                if !in_text || skip > 0 {
                    continue;
                }
                let mut s = String::new();
                push_text(&mut s, t);
                let s = s.trim_matches(['\n', '\r', ' ', '\t']);
                if sic > 0 {
                    sic_buf.push_str(s);
                } else if aid > 0 {
                } else if note > 0 {
                    buf.push_str(s);
                } else {
                    body.extend(s.chars());
                }
            }
            Token::Tag { kind, name, raw } => match (name, kind) {
                ("text", TagKind::Open) => in_text = true,
                ("text", TagKind::Close) => in_text = false,
                ("lb", TagKind::Open | TagKind::Empty) => {
                    if note > 0 && !buf.trim().is_empty() {
                        notes.push(Line {
                            label: label.clone(),
                            text: std::mem::take(&mut buf),
                            segment: std::mem::take(&mut segment),
                        });
                    }
                    label = attr(raw, "n").unwrap_or("").to_string();
                }
                ("note", TagKind::Open) => {
                    segment |= note == 0;
                    note += 1;
                }
                ("note", TagKind::Close) if note > 0 => {
                    note -= 1;
                    if note == 0 {
                        let text = std::mem::take(&mut buf);
                        if !text.trim().is_empty() {
                            let line = Line {
                                label: label.clone(),
                                text,
                                segment: std::mem::take(&mut segment),
                            };
                            let n = line.text.chars().count();
                            if line.segment && n <= SHORT_NOTE && !is_phonetic(&line.text) {
                                short.push((body.len(), line));
                            } else {
                                notes.push(line);
                            }
                        }
                    }
                }
                ("add" | "metamark", TagKind::Open) => aid += 1,
                ("add" | "metamark", TagKind::Close) => aid = aid.saturating_sub(1),
                ("rdg", TagKind::Open) => skip += 1,
                ("rdg", TagKind::Close) => skip = skip.saturating_sub(1),
                ("sic", TagKind::Open) => sic += 1,
                ("sic", TagKind::Close) if sic > 0 => {
                    sic -= 1;
                    if sic == 0 && note == 0 {
                        sics.push((body.len(), label.clone(), std::mem::take(&mut sic_buf)));
                    }
                    sic_buf.clear();
                }
                _ => {}
            },
        }
    }
    let slice = |r: std::ops::Range<usize>| body[r].iter().collect::<String>();
    let joined = short
        .into_iter()
        .map(|(at, l)| Line {
            text: in_context(slice, body.len(), (at, at), ('（', &l.text, '）')),
            ..l
        })
        .collect();
    let mut variants = Vec::new();
    for (i, (at, label, text)) in sics.iter().enumerate() {
        if text.trim().is_empty() {
            continue;
        }
        // `<sic>` の直後の `<corr>` は本文側にあるので、その長さぶん後ろを飛ばす。
        let corr = correction_len(xml, i);
        let to = (at + corr).min(body.len());
        variants.push(Line {
            label: format!("{label}|sic"),
            text: in_context(slice, body.len(), (*at, to), ('〔', text, '〕')),
            segment: true,
        });
    }
    (notes, joined, variants)
}

/// `n` 番目の（割注の外の）`<sic>` に続く `<corr>` の字数。
fn correction_len(xml: &str, n: usize) -> usize {
    let mut seen = 0usize;
    let mut note = 0usize;
    let mut want = false;
    let mut in_corr = false;
    let mut len = 0usize;
    for t in tokens(xml) {
        match t {
            Token::Tag { kind, name, .. } => match (name, kind) {
                ("note", TagKind::Open) => note += 1,
                ("note", TagKind::Close) => note = note.saturating_sub(1),
                ("sic", TagKind::Close) if note == 0 => {
                    want = seen == n;
                    seen += 1;
                }
                ("corr", TagKind::Open) if want => in_corr = true,
                ("corr", TagKind::Close) if in_corr => return len,
                ("choice", TagKind::Close) if want => return len,
                _ => {}
            },
            Token::Text(t) if in_corr => len += t.trim().chars().count(),
            _ => {}
        }
    }
    len
}

/// 行を `D` の1行にする。
pub fn encode_line(line: &Line, out: &mut String) {
    if line.segment {
        out.push(SEGMENT);
    }
    out.push_str(&line.label);
    out.push('\t');
    out.extend(
        line.text
            .chars()
            .map(|c| if c == '\n' || c == '\t' { ' ' } else { c }),
    );
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::print_corpus;

    #[test]
    fn cbeta_separates_body_notes_and_variants() {
        let xml = r##"<TEI><teiHeader><title level="m">試經</title><author>唐 不空譯</author><witness xml:id="wit1">【宋】</witness></teiHeader><text><body><lb n="0001a01" ed="T"/><cb:mulu>1 序</cb:mulu><p>如是我<anchor xml:id="beg1"/>聞<anchor xml:id="end1"/>一<note place="inline">梵云
<lb n="0001a02" ed="T"/>某甲</note>時<note place="foot text">校記</note></p>
<lb n="0001a03" ed="R1"/>佛在</body><back><app from="#beg1" to="#end1"><lem>聞</lem><rdg wit="#wit1">問</rdg></app></back></text></TEI>"##;
        let e = cbeta(xml, "T01n0001");
        assert_eq!((e.title.as_str(), e.author.as_str()), ("試經", "唐 不空譯"));
        assert_eq!(e.main.len(), 2, "{:?}", e.main);
        assert_eq!(e.main[0].label, "0001a01#1");
        assert_eq!(e.main[1].label, "0001a02#2");
        assert!(e.main[1].text.contains("佛在"));
        assert_eq!(e.notes[0].text, "梵云");
        assert!(e.notes[0].segment && !e.notes[1].segment);
        assert_eq!(e.variants[0].label, "0001a01#1|【宋】");
        assert_eq!(e.variants[0].text, "如是我\u{5}〔問\u{5}〕一時佛在");
    }

    #[test]
    fn tei_lines_follow_the_source_file() {
        let xml = "<TEI><teiHeader>\n<title>Sūtra</title>\n</teiHeader>\n<text><body>\n<p>evaṃ mayā\nśrutam<note>v.l. śrūtam</note></p><p>ekasmin</p>\n</body></text></TEI>";
        let e = tei(xml, "x");
        assert_eq!(e.main[0].label, "5");
        assert_eq!(e.main[1].label, "6");
        assert!(
            e.main[1].text.starts_with("śrutam ‖ekasmin"),
            "{:?}",
            e.main
        );
        assert_eq!(e.notes[0].text, "Sūtra");
        assert_eq!(e.notes[1].text, "v.l. śrūtam");
    }

    #[test]
    fn print_page_skips_reading_aids_but_shows_them() {
        let xml = "<TEI><text><body><lb n=\"1\"/>六大<note type=\"warichu\">〔地水〕</note>無<add>ノ</add>礙<lb n=\"2\"/><choice><sic>當</sic><corr>常</corr></choice>瑜伽</body></text></TEI>";
        let e = print_page(&print_corpus::SHINZEN, "SZ13p0006", xml, &[]);
        assert_eq!(strip_marks(&e.main[0].text), "六大〔地水〕無ノ礙");
        assert_eq!(e.main[1].text, "常瑜伽");
        assert_eq!(e.joined[0].text, "六大\u{5}（〔地水〕\u{5}）無礙常瑜伽");
        assert_eq!(e.variants[0].text, "六大無礙\u{5}〔當\u{5}〕瑜伽");
    }
}
