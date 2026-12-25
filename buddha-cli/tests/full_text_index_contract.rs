//! 全文索引（`<source>-concord.bin`）を作ったときの、検索・出典さがし・引用照合の約束。
//! CLI・MCP・常駐のどこから引いても同じ結果になることも確かめる。

use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Corpus(PathBuf);

impl Corpus {
    fn new() -> Self {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target");
        std::fs::create_dir_all(&base).unwrap();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        // 常駐の socket はパスの長さに限りがあるので、短い名前にする。
        let root = base
            .canonicalize()
            .unwrap()
            .join(format!("ft-{}-{n}", std::process::id()));
        let c = Self(root);
        c.put(
            "xml-p5/T/T18/T18n0848.xml",
            r##"<TEI><teiHeader><fileDesc><titleStmt><title level="m">大毘盧遮那成佛神變加持經</title><author>唐 善無畏共一行譯</author></titleStmt></fileDesc><witness xml:id="wit1">【宋】</witness></teiHeader>
<text><body><p>
<lb n="0001b29" ed="T"/>祕密主！菩提心為因，悲為根
<lb n="0001c01" ed="T"/>本，方便為究竟。云<anchor xml:id="beg1"/>何<anchor xml:id="end1"/>菩提<note place="inline">謂覺</note>謂如實知自心<anchor xml:id="nkr_note_orig_1"/>。
<lb n="0001c02" ed="T"/>爾時世尊。大日如來。
</p></body><back><app from="#beg1" to="#end1"><lem>何</lem><rdg wit="#wit1">曷</rdg></app>
<note n="1" type="orig" place="foot text" target="#nkr_note_orig_1">自心實相即是菩提心之異名也</note>
<note n="2" type="orig" place="foot text" target="#nkr_note_orig_1">心＝身【宋】</note></back></text></TEI>"##,
        );
        for (n, text) in [("a", "初會說般若波羅蜜多"), ("b", "第二會廣明五蘊皆空之義")]
        {
            c.put(
                &format!("xml-p5/T/T05/T05n0220{n}.xml"),
                &format!(
                    "<TEI><teiHeader><title level=\"m\">大般若經{n}</title><author>唐 玄奘譯</author></teiHeader>\n<text><body><p>\n<lb n=\"0001a01\" ed=\"T\"/>{text}。\n</p></body></text></TEI>"
                ),
            );
        }
        for (page, text) in [
            ("6", "六大<add>ノ</add>無礙常瑜伽ナリ薄伽梵遍照如來以五"),
            ("7", "智所成四種法身説法"),
        ] {
            c.put(
                &format!("SHINZEN/kunten_tei_xml/volume_13_page_00{page}.xml"),
                &format!("<TEI><text><body><lb n=\"1\"/>{text}</body></text></TEI>"),
            );
        }
        c.put(
            "GRETIL/1_sanskr/tei/sa_test.xml",
            "<TEI><teiHeader><title>Hevajratantra</title><author>Anonymous</author></teiHeader>\n<text><body>\n<p>akaniṣṭhabhavane viharati sma saṃghena</p>\n<p>bhasmīkuryatkulāni tu</p>\n</body></text></TEI>",
        );
        for (id, author, text) in [
            (
                "T02n0125",
                "東晉 瞿曇僧伽提婆譯",
                "諸惡莫作諸善奉行自淨其意是諸佛教",
            ),
            ("T46n1915", "隋 智顗述", "諸惡莫作衆善奉行自淨其意是諸佛教"),
        ] {
            let volume = &id[..3];
            c.put(
                &format!("xml-p5/T/{volume}/{id}.xml"),
                &format!("<TEI xml:id=\"{id}\"><teiHeader><fileDesc><titleStmt><title level=\"m\">{id}</title><author>{author}</author></titleStmt></fileDesc></teiHeader><text><body><p><lb n=\"0001b29\" ed=\"T\"/>{text}</p></body></text></TEI>"),
            );
        }
        // SAT から取り込んだ日本撰述部。二つめの巻は、行の番号が分からない。
        c.put(
            "SAT/T/T77/T77n2428.xml",
            r#"<TEI xml:id="T77n2428"><teiHeader><fileDesc><titleStmt><title level="m">卽身成佛義</title><author>日本 空海</author></titleStmt></fileDesc></teiHeader>
<text><body><p>
<lb n="0381c17" ed="T"/>頌曰六大無礙常瑜伽
<lb n="0381c18" ed="T"/>四種曼荼各不離
<lb n="0382a~0390c" ed="T"/>三密加持速疾顯
</p></body></text></TEI>"#,
        );
        c.put(
            "RESEARCH/JSTAGE/ibk/42_950.txt",
            "# 行為論の研究\nTheory of Acts\nauthor: 林隆嗣\ncitation: 林隆嗣「行為論の研究」『印度學佛教學研究』42(2)、1994年\npages: 950-948\ndoi: https://doi.org/10.0/x\n\n[p.950]\n三業のうち意業が\n[p.949]\n最も重いとされる理由を考える。\n",
        );
        c.run(&["index-rebuild", "--source", "all"]);
        for source in ["cbeta", "shinzen", "gretil", "research"] {
            assert!(
                c.0.join(format!("cache/{source}-concord.bin")).is_file(),
                "{source}"
            );
        }
        c
    }

