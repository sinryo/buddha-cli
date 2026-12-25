//! 正規表現を、畳んだ本文（`F`）の上で使える形に直す。
//!
//! 字は本文と同じ規則で畳む。`F` には改行も句読点も無いので、行や割注をまたぐ一致も当たる。
//! `[^。]` のように句読点を見る式だけは、句読点を戻した文字列の上で照合する。

use super::fold::{fold_one, fold_str, is_latin_folded, is_sentence_end, BREAK};
use regex_syntax::ast::{self, Ast};

/// `.*` のように上限のない繰り返しを、この字数で打ち切る。
const OPEN_ENDED: u32 = 60;
/// 漢字を含まない式では、一字の情報が少ないぶん長く取る。
const OPEN_ENDED_LATIN: u32 = 240;
/// 句読点で止まる繰り返し（`[^。]*`）の上限。
const OPEN_ENDED_CLAUSE: u32 = 200;

#[derive(Debug, Clone)]
pub struct Pattern {
    pub re: regex::bytes::Regex,
    /// どの一致も、各組の少なくとも一つの語を含む。
    pub required: Vec<Vec<String>>,
    /// 一致の長さの上限（バイト）。
    pub reach: usize,
    /// 照合する文字列に戻す印（`fold::MARK_*`）。
    pub restore: u8,
}

struct Rewriter {
    out: String,
    restore: u8,
    open: u32,
}

fn escape(s: &str) -> String {
    regex::escape(s).replace("\\ ", " ").replace(' ', " ?")
}

fn is_dropped(c: char) -> bool {
    !c.is_whitespace() && fold_one(c).is_none()
}

impl Rewriter {
    /// 句読点を、戻す印の字へそろえる。
    fn punctuation(&mut self, c: char) -> char {
        if is_sentence_end(c) {
            self.restore |= super::fold::MARK_SENTENCE;
            '。'
        } else {
            self.restore |= super::fold::MARK_PUNCT;
            '、'
        }
    }

    fn literals(&mut self, run: &str) {
        let mut word = String::new();
        for c in run.chars() {
            if is_dropped(c) && !matches!(c, '-' | '\'' | '’' | 'ʼ') && !is_silent(c) {
                let done = std::mem::take(&mut word);
                self.out.push_str(&escape(&fold_str(&done)));
                let p = self.punctuation(c);
                self.out.push(p);
            } else {
                word.push(c);
            }
        }
        self.out.push_str(&escape(&fold_str(&word)));
    }

    fn class_item(&mut self, item: &ast::ClassSetItem) {
        use ast::ClassSetItem as I;
        match item {
            I::Empty(_) => {}
            I::Literal(l) => self.class_char(l.c),
            I::Range(r) => {
                let (a, b) = (r.start.c as u32, r.end.c as u32);
                if b.saturating_sub(a) <= 0x200 {
                    for c in (a..=b).filter_map(char::from_u32) {
                        self.class_char(c);
                    }
                } else {
                    self.out.push_str(&format!("\\x{{{a:x}}}-\\x{{{b:x}}}"));
                }
            }
            I::Ascii(c) => self.out.push_str(&c.to_string_lossless()),
            I::Unicode(c) => self.out.push_str(&c.to_string_lossless()),
            I::Perl(c) => match c.kind {
                ast::ClassPerlKind::Space if !c.negated => self.out.push(' '),
                _ => self.out.push_str(perl(c)),
            },
            I::Bracketed(b) => self.class(b),
            I::Union(u) => u.items.iter().for_each(|i| self.class_item(i)),
        }
    }

    fn class_char(&mut self, c: char) {
        if c.is_whitespace() {
            self.out.push(' ');
            return;
        }
        let c = match fold_one(c) {
            Some(f) => f,
            None if is_silent(c) || c == '-' => return,
            None => self.punctuation(c),
        };
        self.out.push_str(&regex::escape(&c.to_string()));
        if matches!(c, '&' | '~' | '-') {
            self.out.push(c);
        }
    }

