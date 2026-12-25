//! 文献の分類・時代と、それによる絞り込み。

use super::index::{Doc, Index};
use crate::print_corpus;
use crate::text_utils::fold_cjk_variants;
use std::collections::HashMap;
use std::sync::OnceLock;

/// 大正蔵の経番号から部名を出す。
pub fn taisho_division(no: u32) -> &'static str {
    match no {
        1..=151 => "阿含部",
        152..=219 => "本緣部",
        220..=261 => "般若部",
        262..=277 => "法華部",
        278..=309 => "華嚴部",
        310..=373 => "寶積部",
        374..=396 => "涅槃部",
        397..=424 => "大集部",
        425..=847 => "經集部",
        848..=1420 => "密教部",
        1421..=1504 => "律部",
        1505..=1535 => "釋經論部",
        1536..=1563 => "毘曇部",
        1564..=1578 => "中觀部",
        1579..=1627 => "瑜伽部",
        1628..=1692 => "論集部",
        1693..=1803 => "經疏部",
        1804..=1815 => "律疏部",
        1816..=1850 => "論疏部",
        1851..=2025 => "諸宗部",
        2026..=2120 => "史傳部",
        2121..=2136 => "事彙部",
        2137..=2144 => "外教部",
        2145..=2184 => "目錄部",
        2185..=2245 => "續經疏部",
        2246..=2248 => "續律疏部",
        2249..=2295 => "續論疏部",
        2296..=2700 => "續諸宗部",
        2701..=2731 => "悉曇部",
        2732..=2864 => "古逸部",
        2865..=2920 => "疑似部",
        _ => "その他",
    }
}

fn cbeta_canon(id: &str) -> &'static str {
    let canon: String = id.chars().take_while(char::is_ascii_alphabetic).collect();
    match canon.as_str() {
        "X" => "卍續藏",
        "A" => "金藏",
        "B" => "大藏經補編",
        "C" => "中華藏",
        "D" => "國圖善本",
        "F" => "房山石經",
        "G" => "佛教大藏經",
        "GA" | "GB" => "佛寺史志",
        "I" => "北朝造像",
        "J" => "嘉興藏",
        "K" => "高麗藏",
        "L" => "乾隆藏",
        "LC" => "呂澂著作集",
        "M" => "卍正藏",
        "N" => "漢譯南傳",
        "P" => "永樂北藏",
        "S" => "宋藏遺珍",
        "TX" => "太虛全書",
        "U" => "洪武南藏",
        "Y" => "印順著作集",
        "ZS" => "正史佛教",
        "ZW" => "藏外佛教",
        "CC" => "CBETA選集",
        _ => "その他",
    }
}

fn taisho_number(id: &str) -> Option<u32> {
    let (vol, no) = id.strip_prefix('T')?.split_once('n')?;
    vol.parse::<u32>().ok()?;
    number_and_branch(no).map(|(n, _)| n)
}

/// `2203A` を番号と枝番に分ける。枝番は無いこともある。
fn number_and_branch(s: &str) -> Option<(u32, &str)> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    Some((s[..end].parse().ok()?, &s[end..]))
}

