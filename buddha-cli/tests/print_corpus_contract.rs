//! 四叢書（真言宗全書・続真言宗全書・弘法大師全集二版）の書名・印刷頁・画像番号の出し方を、実際の binary で確かめる。
use serde_json::Value;
use std::{fs, path::PathBuf, process::Command};

struct Corpus(PathBuf);

impl Corpus {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../target/relay-work")
            .join(format!("print-{}-{name}", std::process::id()));
        for (dir, prefix) in [
            ("SHINZEN", "SZW"),
            ("KOBO_ZENSHU", "KDZW"),
            ("TEIHON_KOBO_ZENSHU", "KDTW"),
        ] {
            let base = root.join(dir);
            fs::create_dir_all(base.join("kunten_tei_xml")).unwrap();
            fs::create_dir_all(base.join("catalog")).unwrap();
            // 画像 3 は二つの作品にまたがり、画像 4 は書名も頁番号も分からない。
            for (image, lines) in [
                (2, ["甲書卷上", "六大無礙常瑜伽"]),
                (3, ["甲書の終わり", "乙書の本文"]),
                (4, ["奥書らしき本文", "寫本云"]),
            ] {
                let body: String = lines
                    .iter()
                    .enumerate()
                    .map(|(n, l)| format!("<lb n=\"{n}\"/>{l}\n"))
                    .collect();
                fs::write(
                    base.join(format!("kunten_tei_xml/volume_01_page_{image:03}.xml")),
                    format!("<TEI><text><body><p>\n{body}</p></body></text></TEI>"),
                )
                .unwrap();
            }
            fs::write(
                base.join("catalog/works.tsv"),
                format!(
                    "id\ttitle\tauthor\tvolume\tend_volume\tstart_image\tend_image\taliases\told_ids\tconfidence\tevidence\twarnings\tsummary\n\
                     {prefix}0001\t甲書\t某甲\t01\t01\t002\t003\t甲\t{prefix}0901\thigh\t\t\t\n\
                     {prefix}0002\t乙書\t某乙\t01\t01\t003\t003\t\t\thigh\t\t\t\n"
                ),
            )
            .unwrap();
            fs::write(
                base.join("catalog/pages.tsv"),
                format!(
                    "volume\timage\tprinted\tworks\tchapter\n\
                     01\t002\t1\t{prefix}0001\t卷上\n\
                     01\t003\t2\t{prefix}0001|{prefix}0002@1\t\n\
                     01\t004\t\t\t\n"
                ),
            )
            .unwrap();
        }
        Self(root)
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_buddha"))
            .env("BUDDHA_DIR", &self.0)
            .env("BUDDHA_NO_DAEMON", "1")
            .env_remove("BUDDHA_SHINZEN_DIR")
            .env_remove("BUDDHA_SHOKU_SHINZEN_DIR")
            .env_remove("BUDDHA_KOBO_ZENSHU_DIR")
            .env_remove("BUDDHA_TEIHON_KOBO_ZENSHU_DIR")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn citation(&self, args: &[&str]) -> String {
        self.json(args)["result"]["_meta"]["preferredCitation"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

impl Drop for Corpus {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn citations_use_printed_pages_and_confirmed_titles_in_every_collection() {
    let c = Corpus::new("citation");
    for (page, expected) in [
        ("SZ01p0002", "某甲『甲書』、真言宗全書 第01巻 1頁"),
        (
            "KDZ01p0002",
            "某甲『甲書』、弘法大師全集（増補三版） 第一輯 1頁",
        ),
        ("KDT01p0002", "某甲『甲書』、定本弘法大師全集 第一巻 1頁"),
    ] {
        let v = c.json(&["fetch", page]);
        let meta = &v["result"]["_meta"];
        assert_eq!(meta["preferredCitation"], expected);
        assert_eq!(meta["imageNumber"], 2);
        assert_eq!(meta["printedPage"], "1");
        assert_eq!(meta["biblio"]["chapter"], "卷上");
    }
}

#[test]
fn unconfirmed_pages_never_borrow_a_title_from_the_text() {
    let c = Corpus::new("unconfirmed");
    let citation = c.citation(&["fetch", "SZ01p0004"]);
    assert!(citation.contains("書名未確定"), "{citation}");
    assert!(citation.contains("画像004（頁付けなし）"), "{citation}");
    assert!(!citation.contains("奥書"), "{citation}");
}

#[test]
fn a_work_starting_mid_page_is_cited_from_its_own_line() {
    let c = Corpus::new("midpage");
    for (query, title) in [("甲書の終わり", "甲書"), ("乙書の本文", "乙書")] {
        let v = c.json(&["kobo-zenshu-search", "--query", query]);
        let hit = &v["result"]["_meta"]["results"][0];
        let shown = hit.to_string();
        assert!(shown.contains(&format!("『{title}』")), "{query}: {shown}");
    }
}

#[test]
fn work_ids_former_ids_and_titles_resolve_to_the_first_page() {
    let c = Corpus::new("resolve");
    for id in ["KDZW0001", "KDZW0901"] {
        let v = c.json(&["fetch", id]);
        assert_eq!(v["result"]["_meta"]["matchedId"], "KDZ01p0002", "{id}");
    }
    let v = c.json(&["teihon-kobo-zenshu-work-catalog", "--query", "甲書"]);
    assert_eq!(v["result"]["_meta"]["results"][0]["id"], "KDTW0001");
    let v = c.json(&["resolve", "--query", "乙書"]);
    let shown = v.to_string();
    assert!(
        shown.contains("KDZW0002") && shown.contains("KDTW0002"),
        "{shown}"
    );
}

#[test]
fn verify_reports_the_printed_page() {
    let c = Corpus::new("verify");
    let v = c.json(&["verify", "--id", "KDZ01p0002", "--quote", "六大無礙"]);
    let shown = v.to_string();
    assert!(shown.contains("exact"), "{shown}");
    assert!(
        shown.contains("弘法大師全集（増補三版） 第一輯 1頁"),
        "{shown}"
    );
}