    fn class(&mut self, b: &ast::ClassBracketed) {
        self.out.push('[');
        if b.negated {
            self.out.push_str("^\\x01");
        }
        let at = self.out.len();
        self.class_set(&b.kind);
        if self.out.len() == at && !b.negated {
            // 照合に残らない字だけの文字クラス。何にも当たらない。
            self.out.push_str("\\x02");
        }
        self.out.push(']');
    }

    fn class_set(&mut self, set: &ast::ClassSet) {
        match set {
            ast::ClassSet::Item(i) => self.class_item(i),
            ast::ClassSet::BinaryOp(op) => {
                self.out.push('[');
                self.class_set(&op.lhs);
                self.out.push(']');
                self.out.push_str(match op.kind {
                    ast::ClassSetBinaryOpKind::Intersection => "&&",
                    ast::ClassSetBinaryOpKind::Difference => "--",
                    ast::ClassSetBinaryOpKind::SymmetricDifference => "~~",
                });
                self.out.push('[');
                self.class_set(&op.rhs);
                self.out.push(']');
            }
        }
    }

    fn node(&mut self, a: &Ast) {
        match a {
            // 本文は小文字にそろえてあるので、大文字小文字の指定は要らない。
            Ast::Empty(_) | Ast::Flags(_) => {}
            Ast::Literal(l) => self.literals(&l.c.to_string()),
            // 句読点は `F` に無いので、句読点に当てるつもりの `.` は何にも当たらなくてよい。
            Ast::Dot(_) => self.out.push_str("[^\\x01]?"),
            Ast::Assertion(x) => match x.kind {
                ast::AssertionKind::WordBoundary => self.out.push_str("\\b"),
                ast::AssertionKind::NotWordBoundary => self.out.push_str("\\B"),
                // 行頭・行末は、組版上の行が句の切れ目ではないので見ない。
                _ => {}
            },
            Ast::ClassUnicode(c) => self.out.push_str(&c.to_string_lossless()),
            Ast::ClassPerl(c) => match c.kind {
                ast::ClassPerlKind::Space if !c.negated => self.out.push_str("(?: ?)"),
                _ => self.out.push_str(perl(c)),
            },
            Ast::ClassBracketed(b) => self.class(b),
            Ast::Repetition(r) => {
                self.out.push_str("(?:");
                if matches!(*r.ast, Ast::Dot(_)) {
                    self.out.push_str("[^\\x01]");
                } else {
                    self.node(&r.ast);
                }
                self.out.push(')');
                let (lo, hi) = bounds(r, self.open);
                self.out.push_str(&format!("{{{lo},{hi}}}"));
                // 「A.*B」は、いちばん近い B までを一つの当たりにする。
                if !r.greedy || matches!(*r.ast, Ast::Dot(_)) {
                    self.out.push('?');
                }
            }
            Ast::Group(g) => {
                self.out.push_str("(?:");
                self.node(&g.ast);
                self.out.push(')');
            }
            Ast::Alternation(alt) => {
                self.out.push_str("(?:");
                for (i, a) in alt.asts.iter().enumerate() {
                    if i > 0 {
                        self.out.push('|');
                    }
                    self.node(a);
                }
                self.out.push(')');
            }
            Ast::Concat(c) => {
                let mut run = String::new();
                for a in &c.asts {
                    if let Ast::Literal(l) = a {
                        run.push(l.c);
                        continue;
                    }
                    self.literals(&std::mem::take(&mut run));
                    self.node(a);
                }
                self.literals(&run);
            }
        }
    }
}

fn is_silent(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036f | 0xfe00..=0xfe0f | 0xe0100..=0xe01ef | 0x200b..=0x200f | 0x60 | 0x2018)
}