/// 部類。大正蔵は部名、ほかの漢文蔵は蔵名、研究資料は集録名。
pub fn division(source: &str, id: &str) -> String {
    match source {
        "cbeta" => match taisho_number(id) {
            Some(n) => taisho_division(n).to_string(),
            None => cbeta_canon(id).to_string(),
        },
        "research" => id
            .trim_start_matches("RS:")
            .split('/')
            .next()
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

/// 訳者・撰者の欄の頭にある王朝名と、並べるための年。
const ERAS: &[(&str, &str, i32)] = &[
    ("後漢", "後漢", 25),
    ("曹魏", "三國", 220),
    ("吳", "三國", 222),
    ("西晉", "西晉", 265),
    ("東晉", "東晉", 317),
    ("前秦", "五胡十六國", 351),
    ("符秦", "五胡十六國", 351),
    ("苻秦", "五胡十六國", 351),
    ("姚秦", "五胡十六國", 384),
    ("後秦", "五胡十六國", 384),
    ("西秦", "五胡十六國", 385),
    ("乞伏秦", "五胡十六國", 385),
    ("北涼", "五胡十六國", 397),
    ("劉宋", "南北朝", 420),
    ("蕭齊", "南北朝", 479),
    ("南齊", "南北朝", 479),
    ("元魏", "南北朝", 386),
    ("後魏", "南北朝", 386),
    ("北魏", "南北朝", 386),
    ("東魏", "南北朝", 534),
    ("高齊", "南北朝", 550),
    ("北齊", "南北朝", 550),
    ("梁", "南北朝", 502),
    ("北周", "南北朝", 557),
    ("宇文周", "南北朝", 557),
    ("陳", "南北朝", 557),
    ("隋", "隋", 581),
    ("唐", "唐", 618),
    ("新羅", "新羅", 650),
    ("渤海", "唐", 750),
    ("日本", "日本", 800),
    ("後唐", "五代", 923),
    ("後晉", "五代", 936),
    ("南唐", "五代", 937),
    ("後周", "五代", 951),
    ("五代", "五代", 907),
    ("遼", "遼", 916),
    ("高麗", "高麗", 918),
    ("宋", "宋", 960),
    ("西夏", "宋", 1038),
    ("金", "金", 1115),
    ("元", "元", 1271),
    ("明", "明", 1368),
    ("朝鮮", "朝鮮", 1392),
    ("清", "清", 1636),
    ("民國", "民國", 1912),
];

/// 日本の著者の生年。J-STAGE の論文に記された生没年から採った。年代順に並べるためだけに使う。
/// 同名の人がいて決められない著者は入れない。
const JAPANESE: [(&str, i32); 123] = [
    ("聖徳太子", 574),
    ("善珠", 723),
    ("明一", 728),
    ("護命", 750),
    ("安澄", 763),
    ("最澄", 767),
    ("空海", 774),
    ("弘法大師", 774),
    ("光定", 779),
    ("義眞", 781),
    ("實慧", 786),
    ("圓仁", 794),
    ("眞濟", 800),
    ("藤原良房", 804),
    ("宗叡", 809),
    ("圓珍", 814),
    ("安然", 841),
    ("觀賢", 853),
    ("淳祐", 890),
    ("元杲", 914),
    ("増賀", 917),
    ("眞興", 934),
    ("中算", 935),
    ("源信", 942),
    ("仁海", 951),
    ("覺超", 960),
    ("皇慶", 977),
    ("成尊", 1012),
    ("長宴", 1016),
    ("濟暹", 1025),
    ("澄豪", 1049),
    ("嚴覺", 1056),
    ("眞源", 1064),
    ("忠尋", 1065),
    ("眞譽", 1069),
    ("永嚴", 1075),
    ("寛信", 1084),
    ("珍海", 1091),
    ("元海", 1093),
    ("覺鑁", 1095),
    ("景雅", 1103),
    ("藏俊", 1104),
    ("實運", 1105),
    ("心覺", 1117),
    ("興然", 1121),
    ("證眞", 1124),
    ("源空", 1133),
    ("勝賢", 1138),
    ("榮西", 1141),
    ("守覺", 1150),
    ("貞慶", 1155),
    ("成賢", 1162),
    ("靜遍", 1166),
    ("榮然", 1171),
    ("高辨", 1173),
    ("親鸞", 1173),
    ("實賢", 1176),
    ("道範", 1178),
    ("孤雲懷奘", 1198),
    ("良忠", 1199),
    ("道元", 1200),
    ("叡尊", 1201),
    ("宗性", 1202),
    ("蘭溪道隆", 1213),
    ("日蓮", 1222),
    ("賴瑜", 1226),
    ("頼瑜", 1226),
    ("子元祖元", 1226),
    ("元瑜", 1228),
    ("南浦紹明", 1235),
    ("道教顯意", 1238),
    ("凝然", 1240),
    ("我寶", 1240),
    ("日興", 1246),
    ("日向", 1253),
    ("審乘", 1258),
    ("信堅", 1259),
    ("瑩山紹瑾", 1264),
    ("覺如", 1270),
    ("宥範", 1270),
    ("湛叡", 1271),
    ("夢窻疎石", 1275),
    ("光宗", 1276),
    ("榮海", 1278),
    ("頼寶", 1279),
    ("惠鎭", 1281),
    ("存覺", 1290),
    ("照遠", 1302),
    ("杲寶", 1306),
    ("聖憲", 1307),
    ("仁空", 1309),
    ("賢寶", 1333),
    ("長覺", 1340),
    ("宥快", 1345),
    ("貞舜", 1353),
    ("成雄", 1381),
    ("雪江宗深", 1408),
    ("特芳禪傑", 1419),
    ("印融", 1435),
    ("頼譽", 1459),
    ("隱元", 1592),
    ("運敞", 1614),
    ("運敝", 1614),
    ("卍山道白", 1636),
    ("淨嚴", 1639),
    ("覺眼", 1643),
    ("天桂", 1648),
    ("無著道忠", 1653),
    ("鳳潭", 1659),
    ("慧光", 1666),
    ("曇寂", 1674),
    ("湛慧", 1676),
    ("面山瑞芳", 1683),
    ("白隱", 1685),
    ("指月慧印", 1689),
    ("妙瑞", 1696),
    ("普寂", 1707),
    ("慈雲", 1718),
    ("基辨", 1718),
    ("法住", 1723),
    ("敬光", 1740),
    ("快道", 1751),
    ("得仁", 1771),
];

/// 生年の分からない日本の著者は、分かる著者の後ろに並べる。
const JAPAN_UNDATED: i32 = 1900;

/// 論文の刊行年をまとめる区分。
const DECADES: [&str; 14] = [
    "1900年代",
    "1910年代",
    "1920年代",
    "1930年代",
    "1940年代",
    "1950年代",
    "1960年代",
    "1970年代",
    "1980年代",
    "1990年代",
    "2000年代",
    "2010年代",
    "2020年代",
    "2030年代",
];

/// 王朝名の表示と、おおよその始まりの年。論文は刊行の年代と年。どちらも無ければ `None`。
pub fn era(author: &str) -> Option<(&'static str, i32)> {
    let head = author.split_whitespace().next()?;
    if let Some(year) = head.parse::<i32>().ok().filter(|y| *y >= 1900) {
        return DECADES
            .get((year - 1900) as usize / 10)
            .map(|name| (*name, year));
    }
    ERAS.iter()
        .find(|(k, ..)| *k == head)
        .map(|(_, name, year)| (*name, *year))
        .or_else(|| birth_year(head).map(|_| ("日本", 800)))
}

fn birth_year(name: &str) -> Option<i32> {
    static NAMES: OnceLock<Vec<(String, i32)>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let folded = JAPANESE.iter().map(|(n, y)| (fold_cjk_variants(n), *y));
        folded.collect()
    });
    let name = fold_cjk_variants(name);
    let found = names.iter().find(|(n, _)| name.starts_with(n.as_str()));
    found.map(|(_, year)| *year)
}

