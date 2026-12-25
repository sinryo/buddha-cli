//! 元のファイルの各位置（`<lb>` や行の頭）までに、取り出した本文が何字あるかを数える。
//!
//! 位置ごとに本文を取り出し直すと、大きな経典では数十回の読み直しになる。位置に目印を埋めた
//! XML から一度だけ取り出し、目印の前の字数をまとめて数える。取り出しで消えた目印（ヘッダーや
//! 読み飛ばす割注の中）は分からないままにして、呼ぶ側がその位置だけを数え直す。

const OPEN: char = '\u{FDD0}';
/// 番号を表す16字。目印は `OPEN` と、この字の5桁。
const DIGIT: u32 = 0xFDD1;
const WIDTH: u32 = 5;

/// `at`（昇順）に目印を入れる。タグの途中の位置は、そのタグの前に置く。
fn mark(xml: &str, at: &[usize], plain: bool) -> String {
    let bytes = xml.as_bytes();
    let mut out = String::with_capacity(xml.len() + at.len() * 18);
    let mut done = 0;
    let mut tag = 0..0;
    for (i, p) in at.iter().enumerate() {
        let mut to = *p;
        if !plain {
            // 直前に開いたタグを、位置を追い越すまで読み進める。
            let mut next = tag.start.max(done);
            while let Some(open) = memchr::memchr(b'<', &bytes[next..to]).map(|k| next + k) {
                let close = if xml[open..].starts_with("<!--") {
                    xml[open..].find("-->").map(|k| open + k + 3)
                } else {
                    memchr::memchr(b'>', &bytes[open..]).map(|k| open + k + 1)
                };
                tag = open..close.unwrap_or(bytes.len());
                next = tag.end;
                if next >= to {
                    break;
                }
            }
            if tag.start < to && to < tag.end {
                to = tag.start;
            }
        }
        let to = to.max(done);
        out.push_str(&xml[done..to]);
        done = to;
        out.push(OPEN);
        for k in (0..WIDTH).rev() {
            let digit = (i as u32 >> (4 * k)) & 15;
            out.extend(char::from_u32(DIGIT + digit));
        }
    }
    out.push_str(&xml[done..]);
    out
}

/// 各位置までの字数。`count` は一片の字数を数え、`extract` は XML から本文を取り出す。
pub(crate) fn before(
    xml: &str,
    at: &[usize],
    plain: bool,
    extract: impl Fn(&str) -> String,
    count: impl Fn(&str) -> usize,
) -> Vec<Option<usize>> {
    let mut out = vec![None; at.len()];
    if at.is_empty() || at.len() >= 1 << (4 * WIDTH) {
        return out;
    }
    let text = extract(&mark(xml, at, plain));
    let mut parts = text.split(OPEN);
    let mut total = parts.next().map_or(0, &count);
    for part in parts {
        let mut chars = part.chars();
        let id = (0..WIDTH).try_fold(0u32, |n, _| {
            let digit = (chars.next()? as u32)
                .checked_sub(DIGIT)
                .filter(|d| *d < 16)?;
            Some(n << 4 | digit)
        });
        let Some(slot) = id.and_then(|i| out.get_mut(i as usize)) else {
            // 目印が壊れていれば、どの位置も数え直してもらう。
            return vec![None; at.len()];
        };
        *slot = Some(total);
        total += count(chars.as_str());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_count_the_text_before_each_position() {
        let xml = "<a>一二\n<b\nn=\"1\"/>三<!-- < \n -->四\n五</a>";
        let at: Vec<usize> = xml.match_indices('\n').map(|(p, _)| p + 1).collect();
        let strip = |s: &str| {
            let mut out = String::new();
            let mut depth = false;
            for c in s.replace("<!-- < \n -->", "").chars() {
                match c {
                    '<' => depth = true,
                    '>' => depth = false,
                    c if !depth => out.push(c),
                    _ => {}
                }
            }
            out
        };
        let count = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).count();
        assert_eq!(
            before(xml, &at, false, strip, count),
            vec![Some(2), Some(2), Some(3), Some(4)]
        );
    }
}
