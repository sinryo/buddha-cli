//! 研究論文の本文ファイルにある、書誌と印刷された頁。
//!
//! `scripts/import-jstage.py` が作る形で、頭に `citation:`・`pages:` の行があり、本文では
//! `[p.114]` だけの行が頁の変わり目を示す。この形でないファイルには何もしない。

/// J-STAGE の論文を置く `RESEARCH` の下の名前。
pub const JSTAGE: &str = "JSTAGE";

/// J-STAGE の論文が手元にあるか。真言宗全書などと同じく、無ければ検索の対象にしない。
pub fn jstage_available() -> bool {
    let dir = crate::path_resolver::research_root().join(JSTAGE);
    std::fs::read_dir(dir).is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.path().is_dir())))
}

/// `RESEARCH` に登録した置き場所のどれかが、外付けの disk が外れているなどで今は読めないか。
///
/// この間に索引を作り直して保存すると、disk を戻した後もその資料が引けない。
pub fn research_offline() -> bool {
    std::fs::read_dir(crate::path_resolver::research_root())
        .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.path().is_symlink() && !e.path().exists())))
}

/// 題名の索引に残っていても、本文が手元に無い論文か。
pub fn is_jstage_id(id: &str) -> bool {
    id.strip_prefix("RS:")
        .and_then(|s| s.split('/').next())
        .is_some_and(|s| s.eq_ignore_ascii_case(JSTAGE))
}

/// J-STAGE の論文だけを引く指定なのに、論文が手元に無いか。
pub fn jstage_missing(collection: Option<&str>, scope: &[String]) -> bool {
    let is = |s: &str| s.trim().eq_ignore_ascii_case(JSTAGE);
    let items = scope.iter().flat_map(|s| s.split(',')).map(str::trim);
    let mut wanted = items
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .peekable();
    let only = collection.is_some_and(is) || (wanted.peek().is_some() && wanted.all(is));
    only && !jstage_available()
}

fn page_mark(line: &str) -> Option<&str> {
    let page = line.trim_end().strip_prefix("[p.")?.strip_suffix(']')?;
    (!page.is_empty() && page.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(page)
}

/// 書誌や頁の変わり目を記すだけで、本文ではない行。
pub fn is_apparatus(line: &str) -> bool {
    page_mark(line).is_some()
        || ["citation: ", "pages: "]
            .iter()
            .any(|k| line.starts_with(k))
}

pub struct Article<'a> {
    text: &'a str,
    citation: &'a str,
    pages: Option<&'a str>,
}

impl<'a> Article<'a> {
    pub fn parse(text: &'a str) -> Option<Self> {
        let field = |name: &str| {
            text.lines()
                .take(8)
                .find_map(|l| l.strip_prefix(name))
                .map(str::trim)
        };
        Some(Self {
            text,
            citation: field("citation: ")?,
            pages: field("pages: "),
        })
    }

    /// 刊行年。`citation` の末尾の「、1994年」から読む。
    pub fn year(&self) -> Option<&'a str> {
        let year = self.citation.rsplit('、').next()?.strip_suffix('年')?;
        (year.len() == 4 && year.bytes().all(|b| b.is_ascii_digit())).then_some(year)
    }

    /// ファイルの `from` 行から `to` 行までの、印刷された頁（`114` か `114-115`）。
    pub fn printed(&self, from: usize, to: usize) -> Option<String> {
        let mut now = None;
        let (mut first, mut last) = (None, None);
        for (n, line) in (1..=to.max(from)).zip(self.text.lines()) {
            let mark = page_mark(line);
            now = mark.or(now);
            // 変わり目の行そのものには本文が無い。
            if n >= from && now.is_some() && (mark.is_none() || n == from) {
                first = first.or(now);
                last = now;
            }
        }
        let (first, last) = (first?, last?);
        Some(if first == last {
            first.to_string()
        } else {
            format!("{first}-{last}")
        })
    }

    /// 出典の表記。頁が分からないときは、論文全体の頁を付ける。
    pub fn citation(&self, printed: Option<&str>) -> String {
        match printed.or(self.pages) {
            Some(p) => format!("{}、{p}頁", self.citation),
            None => self.citation.to_string(),
        }
    }
}

/// 論文のファイルなら、著者・題名・掲載誌を並べた出典。頭だけを読む。
pub fn cited_in(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    if path.extension()? != "txt" {
        return None;
    }
    let mut head = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(4096).read_to_end(&mut head).ok()?;
    let head = String::from_utf8_lossy(&head);
    Article::parse(&head).map(|a| a.citation(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# 行為論\nTheory of Acts\nauthor: 林隆嗣\ncitation: 林隆嗣「行為論」『印度學佛教學研究』42(2)、1994年\npages: 950-948\n\n[p.950]\n一\n二\n[p.949]\n三\n";

    #[test]
    fn cites_the_printed_page_of_a_line() {
        let a = Article::parse(TEXT).unwrap();
        assert_eq!(a.year(), Some("1994"));
        assert_eq!(a.printed(8, 9).as_deref(), Some("950"));
        assert_eq!(a.printed(9, 11).as_deref(), Some("950-949"));
        assert_eq!(a.printed(1, 1), None);
        assert_eq!(
            a.citation(a.printed(11, 11).as_deref()),
            "林隆嗣「行為論」『印度學佛教學研究』42(2)、1994年、949頁"
        );
        assert!(a.citation(None).ends_with("、950-948頁"));
        assert!(Article::parse("# 覚え書き\n本文").is_none());
        assert!(is_apparatus("[p.L18]") && !is_apparatus("[p. 3] を見よ"));
    }
}