/// 年代順に並べるときの年。日本の著者は生年、ほかは `era` と同じ。
pub fn year(author: &str) -> Option<i32> {
    let (name, year) = era(author)?;
    if name != "日本" {
        return Some(year);
    }
    let person = author.trim_start().trim_start_matches("日本").trim_start();
    Some(birth_year(person).unwrap_or(JAPAN_UNDATED))
}

/// 一つの文献の見出し。活字叢書は頁ではなく作品を単位にする。
#[derive(Debug, Clone, Default)]
pub struct Work {
    pub key: String,
    pub title: String,
    pub author: String,
}

type SharedPages = HashMap<u32, Vec<(usize, Work)>>;

/// 活字叢書の各頁が属する作品と、二つ以上の作品が載る頁。
fn print_works(index: &Index) -> (Vec<Work>, SharedPages) {
    let Some(corpus) = print_corpus::corpus(&index.source) else {
        return Default::default();
    };
    let catalog = corpus.catalog_at(&index.root);
    let work = |w: &crate::ShinzenWorkEntry| Work {
        key: w.id.clone(),
        title: w.title.clone(),
        author: w.author.clone().unwrap_or_default(),
    };
    let mut shared = SharedPages::new();
    let mut first = Vec::with_capacity(index.doc_count());
    for i in 0..index.doc_count() as u32 {
        let page = corpus.parse_page_id(index.doc(i).id);
        let page = page.map(|(v, p)| (v, p.to_string()));
        let at = |line| {
            let (v, p) = page.as_ref()?;
            catalog.work_at(v, p, line).map(work)
        };
        first.push(at(None).unwrap_or_default());
        let here = page.as_ref().and_then(|(v, p)| catalog.page(v, p));
        if let Some(here) = here.filter(|r| r.works.len() > 1) {
            let starts = here.works.iter().map(|(line, _)| *line);
            let parts = starts.filter_map(|line| Some((line, at(Some(line))?)));
            shared.insert(i, parts.collect());
        }
    }
    (first, shared)
}

