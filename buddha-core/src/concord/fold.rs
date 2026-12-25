//! 照合用の文字列（`F`）を作る畳み込み。
//!
//! 表示用の本文（`D`）を1字ずつ読み、改行・句読点・割注の印を落とし、異体字・新旧字体・
//! 平仮名と片仮名・ラテン文字の記号を同じ字へそろえる。索引を作るときと、検索語を畳むとき、
//! 当たりの位置を本文へ戻すときの三つで、必ずこの同じ処理を通す。

use crate::text_utils::cjk_canonical_char;
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

/// 本文に入っているが照合では読み飛ばす範囲（送り仮名・返り点・割注の表示）。
pub const SKIP_OPEN: char = '\u{2}';
pub const SKIP_CLOSE: char = '\u{3}';
/// 行の先頭に置く、前の行と句としてつながらないことの印。
pub const SEGMENT: char = '\u{4}';
/// 異読や短い割注の行で、前後に添えた本文との境。
pub const EDGE: char = '\u{5}';
/// `F` の中の区切り。検索語には現れない。
pub const BREAK: u8 = 1;

/// `F` の各字に付ける印。字の先頭バイトから順に、句読点の後・文の切れ目の後・行頭。
pub const MARK_PUNCT: u8 = 1;
pub const MARK_SENTENCE: u8 = 2;
pub const MARK_LINE: u8 = 4;

const TABLE_LEN: usize = 0x30000;
const DROP: u32 = 0;

/// 生成元: `scripts/build-concord-variants.py`。左の字を右の字へ畳む。
const VARIANTS: &str = include_str!("variants.tsv");

fn table() -> &'static [u32] {
    static TABLE: OnceLock<Vec<u32>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut directed = std::collections::HashMap::new();
        for line in VARIANTS.lines().filter(|l| !l.starts_with('#')) {
            let mut cols = line.split('\t').filter_map(|c| c.chars().next());
            if let (Some(from), Some(to)) = (cols.next(), cols.next()) {
                directed.insert(cjk_canonical_char(from), to);
                directed.insert(from, to);
            }
        }
        let resolve = |ch: char| {
            let mut cur = cjk_canonical_char(ch);
            // 表の右側がさらに別の字へ畳まれることがある。循環しても止まる。
            for _ in 0..4 {
                match directed.get(&cur) {
                    Some(next) if cjk_canonical_char(*next) != cur => {
                        cur = cjk_canonical_char(*next);
                    }
                    _ => break,
                }
            }
            cur
        };
        (0..TABLE_LEN as u32)
            .map(|cp| char::from_u32(cp).map_or(DROP, |c| resolve(c) as u32))
            .collect()
    })
}