fn perl(c: &ast::ClassPerl) -> &'static str {
    use ast::ClassPerlKind::*;
    match (&c.kind, c.negated) {
        (Digit, false) => "[0-9]",
        (Digit, true) => "[^0-9\\x01]",
        (Space, false) => " ",
        (Space, true) => "[^ \\x01]",
        (Word, false) => "\\w",
        (Word, true) => "[\\W&&[^\\x01]]",
    }
}

trait Lossless {
    fn to_string_lossless(&self) -> String;
}

impl Lossless for ast::ClassAscii {
    fn to_string_lossless(&self) -> String {
        use ast::ClassAsciiKind::*;
        let (yes, no) = match self.kind {
            Digit => ("0-9", "[^0-9\\x01]"),
            Alnum | Word => ("a-z0-9", "[^a-z0-9\\x01]"),
            Space | Blank => (" ", "[^ \\x01]"),
            _ => ("a-z", "[^a-z\\x01]"),
        };
        if self.negated { no } else { yes }.to_string()
    }
}

impl Lossless for ast::ClassUnicode {
    fn to_string_lossless(&self) -> String {
        let p = if self.negated { "\\P" } else { "\\p" };
        match &self.kind {
            ast::ClassUnicodeKind::OneLetter(c) => format!("{p}{{{c}}}"),
            ast::ClassUnicodeKind::Named(n) => format!("{p}{{{n}}}"),
            ast::ClassUnicodeKind::NamedValue { name, value, .. } => {
                format!("{p}{{{name}={value}}}")
            }
        }
    }
}

fn bounds(r: &ast::Repetition, open: u32) -> (u32, u32) {
    use ast::{RepetitionKind as K, RepetitionRange as R};
    let open = if matches!(&*r.ast, Ast::ClassBracketed(b) if b.negated) {
        open.max(OPEN_ENDED_CLAUSE)
    } else {
        open
    };
    match &r.op.kind {
        K::ZeroOrOne => (0, 1),
        K::ZeroOrMore => (0, open),
        K::OneOrMore => (1, open),
        K::Range(R::Exactly(n)) => (*n, *n),
        K::Range(R::AtLeast(n)) => (*n, n + open),
        K::Range(R::Bounded(a, b)) => (*a, *b),
    }
}

fn width(a: &Ast, open: u32) -> usize {
    let width = |a: &Ast| width(a, open);
    match a {
        Ast::Literal(_) => 2,
        Ast::Dot(_) | Ast::ClassUnicode(_) | Ast::ClassPerl(_) | Ast::ClassBracketed(_) => 1,
        Ast::Repetition(r) => width(&r.ast).saturating_mul(bounds(r, open).1 as usize),
        Ast::Group(g) => width(&g.ast),
        Ast::Alternation(x) => x.asts.iter().map(width).max().unwrap_or(0),
        Ast::Concat(c) => c.asts.iter().map(width).fold(0, usize::saturating_add),
        _ => 0,
    }
}

/// 取り得る文字列が少なく、すべて書き出せる部分。
fn finite(a: &Ast) -> Option<Vec<String>> {
    const LIMIT: usize = 48;
    let out = match a {
        Ast::Empty(_) | Ast::Flags(_) => vec![String::new()],
        // 語の間の空白は `F` に残ることがあるので、そこで語を切る。
        Ast::Literal(l) if l.c.is_whitespace() || (is_dropped(l.c) && !is_silent(l.c)) => {
            return None
        }
        Ast::Literal(l) => vec![fold_one(l.c).map(String::from).unwrap_or_default()],
        Ast::Group(g) => finite(&g.ast)?,
        Ast::Repetition(r) if bounds(r, OPEN_ENDED) == (0, 1) => {
            let mut v = finite(&r.ast)?;
            v.push(String::new());
            v
        }
        Ast::ClassBracketed(b) if !b.negated => {
            let mut chars = Vec::new();
            small_class(&b.kind, &mut chars).then_some(())?;
            chars.iter().map(char::to_string).collect()
        }
        Ast::Alternation(x) => x
            .asts
            .iter()
            .map(finite)
            .collect::<Option<Vec<_>>>()?
            .concat(),
        Ast::Concat(c) => c
            .asts
            .iter()
            .try_fold(vec![String::new()], |acc, a| join(&acc, &finite(a)?, LIMIT))?,
        _ => return None,
    };
    (!out.is_empty() && out.len() <= LIMIT).then_some(out)
}