/// 題名との突き合わせと、作品ごとの集計のための表。
pub struct Titles {
    pub folded: Vec<String>,
    /// 活字叢書だけ。ほかは空。頁の途中から別の作品が始まるときは、頁頭の作品。
    pub works: Vec<Work>,
    /// 二つ以上の作品が載る頁の、各作品が始まる行。
    pub shared: HashMap<u32, Vec<(usize, Work)>>,
}

impl Titles {
    pub fn new(index: &Index) -> Self {
        let (works, shared) = print_works(index);
        let folded = (0..index.doc_count())
            .map(|i| match works.get(i) {
                Some(w) => super::fold::fold_str(&w.title),
                None => super::fold::fold_str(index.doc(i as u32).title),
            })
            .collect();
        Self {
            folded,
            works,
            shared,
        }
    }
}

/// 当たりが `Scope` の範囲に入るかを調べる。文献ごとの答えを覚えておく。
pub struct Filter<'a> {
    index: &'a Index,
    scope: &'a Scope,
    known: HashMap<u32, bool>,
}

impl<'a> Filter<'a> {
    pub fn new(index: &'a Index, scope: &'a Scope) -> Self {
        Self {
            index,
            scope,
            known: HashMap::new(),
        }
    }

    pub fn accepts(&mut self, doc: u32, start: u32, end: u32) -> bool {
        if self.scope.is_empty() {
            return true;
        }
        let (index, titles) = (self.index, self.index.titles());
        let accepts =
            |work: Option<&Work>| self.scope.accepts(&index.source, &index.doc(doc), work);
        let Some(parts) = titles.shared.get(&doc) else {
            let known = self.known.entry(doc);
            return *known.or_insert_with(|| accepts(titles.works.get(doc as usize)));
        };
        // 頁の途中で作品が変わる。当たりのある行の作品で決める。
        let line = super::query::show(index, &super::query::Hit { start, end }, 0).line_number;
        let line = line.unwrap_or(0);
        let part = parts.iter().rev().find(|(from, _)| *from <= line);
        accepts(part.or(parts.first()).map(|(_, w)| w))
    }
}

/// `T18`・`T18n0848`・`密教部`・`不空`・`唐`・`大日經` のような指定。どれか一つに合えば残す。
#[derive(Debug, Clone, Default)]
pub struct Scope {
    items: Vec<(String, bool)>,
    /// 研究資料の収録集。`items` とは別に、必ず満たす。
    collection: Option<String>,
}