/// デーヴァナーガリーの一字。子音は母音の印が続かなければ `a` を伴う。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Nagari {
    Consonant(&'static str),
    Vowel(&'static str),
    /// 子音に付いて `a` を置き換える母音の印。
    Sign(&'static str),
    Virama,
    /// 鼻音・気音・数字など、前の `a` を残して続くもの。
    Tail(&'static str),
}

/// ラテン文字へ転写する（`धर्म` → `dharma`）。記号は、照合用に畳むときに落とす。
fn nagari(cp: u32) -> Option<Nagari> {
    const CONSONANTS: [&str; 37] = [
        "k", "kh", "g", "gh", "ṅ", "c", "ch", "j", "jh", "ñ", "ṭ", "ṭh", "ḍ", "ḍh", "ṇ", "t", "th",
        "d", "dh", "n", "n", "p", "ph", "b", "bh", "m", "y", "r", "r", "l", "ḷ", "ḷ", "v", "ś",
        "ṣ", "s", "h",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    Some(match cp {
        0x0900..=0x0902 => Nagari::Tail("ṃ"),
        0x0903 => Nagari::Tail("ḥ"),
        0x0905 => Nagari::Vowel("a"),
        0x0906 => Nagari::Vowel("ā"),
        0x0907 => Nagari::Vowel("i"),
        0x0908 => Nagari::Vowel("ī"),
        0x0909 => Nagari::Vowel("u"),
        0x090a => Nagari::Vowel("ū"),
        0x090b => Nagari::Vowel("ṛ"),
        0x0960 => Nagari::Vowel("ṝ"),
        0x090c | 0x0961 => Nagari::Vowel("ḷ"),
        0x090d..=0x090f => Nagari::Vowel("e"),
        0x0910 => Nagari::Vowel("ai"),
        0x0911..=0x0913 => Nagari::Vowel("o"),
        0x0914 => Nagari::Vowel("au"),
        0x0915..=0x0939 => Nagari::Consonant(CONSONANTS[(cp - 0x0915) as usize]),
        0x093e => Nagari::Sign("ā"),
        0x093f => Nagari::Sign("i"),
        0x0940 => Nagari::Sign("ī"),
        0x0941 => Nagari::Sign("u"),
        0x0942 => Nagari::Sign("ū"),
        0x0943 => Nagari::Sign("ṛ"),
        0x0944 => Nagari::Sign("ṝ"),
        0x0962 | 0x0963 => Nagari::Sign("ḷ"),
        0x0945..=0x0947 => Nagari::Sign("e"),
        0x0948 => Nagari::Sign("ai"),
        0x0949..=0x094b => Nagari::Sign("o"),
        0x094c => Nagari::Sign("au"),
        0x094d => Nagari::Virama,
        0x0950 => Nagari::Vowel("oṃ"),
        0x0966..=0x096f => Nagari::Tail(DIGITS[(cp - 0x0966) as usize]),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    /// 字として残す。`latin` は語の間の空白を保つ文字（ASCII へ落ちるもの）。
    Emit {
        ch: char,
        latin: bool,
    },
    Nagari(Nagari),
    /// ラテン文字の後に付く記号。何も残さない。
    Silent,
    Space,
    Hyphen,
    Punct,
    Sentence,
}

fn classify(c: char) -> Class {
    let latin = |b: u8| Class::Emit {
        ch: if b == b'z' { 's' } else { b as char },
        latin: true,
    };
    let cp = c as u32;
    if cp < 0x80 {
        return match c {
            'a'..='z' | '0'..='9' => latin(c as u8),
            'A'..='Z' => latin(c.to_ascii_lowercase() as u8),
            ' ' | '\t' | '\n' | '\r' | '\u{c}' | '\u{b}' => Class::Space,
            '-' => Class::Hyphen,
            '\'' | '`' => Class::Silent,
            '.' | '!' | '?' | '|' => Class::Sentence,
            _ if cp < 0x20 => Class::Silent,
            _ => Class::Punct,
        };
    }
    match cp {
        // 漢字は表を引くだけで決まる。
        0x3400..=0x9fff | 0x20000..=0x2ffff => {
            let folded = table()[cp as usize];
            return Class::Emit {
                ch: char::from_u32(folded).unwrap_or(c),
                latin: false,
            };
        }
        // 平仮名は片仮名へ。
        0x3041..=0x3096 | 0x309d..=0x309e => {
            return Class::Emit {
                ch: char::from_u32(cp + 0x60).unwrap_or(c),
                latin: false,
            }
        }
        0x30a1..=0x30fa | 0x30fc..=0x30ff | 0x3005..=0x3007 | 0x303b => {
            return Class::Emit {
                ch: c,
                latin: false,
            }
        }
        0x0964..=0x0965
        | 0x3002
        | 0xff0e
        | 0xff61
        | 0xff01
        | 0xff1f
        | 0x203c..=0x203d
        | 0x2016
        | 0x0f0d..=0x0f0e
        | 0xfe12 => return Class::Sentence,
        // 欠字の印。あいまい照合で一字ぶんと数えるために残す。
        0x3013 | 0x25a1 | 0x25a0 => {
            return Class::Emit {
                ch: '〓',
                latin: false,
            }
        }
        0x3000 | 0x00a0 | 0x2000..=0x200a | 0x2028..=0x2029 | 0x202f | 0x205f => {
            return Class::Space
        }
        0x2010..=0x2011 | 0x00ad => return Class::Hyphen,
        // 異体字セレクタ・ゼロ幅・アポストロフィ類。
        0xfe00..=0xfe0f
        | 0xe0100..=0xe01ef
        | 0x200b..=0x200f
        | 0x2060
        | 0xfeff
        | 0x2018
        | 0x2019
        | 0x02bc..=0x02bf
        | 0x00b4 => return Class::Silent,
        0x0900..=0x096f => {
            return match nagari(cp) {
                Some(n) => Class::Nagari(n),
                None => Class::Silent,
            }
        }
        0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0xfe20..=0xfe2f => {
            return Class::Silent
        }
        _ => {}
    }
    if cp <= 0x024f || (0x1e00..=0x1eff).contains(&cp) {
        match c {
            'æ' | 'Æ' => return latin(b'a'),
            'œ' | 'Œ' | 'ø' | 'Ø' => return latin(b'o'),
            'ł' | 'Ł' => return latin(b'l'),
            'đ' | 'Đ' | 'ð' | 'Ð' => return latin(b'd'),
            'ß' => return latin(b's'),
            'ı' => return latin(b'i'),
            _ => {}
        }
        if let Some(b) = crate::fast_search::fold_latin_base(c) {
            return latin(b);
        }
    }
    // 全角英数・康熙部首・互換漢字など。
    if matches!(cp, 0x2e80..=0x2fdf | 0xf900..=0xfaff | 0xff00..=0xffef | 0x2f800..=0x2fa1f) {
        if let Some(n) = c.nfkc().next().filter(|n| *n != c) {
            return classify(n);
        }
    }
    if c.is_alphanumeric() || unicode_normalization::char::is_combining_mark(c) {
        return Class::Emit {
            ch: c,
            latin: false,
        };
    }
    if c.is_whitespace() {
        Class::Space
    } else {
        Class::Punct
    }
}

/// 一字を畳んだ結果。句読点や空白など、照合に残らない字は `None`。
pub fn fold_one(c: char) -> Option<char> {
    match classify(c) {
        Class::Emit { ch, .. } => Some(ch),
        _ => None,
    }
}

pub fn is_sentence_end(c: char) -> bool {
    matches!(classify(c), Class::Sentence)
}

pub fn is_latin_folded(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Prev {
    #[default]
    Start,
    Latin,
    Other,
}

/// `D` を先頭から読んで `F` を作る状態。途中から再開できるよう1バイトに詰められる。
#[derive(Clone, Copy, Debug, Default)]
pub struct Folder {
    prev: Prev,
    space: bool,
    hyphen: bool,
    punct: bool,
    sentence: bool,
    line: bool,
    /// デーヴァナーガリーの子音の後で、まだ書いていない `a`。
    vowel: bool,
    skipping: bool,
}

/// `F` に足す一字。`space` が立っていれば、その前に空白を1つ入れる。
#[derive(Clone, Copy, Debug)]
pub struct Emitted {
    pub ch: char,
    pub space: bool,
    pub marks: u8,
}

impl Folder {
    pub fn pack(self) -> u8 {
        let prev = match self.prev {
            Prev::Start => 0,
            Prev::Latin => 1,
            Prev::Other => 2,
        };
        prev | (u8::from(self.space) << 2)
            | (u8::from(self.hyphen) << 3)
            | (u8::from(self.punct) << 4)
            | (u8::from(self.sentence) << 5)
            | (u8::from(self.line) << 6)
            | (u8::from(self.vowel) << 7)
    }

    pub fn unpack(b: u8) -> Self {
        Self {
            prev: match b & 3 {
                1 => Prev::Latin,
                2 => Prev::Other,
                _ => Prev::Start,
            },
            space: b & 4 != 0,
            hyphen: b & 8 != 0,
            punct: b & 16 != 0,
            sentence: b & 32 != 0,
            line: b & 64 != 0,
            vowel: b & 128 != 0,
            skipping: false,
        }
    }

    fn put(&mut self, ch: char, latin: bool, emit: &mut impl FnMut(Emitted)) {
        let space = latin && self.prev == Prev::Latin && self.space;
        let marks = u8::from(self.punct) * MARK_PUNCT
            | u8::from(self.sentence) * MARK_SENTENCE
            | u8::from(self.line) * MARK_LINE;
        *self = Folder {
            prev: if latin { Prev::Latin } else { Prev::Other },
            ..Folder::default()
        };
        emit(Emitted { ch, space, marks });
    }

    /// 書きかけの `a` を確定する。
    pub fn flush(&mut self, emit: &mut impl FnMut(Emitted)) {
        if std::mem::take(&mut self.vowel) {
            self.put('a', true, emit);
        }
    }

    /// 行の終わり。ハイフンで折り返した語はつなぐ。
    pub fn newline(&mut self, emit: &mut impl FnMut(Emitted)) {
        self.flush(emit);
        self.line = true;
        self.skipping = false;
        if self.prev == Prev::Latin && !self.hyphen {
            self.space = true;
        }
    }

    pub fn push(&mut self, c: char, emit: &mut impl FnMut(Emitted)) {
        match c {
            SKIP_OPEN => {
                self.flush(emit);
                self.skipping = true;
                return;
            }
            SKIP_CLOSE => {
                self.skipping = false;
                return;
            }
            EDGE => {
                self.flush(emit);
                self.line = true;
                return;
            }
            _ if self.skipping => return,
            _ => {}
        }
        let class = classify(c);
        match class {
            Class::Nagari(Nagari::Sign(_) | Nagari::Virama) => self.vowel = false,
            Class::Silent => {}
            _ => self.flush(emit),
        }
        match class {
            Class::Emit { ch, latin } => self.put(ch, latin, emit),
            Class::Nagari(n) => {
                let (text, vowel) = match n {
                    Nagari::Consonant(t) => (t, true),
                    Nagari::Vowel(t) | Nagari::Sign(t) | Nagari::Tail(t) => (t, false),
                    Nagari::Virama => ("", false),
                };
                for ch in text.chars().filter_map(fold_one) {
                    self.put(ch, true, emit);
                }
                self.vowel = vowel;
            }
            Class::Silent => {}
            Class::Space => self.space = !self.hyphen,
            Class::Hyphen => self.hyphen = !self.space,
            Class::Punct | Class::Sentence => {
                self.punct = true;
                self.sentence |= class == Class::Sentence;
                self.space = true;
                self.hyphen = false;
            }
        }
    }
}

/// 検索語や引用を畳む。
pub fn fold_str(s: &str) -> String {
    let mut f = Folder::default();
    let mut out = String::with_capacity(s.len());
    let mut emit = |e: Emitted| {
        if e.space {
            out.push(' ');
        }
        out.push(e.ch);
    };
    for c in s.chars() {
        if c == '\n' {
            f.newline(&mut emit);
        } else {
            f.push(c, &mut emit);
        }
    }
    f.flush(&mut emit);
    out
}

/// デーヴァナーガリーをローマ字（IAST）にする。ほかの字はそのまま返す。
pub fn nagari_to_iast(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(|c| nagari(c as u32).is_some()) {
        return s.into();
    }
    let mut out = String::with_capacity(s.len());
    let mut vowel = false;
    for c in s.chars() {
        let n = nagari(c as u32);
        if vowel && !matches!(n, Some(Nagari::Sign(_) | Nagari::Virama)) {
            out.push('a');
        }
        vowel = matches!(n, Some(Nagari::Consonant(_)));
        match n {
            Some(Nagari::Consonant(t) | Nagari::Vowel(t) | Nagari::Sign(t) | Nagari::Tail(t)) => {
                out.push_str(t)
            }
            Some(Nagari::Virama) => {}
            None => out.push(c),
        }
    }
    if vowel {
        out.push('a');
    }
    out.into()
}

/// 京都ハーバード式（`dharmakAya`、`zUnyatA`）で書かれた語か。語の途中に大文字がある。
pub fn harvard_kyoto_to_ascii(word: &str) -> Option<String> {
    let inner_upper = word.chars().skip(1).any(|c| {
        matches!(
            c,
            'A' | 'I' | 'U' | 'R' | 'M' | 'H' | 'G' | 'J' | 'T' | 'D' | 'N' | 'S'
        )
    });
    let has_lower = word.chars().any(|c| c.is_ascii_lowercase());
    if !word.is_ascii() || !inner_upper || !has_lower {
        return None;
    }
    let out: String = word
        .chars()
        .map(|c| match c {
            'G' | 'J' => 'n',
            _ => c.to_ascii_lowercase(),
        })
        .collect();
    Some(out)
}

pub fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x3134f | 0x3005..=0x3007)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_variants_kana_and_punctuation() {
        assert_eq!(
            fold_str("応無所住、而生其心。"),
            fold_str("應無所住而生其心")
        );
        assert_eq!(fold_str("毗盧遮那"), fold_str("毘盧遮那"));
        assert_eq!(fold_str("蓮花胎蔵"), fold_str("蓮華胎藏"));
        assert_eq!(fold_str("にして"), "ニシテ");
        assert_eq!(fold_str("⼀⽣"), fold_str("一生"));
    }

    #[test]
    fn keeps_word_breaks_only_between_latin_words() {
        assert_eq!(fold_str("Śūnyatā-vāda  iti //"), "sunyatavada iti");
        assert_eq!(fold_str("bodhi-\nsattva"), "bodhisattva");
        assert_eq!(fold_str("evaṁ me\nsutaṃ"), "evam me sutam");
        assert_eq!(fold_str("平成 8 年 12 月"), "平成8年12月");
        assert_eq!(fold_str("so 'ham"), "so ham");
    }

    #[test]
    fn devanagari_reads_as_romanised_sanskrit() {
        assert_eq!(fold_str("धर्मकायः"), fold_str("dharmakāyaḥ"));
        assert_eq!(
            fold_str("शून्यतां बोधिसत्त्व।"),
            fold_str("śūnyatāṃ bodhisattva")
        );
        assert_eq!(fold_str("ॐ १०"), "om 10");
        assert_eq!(fold_str("धर्म\nकाय"), "dharma kaya");
    }

    #[test]
    fn marks_record_what_was_dropped() {
        let mut f = Folder::default();
        let mut marks = Vec::new();
        for c in "守護。」摩賀，曩".chars() {
            f.push(c, &mut |e| marks.push(e.marks));
        }
        assert_eq!(marks, [0, 0, MARK_PUNCT | MARK_SENTENCE, 0, MARK_PUNCT]);
    }

    #[test]
    fn state_survives_packing() {
        let mut f = Folder::default();
        for c in "dharma, ".chars() {
            f.push(c, &mut |_| {});
        }
        let mut got = None;
        Folder::unpack(f.pack()).push('k', &mut |e| got = Some(e));
        assert!(got.is_some_and(|e| e.space && e.marks & MARK_PUNCT != 0));
    }

    #[test]
    fn harvard_kyoto_is_recognised_only_with_inner_capitals() {
        assert_eq!(
            harvard_kyoto_to_ascii("dharmakAya").as_deref(),
            Some("dharmakaya")
        );
        assert_eq!(harvard_kyoto_to_ascii("Dharma"), None);
    }
}