fn join(left: &[String], right: &[String], limit: usize) -> Option<Vec<String>> {
    (left.len() * right.len() <= limit).then(|| {
        let mut v: Vec<String> = left
            .iter()
            .flat_map(|l| right.iter().map(move |r| format!("{l}{r}")))
            .collect();
        v.sort();
        v.dedup();
        v
    })
}

/// どの一致にも必ず現れる語の組。一つの組の中は「どれか一つ」。
fn required(a: &Ast) -> Vec<Vec<String>> {
    let usable = |v: Vec<String>| (!v.iter().any(String::is_empty)).then_some(v);
    if let Some(v) = finite(a) {
        return usable(v).into_iter().collect();
    }
    match a {
        Ast::Group(g) => required(&g.ast),
        Ast::Repetition(r) if bounds(r, OPEN_ENDED).0 > 0 => required(&r.ast),
        Ast::Alternation(x) => {
            let mut all = Vec::new();
            for branch in &x.asts {
                let best = required(branch).into_iter().max_by_key(|set| {
                    let shortest = set.iter().map(String::len).min().unwrap_or(0);
                    (shortest, std::cmp::Reverse(set.len()))
                });
                match best {
                    Some(set) => all.extend(set),
                    None => return Vec::new(),
                }
            }
            all.sort();
            all.dedup();
            vec![all]
        }
        Ast::Concat(c) => {
            let mut out = Vec::new();
            let mut run = vec![String::new()];
            for a in &c.asts {
                match finite(a).map(|v| (join(&run, &v, 48), v)) {
                    Some((Some(joined), _)) => run = joined,
                    Some((None, v)) => out.extend(usable(std::mem::replace(&mut run, v))),
                    None => {
                        out.extend(usable(std::mem::replace(&mut run, vec![String::new()])));
                        out.extend(required(a));
                    }
                }
            }
            out.extend(usable(run));
            out
        }
        _ => Vec::new(),
    }
}

fn small_class(set: &ast::ClassSet, out: &mut Vec<char>) -> bool {
    fn item(i: &ast::ClassSetItem, out: &mut Vec<char>) -> bool {
        match i {
            ast::ClassSetItem::Literal(l) => match fold_one(l.c) {
                Some(c) => {
                    out.push(c);
                    out.len() <= 24
                }
                None => false,
            },
            ast::ClassSetItem::Union(u) => u.items.iter().all(|i| item(i, out)),
            _ => false,
        }
    }
    match set {
        ast::ClassSet::Item(i) => item(i, out) && !out.is_empty(),
        _ => false,
    }
}

impl Pattern {
    pub fn new(source: &str) -> Result<Self, String> {
        let source = source
            .strip_prefix('/')
            .and_then(|s| s.strip_suffix('/'))
            .unwrap_or(source);
        let ast = ast::parse::Parser::new()
            .parse(source)
            .map_err(|e| format!("Invalid regular expression: {}", e.kind()))?;
        let open = if source.chars().any(super::fold::is_cjk) {
            OPEN_ENDED
        } else {
            OPEN_ENDED_LATIN
        };
        let mut w = Rewriter {
            out: String::new(),
            restore: 0,
            open,
        };
        w.node(&ast);
        let re = regex::bytes::RegexBuilder::new(&w.out)
            .size_limit(64 << 20)
            .dfa_size_limit(64 << 20)
            .build()
            .map_err(|e| format!("Invalid regular expression: {e}"))?;
        if re.is_match(b"") {
            return Err("The pattern matches the empty string; add a literal word.".into());
        }
        Ok(Self {
            re,
            required: required(&ast),
            reach: (width(&ast, open) * 3).clamp(12, 12_000),
            restore: w.restore,
        })
    }