    fn put(&self, path: &str, body: &str) {
        let p = self.0.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn command(&self) -> Command {
        let mut c = Command::new(
            std::env::var("BUDDHA_CONTRACT_BIN")
                .unwrap_or_else(|_| env!("CARGO_BIN_EXE_buddha").into()),
        );
        c.env("BUDDHA_DIR", &self.0);
        for name in [
            "BUDDHA_SHINZEN_DIR",
            "BUDDHA_SHOKU_SHINZEN_DIR",
            "BUDDHA_KOBO_ZENSHU_DIR",
            "BUDDHA_TEIHON_KOBO_ZENSHU_DIR",
            "BUDDHA_RESEARCH_DIR",
        ] {
            c.env_remove(name);
        }
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = self.command().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        let v: Value = serde_json::from_slice(&self.run(&args).stdout).unwrap();
        v["result"]["_meta"].clone()
    }

    fn search(&self, source: &str, query: &str, more: &[&str]) -> Value {
        let mut args = vec!["search", query, "--source", source];
        args.extend(more);
        self.json(&args)
    }

    fn mcp(&self, name: &str, arguments: Value) -> Value {
        let mut child = self
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["id"] == 1)
            .unwrap()["result"]
            .clone()
    }
}

impl Drop for Corpus {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn ids(group: &Value) -> Vec<&str> {
    group["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["file_id"].as_str())
        .collect()
}

fn first(group: &Value) -> &Value {
    &group["results"][0]["matches"][0]
}

#[test]
fn phrases_cross_lines_punctuation_and_script_variants() {
    let c = Corpus::new();
    // 行と句読点をまたぎ、新字体・異体字で書いても当たる。
    let g = c.search("cbeta", "悲為根本方便為究竟", &[]);
    assert_eq!(ids(&g), ["T18n0848"]);
    assert_eq!(g["matchMode"], "phrase");
    assert_eq!(
        (&first(&g)["lb"], &first(&g)["lb_end"]),
        (&json!("0001b29"), &json!("0001c01"))
    );
    assert_eq!(
        ids(&c.search("cbeta", "秘密主菩提心為因", &[])),
        ["T18n0848"]
    );
    // 送り仮名は、付けても付けなくても当たる。
    for q in ["六大無礙", "六大ノ無礙"] {
        assert_eq!(ids(&c.search("shinzen", q, &[])), ["SZ13p0006"], "{q}");
    }
    // 頁をまたぐ句は、始まる頁で当たり、続きの字も見せる。
    let g = c.search("shinzen", "以五智所成四種法身", &[]);
    assert_eq!(ids(&g), ["SZ13p0006"]);
    assert_eq!(first(&g)["highlight"], "以五智所成四種法身");
}

#[test]
fn notes_and_other_editions_are_searchable_and_labelled() {
    let c = Corpus::new();
    let g = c.search("cbeta", "云曷菩提", &[]);
    assert_eq!(first(&g)["matchedIn"], "variant");
    assert!(first(&g)["context"].as_str().unwrap().contains("【宋】"));
    // 脚注の本文は引けるが、版の違いだけを記した注は入れない。
    let g = c.search("cbeta", "即是菩提心之異名", &[]);
    assert_eq!(first(&g)["matchedIn"], "note");
    assert!(ids(&c.search("cbeta", "心身宋", &[])).is_empty());
    // 割注は、前後の本文と続けて書いても、本文だけを続けて書いても当たる。
    for q in ["何菩提謂覺謂如實", "何菩提謂如實"] {
        assert_eq!(ids(&c.search("cbeta", q, &[])), ["T18n0848"], "{q}");
    }
    // 異読や割注に添えた前後の本文を、二重に数えない。
    assert_eq!(c.search("cbeta", "如實知自心", &[])["totalMatches"], 1);
}

#[test]
fn words_exclusion_scope_and_patterns_narrow_the_search() {
    let c = Corpus::new();
    let near = c.search("cbeta", "菩提心 究竟", &[]);
    assert_eq!(
        (ids(&near), &near["matchMode"]),
        (vec!["T18n0848"], &json!("near"))
    );
    assert!(ids(&c.search("cbeta", "菩提心 究竟 -世尊", &[])).is_empty());
    assert_eq!(
        ids(&c.search("cbeta", "般若|菩提心", &["--in", "T0220"])),
        ["T05n0220a"]
    );
    assert_eq!(
        ids(&c.search("cbeta", "般若|菩提心", &["--in", "密教部"])),
        ["T18n0848"]
    );
    for q in ["菩提心.{0,8}根本", "為因.悲為", "菩提心[^。]{0,12}究竟"] {
        assert_eq!(ids(&c.search("cbeta", q, &[])), ["T18n0848"], "{q}");
    }
    assert!(ids(&c.search("cbeta", "究竟[^。]{0,12}菩提", &[])).is_empty());
}

#[test]
fn romanised_words_match_inside_compounds_and_across_sandhi() {
    let c = Corpus::new();
    for q in [
        "akaniṣṭha",
        "akanistha",
        "अकनिष्ठ",
        "saṅghena",
        "bhasmīkuryat kulāni",
        "Hevajra",
    ] {
        assert_eq!(ids(&c.search("gretil", q, &[])), ["sa_test"], "{q}");
    }
    let g = c.search("gretil", "akaniṣṭhā", &[]);
    assert_eq!(g["ignoredDiacritics"], true);
}

#[test]
fn a_miss_offers_the_closest_wording_and_trace_finds_the_source() {
    let c = Corpus::new();
    let v = c.search("cbeta", "菩提心為因大慈為根本", &[]);
    let closest = v["closest"].as_array().map_or(&v["closest"], |l| &l[0]);
    assert_eq!(closest["results"][0]["file_id"], "T18n0848", "{v}");
    assert!(closest["results"][0]["similarity"].as_f64().unwrap() > 0.6);

    let t = c.json(&[
        "trace",
        "經に菩提心為因悲為根本方便為究竟と説く",
        "--source",
        "cbeta",
    ]);
    assert_eq!(t["passages"][0]["file_id"], "T18n0848", "{t}");
}

#[test]
fn verify_points_to_where_a_quote_really_is() {
    let c = Corpus::new();
    let verify = |id: &str, quote: &str| c.json(&["verify", "--id", id, "--quote", quote]);
    // 分冊の経典は、引用のある冊を答える。
    let v = verify("T0220", "廣明五蘊皆空之義");
    assert_eq!(
        (&v["status"], &v["id"]),
        (&json!("exact"), &json!("T05n0220b"))
    );
    // 別の経典の文なら、その経典を示す。
    let v = verify("T0220", "菩提心為因悲為根本");
    assert_eq!(v["status"], "not_found");
    assert_eq!(v["elsewhere"][0]["id"], "T18n0848");
    // 字句が少し違うなら、その本文の近い箇所を示す。
    let v = verify("T0848", "菩提心為因大悲為根方便為究竟");
    assert_eq!(v["closestInText"]["lb"], "0001b29");
    // 次の頁へ続く引用も、全文で確かめる。
    let v = verify("SZ13p0006", "以五智所成四種法身");
    assert_eq!(v["status"], "exact", "{v}");
    assert_eq!(v["spansPages"], json!(["SZ13p0006", "SZ13p0007"]));
}

/// 文字の表示でも、この文献の実際の字句と、同じ文を含むほかの文献が分かる。
#[test]
fn verify_text_shows_the_actual_wording_and_other_texts() {
    let c = Corpus::new();
    let verify = |quote: &str| {
        let out = c.run(&["verify", "--id", "T02n0125", "--quote", quote, "--text"]);
        String::from_utf8(out.stdout).unwrap()
    };
    let out = verify("諸惡莫作衆善奉行自淨其意");
    assert!(
        out.contains("closest in this text: ") && out.contains("諸惡莫作諸善奉行自淨其意"),
        "{out}"
    );
    assert!(out.contains("elsewhere: 100% T46n1915"), "{out}");
}

#[test]
fn verify_finds_short_quotes_in_any_volume_of_a_work() {
    let c = Corpus::new();
    let v = c.json(&["verify", "--id", "T0220", "--quote", "五蘊皆空"]);
    assert_eq!(
        (&v["status"], &v["id"]),
        (&json!("exact"), &json!("T05n0220b"))
    );
}

#[test]
fn verify_trusts_the_current_text_not_an_old_index() {
    let c = Corpus::new();
    let page = "SHINZEN/kunten_tei_xml/volume_13_page_006.xml";
    c.put(
        page,
        "<TEI><text><body><lb n=\"1\"/>六大<add>ノ</add>無礙常瑜伽ナリ薄伽梵遍照如來以此</body></text></TEI>",
    );
    // 索引にはまだ「如來以五」とある。頁をまたぐ照合は索引で行うので、直された頁では使わない。
    let v = c.json(&[
        "verify",
        "--id",
        "SZ13p0006",
        "--quote",
        "遍照如來以五智所成",
    ]);
    assert_ne!(v["status"], "exact", "{v}");
    assert_ne!(v["status"], "variant", "{v}");
    assert_eq!(v["closestInText"], Value::Null);
}

#[test]
fn works_sharing_a_page_are_told_apart_by_line() {
    let c = Corpus::new();
    c.put(
        "SHINZEN/kunten_tei_xml/volume_13_page_008.xml",
        "<TEI><text><body><lb n=\"1\"/>前の釋は加持の義を説く\n<lb n=\"2\"/>後の釋は本有の義を説く</body></text></TEI>",
    );
    c.put(
        "SHINZEN/catalog/works.tsv",
        "id\ttitle\tauthor\tvolume\tend_volume\tstart_image\tend_image\nSZW0001\t前釋\t甲\t13\t13\t6\t8\nSZW0002\t後釋\t乙\t13\t13\t8\t8\n",
    );
    c.put(
        "SHINZEN/catalog/pages.tsv",
        "volume\timage\tprinted\tworks\tchapter\n13\t6\t1\tSZW0001\t\n13\t7\t2\tSZW0001\t\n13\t8\t3\tSZW0001|SZW0002@2\t\n",
    );
    c.run(&["index-rebuild", "--source", "shinzen"]);
    for (work, own, other) in [("SZW0001", "加持", "本有"), ("SZW0002", "本有", "加持")] {
        let found = |word: &str| c.search("shinzen", word, &["--in", work]);
        assert_eq!(ids(&found(own)), ["SZ13p0008"], "{work} {own}");
        assert!(ids(&found(other)).is_empty(), "{work} {other}");
    }
    let verify = |quote: &str| c.json(&["verify", "--id", "SZW0002", "--quote", quote]);
    assert_eq!(verify("本有の義")["locationMismatch"], Value::Null);
    assert_eq!(verify("加持の義")["locationMismatch"], true);
}

#[test]
fn a_file_cut_off_inside_a_tag_does_not_stop_the_index() {
    let c = Corpus::new();
    c.put(
        "xml-p5/T/T19/T19n0945.xml",
        "<TEI><text><body><p><lb n=\"0106b01\" ed=\"T\"/>常住眞心性淨明體<注",
    );
    c.run(&["index-rebuild", "--source", "cbeta"]);
    assert_eq!(ids(&c.search("cbeta", "常住眞心", &[])), ["T19n0945"]);
}

#[test]
fn rebuilding_twice_at_once_leaves_one_whole_index() {
    let c = Corpus::new();
    let started: Vec<_> = (0..4)
        .map(|_| {
            let mut one = c.command();
            one.args(["index-rebuild", "--source", "cbeta"]);
            one.stdout(Stdio::null()).stderr(Stdio::null());
            one.spawn().unwrap()
        })
        .collect();
    for mut child in started {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(ids(&c.search("cbeta", "菩提心為因", &[])), ["T18n0848"]);
    let left: Vec<_> = std::fs::read_dir(c.0.join("cache"))
        .unwrap()
        .filter_map(|e| e.unwrap().file_name().into_string().ok())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_damaged_index_never_crashes_the_search() {
    let c = Corpus::new();
    let path = c.0.join("cache/cbeta-concord.bin");
    let whole = std::fs::read(&path).unwrap();
    let survives = |name: &str| {
        for args in [
            vec!["search", "菩提心", "--source", "cbeta", "--in", "唐"],
            vec!["search", "菩提.{0,4}因", "--source", "cbeta"],
            vec!["trace", "菩提心為因大悲為根方便為究竟", "--source", "cbeta"],
        ] {
            let out = c.command().args(&args).output().unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.code().is_some_and(|code| code < 100) && !said.contains("panicked"),
                "{name} {args:?}: {said}"
            );
        }
    };
    std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
    survives("cut in half");
    for k in 0..40usize {
        let mut bytes = whole.clone();
        let at = 8 + (k * 7919 + 13) % (bytes.len() - 8);
        for b in bytes.iter_mut().skip(at).take(4) {
            *b = b.wrapping_mul(31).wrapping_add(k as u8 | 0x80);
        }
        std::fs::write(&path, bytes).unwrap();
        survives(&format!("byte {at}"));
    }
}

#[test]
fn imported_japanese_works_continue_the_taisho() {
    let c = Corpus::new();
    let g = c.search("cbeta", "常瑜伽四種曼荼", &["--in", "日本"]);
    assert_eq!(ids(&g), ["T77n2428"]);
    assert_eq!(first(&g)["lb"], "0381c17");
    let v = c.json(&[
        "verify",
        "--id",
        "T2428",
        "--quote",
        "六大無礙常瑜伽四種曼荼各不離",
    ]);
    assert_eq!(v["citation"], "No. 2428, T77p381c17-18");
    // 範囲しか分からない巻は、出典も範囲で示し、続きは行番号で開く。
    let v = c.json(&["verify", "--id", "T2428", "--quote", "三密加持速疾顯"]);
    assert_eq!(v["citation"], "No. 2428, T77p382a-390c");
    let g = c.json(&["trace", "三密加持速疾顯", "--source", "cbeta"]);
    let next = g["passages"][0]["nextAction"].to_string();
    assert!(next.contains("line") && !next.contains('~'), "{next}");
    let text = c
        .run(&["fetch", "T2428", "--lb", "0381c18", "--text"])
        .stdout;
    assert!(String::from_utf8_lossy(&text).contains("四種曼荼各不離"));
}

#[test]
fn trace_keeps_the_oldest_close_match_in_view() {
    let c = Corpus::new();
    let trace = |n: &str| {
        c.json(&[
            "trace",
            "諸悪莫作衆善奉行自浄其意是諸仏教",
            "--source",
            "cbeta",
            "--max-results",
            n,
        ])
    };
    let g = trace("1");
    assert_eq!(g["passages"][0]["file_id"], "T46n1915");
    assert_eq!(g["oldest"]["file_id"], "T02n0125", "{g}");
    // 一覧に出ているときは、繰り返さない。
    let g = trace("5");
    assert!(
        g.to_string().contains("T02n0125") && g["oldest"].is_null(),
        "{g}"
    );
}

#[test]
fn unquoted_words_make_one_query() {
    let c = Corpus::new();
    let run = |args: &[&str]| String::from_utf8(c.run(args).stdout).unwrap();
    let quoted = run(&["search", "六大 曼荼", "--source", "cbeta", "--json"]);
    assert!(quoted.contains("T77n2428"), "{quoted}");
    let plain = run(&["search", "六大", "曼荼", "--source", "cbeta", "--json"]);
    assert_eq!(plain, quoted);
    let without = run(&["search", "六大", "-曼荼", "--source", "cbeta", "--json"]);
    let quoted = run(&["search", "六大 -曼荼", "--source", "cbeta", "--json"]);
    assert_eq!(without, quoted);
}

#[test]
fn papers_are_cited_by_their_printed_page() {
    let c = Corpus::new();
    // 頁をまたぐ文も当たり、頁の印は本文に混ざらない。
    let g = c.search("research", "意業が最も重い", &[]);
    assert_eq!(ids(&g), ["RS:JSTAGE/ibk/42_950"]);
    assert_eq!(first(&g)["printedPage"], "950-949");
    let cited = "林隆嗣「行為論の研究」『印度學佛教學研究』42(2)、1994年";
    assert_eq!(g["results"][0]["title"], format!("{cited}、950-949頁"));
    let id = "RS:JSTAGE/ibk/42_950";
    for (quote, page) in [
        ("最も重いとされる理由", "949"),
        ("意業が最も重い", "950-949"),
    ] {
        let v = c.json(&["verify", "--id", id, "--quote", quote]);
        assert_eq!(v["status"], "exact", "{v}");
        assert_eq!(v["citation"], format!("{cited}、{page}頁"));
    }
    assert_eq!(
        ids(&c.search("research", "意業", &["--in", "1990年代"])),
        [id]
    );
    assert!(ids(&c.search("research", "意業", &["--in", "1980年代"])).is_empty());
    let found = c.run(&[
        "research-title-search",
        "--query",
        "林隆嗣 行為論",
        "--json",
    ]);
    let found = String::from_utf8_lossy(&found.stdout);
    assert!(found.contains(id) && found.contains(cited), "{found}");
}

/// 論文を置いた外付けの disk が外れている間に題名を引いても、戻せばまた題名で引ける。
#[cfg(unix)]
#[test]
fn titles_survive_a_disk_that_was_away() {
    let c = Corpus::new();
    let (shelf, disk) = (c.0.join("RESEARCH/JSTAGE"), c.0.join("disk"));
    std::fs::rename(&shelf, &disk).unwrap();
    std::os::unix::fs::symlink(&disk, &shelf).unwrap();
    let titles = || {
        let out = c.run(&["research-title-search", "--query", "行為論", "--json"]);
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(titles().contains("RS:JSTAGE/ibk/42_950"));
    let away = c.0.join("away");
    std::fs::rename(&disk, &away).unwrap();
    c.put("RESEARCH/JOYS/karma.txt", "karma\n");
    assert!(!titles().contains("JSTAGE"));
    std::fs::rename(&away, &disk).unwrap();
    assert!(titles().contains("RS:JSTAGE/ibk/42_950"));
}

/// 絞り込みを重ねた検索の続きも、出た命令をそのまま打てば引ける。
#[test]
fn the_continue_command_keeps_every_scope() {
    let c = Corpus::new();
    let first = c.json(&[
        "search",
        "諸佛教",
        "--source",
        "cbeta",
        "--in",
        "T02",
        "--in",
        "T46",
        "--max-results",
        "1",
    ]);
    let id = |g: &Value| g["results"][0]["file_id"].as_str().unwrap().to_string();
    let command = first["nextActions"][0]["command"].as_str().unwrap();
    let args: Vec<&str> = command.split(' ').skip(1).collect();
    let mut seen = [id(&first), id(&c.json(&args))];
    seen.sort();
    assert_eq!(seen, ["T02n0125", "T46n1915"], "{command}");
}

/// J-STAGE は真言宗全書などと同じく、論文が手元にあるときだけ検索の対象になる。
#[test]
fn papers_are_searched_only_when_they_are_installed() {
    let c = Corpus::new();
    c.put("RESEARCH/JOYS/karma.txt", "意業が最も重い karma\n");
    c.run(&["index-rebuild", "--source", "research"]);
    let sources = |g: &Value| -> Vec<String> {
        let groups = g["corpora"].as_array().unwrap().iter();
        groups
            .map(|g| g["source"].as_str().unwrap().to_string())
            .collect()
    };
    let found = c.json(&["search", "意業が最も重い"]);
    assert!(sources(&found).contains(&"research".into()), "{found}");

    // 索引には論文が残っている。
    std::fs::remove_dir_all(c.0.join("RESEARCH/JSTAGE")).unwrap();
    let found = c.json(&["search", "意業が最も重い"]);
    assert!(!sources(&found).contains(&"research".into()), "{found}");
    let skipped = found["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|s| s["source"] == "research"), "{found}");
    let traced = c.json(&["trace", "三業のうち意業が最も重いとされる理由"]);
    assert!(!traced.to_string().contains("JSTAGE"), "{traced}");

    // ほかの研究資料は、名指しすればこれまでどおり引ける。
    let g = c.search("research", "意業", &[]);
    assert_eq!(ids(&g), ["RS:JOYS/karma"]);
    let titles = c.run(&["research-title-search", "--query", "行為論", "--json"]);
    let titles = String::from_utf8_lossy(&titles.stdout);
    assert!(!titles.contains("JSTAGE"), "{titles}");

    // 論文を名指ししたときは、0件ではなく、手元に無いと答える。
    for args in [
        &["research-search", "意業", "--collection", "jstage"][..],
        &["research-search", "意業", "--in", "JSTAGE"],
        &[
            "trace",
            "意業が最も重い",
            "--source",
            "research",
            "--in",
            "JSTAGE",
        ],
        &[
            "research-title-search",
            "--query",
            "行為論",
            "--collection",
            "JSTAGE",
        ],
    ] {
        let out = c.command().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(12), "{args:?}");
    }
}

#[test]
fn mcp_and_the_daemon_answer_like_the_command_line() {
    let c = Corpus::new();
    let query = "菩提心 究竟";
    let cli = c.search("cbeta", query, &[]);
    let mcp = c.mcp("search", json!({"source":"cbeta","query":query}));
    let meta = &mcp["_meta"];
    assert_eq!(ids(meta), ids(&cli));
    assert_eq!(meta["matchMode"], cli["matchMode"]);
    assert_eq!(first(meta)["context"], first(&cli)["context"]);

    let direct = ["search", query, "--source", "cbeta"].map(str::to_string);
    let run = |off: bool| {
        let mut cmd = c.command();
        if off {
            cmd.env("BUDDHA_NO_DAEMON", "1");
        }
        cmd.args(&direct).output().unwrap().stdout
    };
    let before = run(true);
    let mut daemon = c
        .command()
        .args(["daemon", "start"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    let running = loop {
        let status = c
            .command()
            .args(["daemon", "status", "--json"])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&status.stdout).contains("\"running\"") {
            break true;
        }
        if started.elapsed().as_secs() > 20 {
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let after = run(false);
    let _ = c.command().args(["daemon", "stop"]).output();
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert!(running, "the daemon did not start");
    assert_eq!(
        String::from_utf8_lossy(&before),
        String::from_utf8_lossy(&after)
    );
}