impl Scope {
    pub fn parse(items: &[String]) -> Self {
        Self {
            items: items
                .iter()
                .flat_map(|s| s.split([',', '、', '|']))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| match s.strip_prefix('-') {
                    Some(s) => (s.to_string(), false),
                    None => (s.to_string(), true),
                })
                .collect(),
            collection: None,
        }
    }

    pub fn within_collection(mut self, name: Option<&str>) -> Self {
        self.collection = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self
    }

    /// 索引に残っていても、本文が手元から無くなった論文は除く。
    pub fn installed(mut self, source: &str) -> Self {
        if source == "research" && !crate::article::jstage_available() {
            self.items.push((crate::article::JSTAGE.into(), false));
        }
        self
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.collection.is_none()
    }

    pub fn accepts(&self, source: &str, doc: &Doc<'_>, work: Option<&Work>) -> bool {
        if let Some(c) = &self.collection {
            if !division(source, doc.id).eq_ignore_ascii_case(c) {
                return false;
            }
        }
        let title = work.map_or(doc.title, |w| w.title.as_str());
        let author = work.map_or(doc.author, |w| w.author.as_str());
        let hit = |s: &str| {
            let id = doc.id.trim_start_matches("RS:");
            let key = s.trim_start_matches("RS:");
            let ascii = key.is_ascii();
            if ascii
                && id.len() >= key.len()
                && id.is_char_boundary(key.len())
                && id[..key.len()].eq_ignore_ascii_case(key)
            {
                // `T1` が `T10` に当たらないよう、数字の途中では切らない。`T18` は巻、`X` は蔵。
                let next = id[key.len()..].chars().next();
                let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
                let letter = |c: Option<char>| c.is_some_and(|c| c.is_ascii_uppercase());
                let last = key.chars().next_back();
                if !(digit(last) && digit(next)) && !(letter(last) && letter(next)) {
                    return true;
                }
            }
            // 作品 ID と、巻を略した大正蔵番号（`T0848`・`T848`・`T2203A`）。
            if work.is_some_and(|w| w.key.eq_ignore_ascii_case(key)) {
                return true;
            }
            let wanted = key
                .strip_prefix(['T', 't'])
                .and_then(number_and_branch)
                .filter(|(n, _)| *n >= 100 || key.len() >= 4);
            let own = taisho_number(id).and(id.split_once('n'));
            if let (Some((n, branch)), Some((no, own_branch))) =
                (wanted, own.and_then(|(_, no)| number_and_branch(no)))
            {
                if n == no && (branch.is_empty() || branch.eq_ignore_ascii_case(own_branch)) {
                    return true;
                }
            }
            if division(source, doc.id) == s {
                return true;
            }
            if era(author).is_some_and(|(name, _)| name == s)
                || author.split_whitespace().next() == Some(s)
            {
                return true;
            }
            let f = super::fold::fold_str(s);
            f.chars().count() >= 2
                && (super::fold::fold_str(title).contains(&f)
                    || super::fold::fold_str(author).contains(&f))
        };
        let wants = self.items.iter().any(|(_, yes)| *yes);
        (!wants || self.items.iter().any(|(s, yes)| *yes && hit(s)))
            && !self.items.iter().any(|(s, yes)| !*yes && hit(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_understands_ids_divisions_eras_and_names() {
        let doc = Doc {
            id: "T18n0848",
            rel_path: "",
            title: "大毘盧遮那成佛神變加持經",
            author: "唐 善無畏．一行譯",
            mtime: 0,
            size: 0,
        };
        let yes = |s: &str| Scope::parse(&[s.to_string()]).accepts("cbeta", &doc, None);
        for s in [
            "T18",
            "t18n0848",
            "T0848",
            "T848",
            "T",
            "密教部",
            "唐",
            "善無畏",
            "大毗盧遮那",
            "T17,T18",
        ] {
            assert!(yes(s), "{s}");
        }
        for s in ["T1", "T17", "TX", "般若部", "宋", "不空", "-T18", "T,-唐"] {
            assert!(!yes(s), "{s}");
        }
        // 枝番があれば、その冊だけに絞る。
        let branch = Doc {
            id: "T05n0220b",
            ..doc
        };
        let yes = |s: &str| Scope::parse(&[s.to_string()]).accepts("cbeta", &branch, None);
        for s in ["T0220", "T0220b", "T220B", "T05n0220b"] {
            assert!(yes(s), "{s}");
        }
        for s in ["T0220a", "T22", "T022", "T0220bc", "T0221"] {
            assert!(!yes(s), "{s}");
        }
        assert_eq!(division("cbeta", "X01n0001"), "卍續藏");
        assert_eq!(era("姚秦 鳩摩羅什譯"), Some(("五胡十六國", 384)));
        assert_eq!(era("1994 林隆嗣"), Some(("1990年代", 1994)));
        // 活字叢書の著者には国名が付かない。伝承上の著者は年代を決めない。
        assert_eq!(era("空海"), Some(("日本", 800)));
        assert_eq!(era("傳空海"), None);
        assert_eq!(year("日本 空海撰"), Some(774));
        assert_eq!(year("日本 頼瑜"), year("賴瑜"));
        assert!(year("日本 覺鑁") < year("日本") && year("唐 善無畏譯") < year("空海"));
    }
}