    /// 必ず現れる語の先頭がラテン文字なら、語の途中にも現れ得る。
    pub fn is_latin(set: &[String]) -> bool {
        set.iter()
            .any(|s| s.chars().next().is_some_and(is_latin_folded))
    }
}

/// `F` の一部に、式が見る句読点を戻す。`at[i]` は戻した文字列の `i` バイト目の元の位置。
pub fn restore(
    f: &[u8],
    start: usize,
    end: usize,
    marks: impl Fn(usize) -> u8,
    bits: u8,
) -> (Vec<u8>, Vec<u32>) {
    use super::fold::{MARK_PUNCT, MARK_SENTENCE};
    let mut out = Vec::with_capacity(end - start + 64);
    let mut at = Vec::with_capacity(end - start + 65);
    for p in start..end {
        if f[p] & 0xc0 != 0x80 && f[p] != BREAK && f[p] != b' ' {
            let m = marks(p);
            let sign = if m & MARK_SENTENCE != 0 {
                (bits & MARK_SENTENCE != 0).then_some('。')
            } else if m & MARK_PUNCT != 0 {
                (bits & MARK_PUNCT != 0).then_some('、')
            } else {
                None
            };
            if let Some(c) = sign {
                let mut b = [0u8; 4];
                for b in c.encode_utf8(&mut b).bytes() {
                    out.push(b);
                    at.push(p as u32);
                }
            }
        }
        out.push(f[p]);
        at.push(p as u32);
    }
    at.push(end as u32);
    (out, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(pattern: &str, text: &str) -> bool {
        Pattern::new(pattern)
            .unwrap()
            .re
            .is_match(fold_str(text).as_bytes())
    }

    #[test]
    fn patterns_see_through_punctuation_and_variants() {
        assert!(hit("菩提心.{0,10}大悲", "菩提心、為因。\n大悲為根"));
        assert!(hit("塗香.{0,6}(持戒|尸羅)", "涂香者即是持戒"));
        assert!(hit("入嚩[羅囉攞]紇[哩唎]", "入嚩囉，紇哩"));
        assert!(hit("三昧耶?究竟", "三昧究竟"));
        assert!(hit("/五(寶|香).{0,30}瓶/", "五宝及瓶"));
        assert!(hit("koṭi.{0,3}santh[aā]ra", "koṭi-santhāra"));
        assert!(!hit("菩提心.{0,3}大悲", "菩提心為因緣故大悲"));
    }

    #[test]
    fn required_words_are_collected_from_every_branch() {
        let p = Pattern::new("六年苦行.{0,40}毘盧遮那").unwrap();
        assert_eq!(p.required, [["六年苦行"], ["毘盧遮那"]]);
        let p = Pattern::new("(衆|眾)生.*|佛[身剎].*").unwrap();
        assert_eq!(p.required.len(), 1);
        assert_eq!(p.required[0].len(), 3);
        assert!(p.required[0].iter().all(|w| w.chars().count() == 2));
        assert!(Pattern::new(".{0,5}").is_err());
        assert!(Pattern::new("(未閉").is_err());
    }

    #[test]
    fn clause_patterns_stop_at_restored_punctuation() {
        let p = Pattern::new("金輪[^。]{0,30}日輪").unwrap();
        assert_eq!(p.restore, super::super::fold::MARK_SENTENCE);
        let f = "金輪上有日輪".as_bytes();
        let mark = |p: usize| if p == 6 { 3 } else { 0 };
        let (w, at) = restore(f, 0, f.len(), mark, p.restore);
        assert!(!p.re.is_match(&w));
        assert_eq!(at.len(), w.len() + 1);
        let (w, _) = restore(f, 0, f.len(), |_| 1, p.restore);
        assert!(p.re.is_match(&w));
    }
}
