#!/usr/bin/env python3
"""
Fetch curated open-access Yoga / Vedanta / Advaita research corpora into
$BUDDHA_DIR/RESEARCH so `buddha research-index` indexes them automatically.

Sources:
  - joys             : Journal of Yoga Studies (OAI-PMH, all OA articles)
  - advaita_sharada  : Advaita Sharada (Sringeri, all /read/ Sanskrit & Bhashya texts)
  - wisdomlib_yoga   : Wisdom Library (curated Shankara Upanishads & Yoga translations)
  - archive_yoga     : Internet Archive (curated public-domain Yoga/Vedanta texts)

Note:
  - SARIT-corpus and MUKTABODHA are handled directly by scripts/install.sh.
  - heritage.iitk.ac.in disallows AI/automated bots in robots.txt and is intentionally excluded.
"""

import argparse
import concurrent.futures
import html
import json
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from collections import defaultdict
from pathlib import Path

UA = "Mozilla/5.0 (compatible; BuddhaCLIResearchFetcher/0.8; +https://github.com/sinryo/buddha-cli)"
BROWSER_UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"


def http_get_bytes(url: str, timeout: int = 30, ua: str = UA) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": ua})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.read()


def http_get_text(url: str, timeout: int = 30, ua: str = UA) -> str:
    return http_get_bytes(url, timeout=timeout, ua=ua).decode("utf-8", errors="ignore")


def slugify(text: str, maxlen: int = 60) -> str:
    s = re.sub(r"[^a-zA-Z0-9]+", "_", text.lower()).strip("_")
    return s[:maxlen] or "item"


def fetch_joys(out_dir: Path, force: bool = False) -> None:
    if not force and (out_dir / "CATALOG.md").exists() and any((out_dir / "texts").glob("*.txt")):
        print(f"[joys] already present, skip: {out_dir}", flush=True)
        return

    pdf_dir = out_dir / "pdfs"
    txt_dir = out_dir / "texts"
    pdf_dir.mkdir(parents=True, exist_ok=True)
    txt_dir.mkdir(parents=True, exist_ok=True)

    oai_url = "https://journalofyogastudies.org/index.php/JoYS/oai?verb=ListRecords&metadataPrefix=oai_dc"
    ns = {"oai": "http://www.openarchives.org/OAI/2.0/", "dc": "http://purl.org/dc/elements/1.1/"}
    records = []
    url = oai_url
    while url:
        root = ET.fromstring(http_get_bytes(url, timeout=30))
        for rec in root.findall(".//oai:record", ns):
            header = rec.find("oai:header", ns)
            if header is not None and header.attrib.get("status") == "deleted":
                continue
            oai_id = header.findtext("oai:identifier", default="", namespaces=ns)
            meta = rec.find(".//oai:metadata", ns)
            if meta is None:
                continue
            titles = [el.text.strip() for el in meta.findall(".//dc:title", ns) if el.text]
            creators = [el.text.strip() for el in meta.findall(".//dc:creator", ns) if el.text]
            dates = [el.text.strip() for el in meta.findall(".//dc:date", ns) if el.text]
            identifiers = [el.text.strip() for el in meta.findall(".//dc:identifier", ns) if el.text]
            relations = [el.text.strip() for el in meta.findall(".//dc:relation", ns) if el.text]
            article_url = next((i for i in identifiers if "journalofyogastudies.org" in i), "")
            doi = next((i for i in identifiers if "doi.org" in i or i.startswith("10.")), "")
            pdf_url = next((r for r in relations if "/article/download/" in r or r.endswith(".pdf")), "")
            m = re.search(r"/article/view/(\d+)", article_url) or re.search(r"/article/(\d+)", oai_id)
            art_id = m.group(1) if m else str(len(records) + 1)
            records.append({
                "id": art_id,
                "title": titles[0] if titles else f"Article {art_id}",
                "creators": creators,
                "date": dates[0] if dates else "",
                "doi": doi,
                "article_url": article_url,
                "pdf_url": pdf_url,
            })
        token_el = root.find(".//oai:resumptionToken", ns)
        if token_el is not None and token_el.text and token_el.text.strip():
            url = f"https://journalofyogastudies.org/index.php/JoYS/oai?verb=ListRecords&resumptionToken={token_el.text.strip()}"
        else:
            url = None

    has_pdftotext = shutil.which("pdftotext") is not None

    def work(rec):
        base = f"joys_{rec['id']}_{slugify(rec['title'])}"
        pdf_path = pdf_dir / f"{base}.pdf"
        txt_path = txt_dir / f"{base}.txt"
        pdf_url = rec["pdf_url"]
        if not pdf_url and rec["article_url"]:
            try:
                page = http_get_text(rec["article_url"], timeout=30)
                m = re.search(r'name="citation_pdf_url"\s+content="([^"]+)"', page)
                if not m:
                    m = re.search(r'href="(https://journalofyogastudies\.org/index\.php/JoYS/article/view/\d+/\d+)"', page)
                if m:
                    pdf_url = m.group(1).replace("/article/view/", "/article/download/")
            except Exception as e:
                rec["status"] = f"html_err: {e}"
                return rec
        if not pdf_url:
            rec["status"] = "no_pdf_url"
            return rec
        if not pdf_path.exists() or pdf_path.stat().st_size < 1000:
            try:
                data = http_get_bytes(pdf_url, timeout=60)
                if not data.startswith(b"%PDF"):
                    m = re.search(r'href="(https://journalofyogastudies\.org/index\.php/JoYS/article/download/[^"]+)"', data.decode("utf-8", errors="ignore"))
                    if m:
                        data = http_get_bytes(m.group(1), timeout=60)
                if not data.startswith(b"%PDF"):
                    rec["status"] = "not_pdf"
                    return rec
                pdf_path.write_bytes(data)
            except Exception as e:
                rec["status"] = f"pdf_err: {e}"
                return rec
        if has_pdftotext and (not txt_path.exists() or txt_path.stat().st_size < 100):
            proc = subprocess.run(["pdftotext", str(pdf_path), "-"], capture_output=True, text=True)
            body = proc.stdout if proc.returncode == 0 else ""
            header = (
                f"Title: {rec['title']}\nAuthors: {', '.join(rec['creators'])}\nDate: {rec['date']}\n"
                f"Journal: Journal of Yoga Studies (Open Access)\nDOI: {rec['doi']}\nURL: {rec['article_url']}\n"
                f"PDF: pdfs/{pdf_path.name}\n---\n\n"
            )
            txt_path.write_text(header + body, encoding="utf-8")
        rec["pdf_file"] = f"pdfs/{pdf_path.name}"
        rec["text_file"] = f"texts/{txt_path.name}" if txt_path.exists() else ""
        rec["pdf_kb"] = round(pdf_path.stat().st_size / 1024)
        rec["status"] = "ok"
        return rec

    done = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        for r in ex.map(work, records):
            done.append(r)

    ok = [r for r in done if r.get("status") == "ok"]
    (out_dir / "catalog.json").write_text(json.dumps(done, ensure_ascii=False, indent=2), encoding="utf-8")
    (out_dir / "README.md").write_text(
        "# JOYS Local Archive\n\nOpen Access articles from *Journal of Yoga Studies* (`https://journalofyogastudies.org/`).\n",
        encoding="utf-8",
    )
    lines = ["# JOYS — Journal of Yoga Studies (Open Access Archive)", "", f"- Records: {len(done)} | Validated PDFs: {len(ok)}", "", "## Articles", ""]
    for r in ok:
        lines.append(f"- **{r['title']}** ({'; '.join(r['creators'])}; {r['date']}) — `{r['pdf_file']}` (`{r['text_file']}`, {r['pdf_kb']} KB)")
    (out_dir / "CATALOG.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"[joys] done: {len(ok)}/{len(done)} articles", flush=True)


def fetch_advaita_sharada(out_dir: Path, force: bool = False) -> None:
    if not force and (out_dir / "CATALOG.md").exists() and any((out_dir / "texts").glob("*.txt")):
        print(f"[advaita_sharada] already present, skip: {out_dir}", flush=True)
        return

    txt_dir = out_dir / "texts"
    txt_dir.mkdir(parents=True, exist_ok=True)
    sitemap_xml = http_get_text("https://advaitasharada.sringeri.net/sitemap-0.xml", timeout=30)
    read_urls = [u for u in re.findall(r"<loc>([^<]+)</loc>", sitemap_xml) if "/read/" in u]

    by_grantha = defaultdict(list)
    for u in read_urls:
        m = re.search(r"/read/([^/]+)/(.+?)/?$", u)
        if m:
            by_grantha[m.group(1)].append((m.group(2), u))

    def sort_key(item):
        nums = [int(x) for x in re.findall(r"\d+", item[0])]
        return (nums if nums else [999999], item[0])

    def clean_html(raw: str):
        tm = re.search(r"<title>(.*?)</title>", raw, re.S)
        title = html.unescape(tm.group(1)).strip() if tm else ""
        mm = re.search(r"<main[^>]*>(.*?)</main>", raw, re.S)
        body = mm.group(1) if mm else raw
        body = re.sub(r"<(script|style|nav|button|svg)[^>]*>.*?</\1>", "", body, flags=re.S | re.I)
        body = re.sub(r"</?(p|div|h[1-6]|li|br|section|article|tr)[^>]*>", "\n", body, flags=re.I)
        body = html.unescape(re.sub(r"<[^>]+>", "", body)).replace("\u00ad", "").replace("\u200b", "")
        lines = [re.sub(r"[ \t]+", " ", ln).strip() for ln in body.splitlines()]
        return title, "\n".join(ln for ln in lines if ln)

    tasks = []
    for grantha, items in sorted(by_grantha.items()):
        items.sort(key=sort_key)
        for part, u in items:
            tasks.append((grantha, part, u))

    def work(arg):
        grantha, part, u = arg
        for attempt in range(3):
            try:
                title, text = clean_html(http_get_text(u, timeout=30))
                return (grantha, part, u, title, text, None)
            except Exception as e:
                if attempt < 2:
                    time.sleep(1.5 * (attempt + 1))
                else:
                    return (grantha, part, u, "", "", str(e))

    grouped = defaultdict(list)
    errors = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as ex:
        for grantha, part, u, title, text, err in ex.map(work, tasks):
            if err:
                errors.append({"grantha": grantha, "part": part, "url": u, "error": err})
            else:
                grouped[grantha].append((part, u, title, text))

    catalog = []
    for grantha in sorted(by_grantha.keys()):
        out_file = txt_dir / f"{grantha}.txt"
        pages = grouped.get(grantha, [])
        if pages:
            pages.sort(key=lambda x: sort_key((x[0], x[1])))
            header = (
                f"Grantha: {grantha}\nTitle: {pages[0][2]}\n"
                f"Source: Advaita Sharada (https://advaitasharada.sringeri.net/read/{grantha}/)\n"
                f"Pages: {len(pages)}\n---\n\n"
            )
            sections = [f"=== [{p}] {t} ({u}) ===\n{tx}" for p, u, t, tx in pages]
            out_file.write_text(header + "\n\n".join(sections) + "\n", encoding="utf-8")
            catalog.append({"grantha": grantha, "file": f"texts/{out_file.name}", "pages": len(pages), "size_kb": round(out_file.stat().st_size / 1024)})

    (out_dir / "catalog.json").write_text(json.dumps({"granthas": catalog, "errors": errors}, ensure_ascii=False, indent=2), encoding="utf-8")
    (out_dir / "README.md").write_text("# ADVAITA_SHARADA Local Archive\n\nAdvaita Vedanta commentaries from `https://advaitasharada.sringeri.net/`.\n", encoding="utf-8")
    lines = ["# ADVAITA_SHARADA — Śaṅkara Granthāvali & Advaita Commentaries", "", f"- Granthas: {len(catalog)} | Pages: {len(read_urls)} | Errors: {len(errors)}", "", "## Granthas", ""]
    for c in catalog:
        lines.append(f"- **{c['grantha']}** ({c['pages']} pages, {c['size_kb']} KB) — `{c['file']}`")
    (out_dir / "CATALOG.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"[advaita_sharada] done: {len(catalog)} granthas ({len(errors)} errors)", flush=True)


def fetch_wisdomlib_yoga(out_dir: Path, force: bool = False) -> None:
    if not force and (out_dir / "CATALOG.md").exists() and any((out_dir / "texts").glob("*.txt")):
        print(f"[wisdomlib_yoga] already present, skip: {out_dir}", flush=True)
        return

    txt_dir = out_dir / "texts"
    txt_dir.mkdir(parents=True, exist_ok=True)
    books = [
        ("katha-upanishad-shankara-bhashya", "Katha Upanishad with Shankara's Commentary"),
        ("ishavasya-upanishad-shankara-bhashya", "Ishavasya Upanishad with Shankara's Commentary"),
        ("kena-upanishad-shankara-bhashya", "Kena Upanishad with Shankara's Commentary"),
        ("mundaka-upanishad-shankara-bhashya", "Mundaka Upanishad with Shankara's Commentary"),
        ("prashna-upanishad-shankara-bhashya", "Prashna Upanishad with Shankara's Commentary"),
        ("mandukya-upanishad-karika-bhashya", "Mandukya Upanishad with Gaudapada Karika & Shankara Bhashya"),
        ("hatha-yoga-pradipika-english", "Hatha Yoga Pradipika (English Translation & Commentary)"),
        ("ashtavakra-gita", "Ashtavakra Gita (English Translation)"),
    ]

    def extract_chapter(raw: str):
        h1_m = re.search(r"<h1[^>]*>(.*?)</h1>", raw, re.S | re.I)
        title = re.sub(r"<[^>]+>", "", html.unescape(h1_m.group(1))).strip() if h1_m else ""
        m = (
            re.search(r'<div[^>]+id="scontent"[^>]*>(.*?)</div>\s*<div[^>]+class="[^"]*chapter-nav', raw, re.S | re.I)
            or re.search(r'<div[^>]+id="scontent"[^>]*>(.*?)</section>', raw, re.S | re.I)
            or re.search(r"<main[^>]*>(.*?)</main>", raw, re.S | re.I)
        )
        body = m.group(1) if m else raw
        body = re.sub(r"<(script|style|nav|aside|footer|form)[^>]*>.*?</\1>", "", body, flags=re.S | re.I)
        body = re.sub(r"</?(p|div|h[1-6]|li|br|blockquote|tr)[^>]*>", "\n", body, flags=re.I)
        body = html.unescape(re.sub(r"<[^>]+>", "", body))
        lines = [re.sub(r"[ \t]+", " ", ln).strip() for ln in body.splitlines()]
        return title, "\n".join(ln for ln in lines if ln)

    catalog = []
    for slug, label in books:
        out_file = txt_dir / f"wl_{slug}.txt"
        toc_url = f"https://www.wisdomlib.org/hinduism/book/{slug}"
        try:
            toc_html = http_get_text(toc_url, timeout=30, ua=BROWSER_UA)
        except Exception as e:
            catalog.append({"slug": slug, "title": label, "status": f"toc_err: {e}"})
            continue
        pat = re.compile(rf'href="(/hinduism/book/{re.escape(slug)}/d/doc\d+\.html)"')
        doc_paths = list(dict.fromkeys(m.group(1) for m in pat.finditer(toc_html)))
        sections = []
        for i, dp in enumerate(doc_paths, 1):
            ch_url = f"https://www.wisdomlib.org{dp}"
            try:
                ch_title, ch_text = extract_chapter(http_get_text(ch_url, timeout=30, ua=BROWSER_UA))
                sections.append(f"=== [{i}/{len(doc_paths)}] {ch_title} ({ch_url}) ===\n{ch_text}")
            except Exception as e:
                if "403" in str(e) or "429" in str(e):
                    break
            time.sleep(0.35)
        if sections:
            out_file.write_text(f"Title: {label}\nSource: Wisdom Library ({toc_url})\nChapters: {len(sections)}/{len(doc_paths)}\n---\n\n" + "\n\n".join(sections) + "\n", encoding="utf-8")
            catalog.append({"slug": slug, "title": label, "url": toc_url, "chapters": len(sections), "total_chapters": len(doc_paths), "file": f"texts/{out_file.name}", "size_kb": round(out_file.stat().st_size / 1024), "status": "ok"})

    (out_dir / "catalog.json").write_text(json.dumps(catalog, ensure_ascii=False, indent=2), encoding="utf-8")
    (out_dir / "README.md").write_text("# WISDOMLIB_YOGA Local Archive\n\nCurated Yoga & Vedanta texts from `https://www.wisdomlib.org/`.\n", encoding="utf-8")
    lines = ["# WISDOMLIB_YOGA — Wisdom Library Curated Yoga & Vedānta Texts", "", f"- Books: {sum(1 for c in catalog if c.get('status') == 'ok')}/{len(catalog)}", "", "## Books", ""]
    for c in catalog:
        if c.get("status") == "ok":
            lines.append(f"- **{c['title']}** ({c['chapters']}/{c['total_chapters']} ch, {c['size_kb']} KB) — `{c['file']}`")
    (out_dir / "CATALOG.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"[wisdomlib_yoga] done: {sum(1 for c in catalog if c.get('status') == 'ok')}/{len(catalog)} books", flush=True)


def fetch_archive_yoga(out_dir: Path, force: bool = False) -> None:
    if not force and (out_dir / "CATALOG.md").exists() and any((out_dir / "texts").glob("*.txt")):
        print(f"[archive_yoga] already present, skip: {out_dir}", flush=True)
        return

    txt_dir = out_dir / "texts"
    txt_dir.mkdir(parents=True, exist_ok=True)
    queries = [
        'title:("Yoga Sutra" OR "Yoga Sutras" OR "Yogasutra" OR "Patanjali") AND mediatype:texts AND format:"DjVuTXT" AND language:(English OR eng OR Sanskrit OR san)',
        'title:("Hatha Yoga Pradipika" OR "Gheranda Samhita" OR "Siva Samhita" OR "Shiva Samhita") AND mediatype:texts AND format:"DjVuTXT"',
        'title:("Katha Upanishad" OR "Upanishads" OR "Eight Upanishads" OR "Principal Upanishads") AND (Shankara OR Sankaracharya OR Gambhirananda OR Hume OR Radhakrishnan OR Nikhilananda) AND mediatype:texts AND format:"DjVuTXT"',
        'title:("Bhagavad Gita" AND (Shankara OR Sankaracharya OR Gambhirananda OR Sastry)) AND mediatype:texts AND format:"DjVuTXT"',
        'title:("Anandasrama" OR "Anandashrama" OR "Anandashram") AND (Upanishad OR Yoga OR Gita OR Bhashya OR Sutra) AND mediatype:texts AND format:"DjVuTXT"',
        'title:("Samkhya Karika" OR "Sankhya Karika" OR "Tattvabodha" OR "Vivekachudamani" OR "Atmabodha" OR "Upadesasahasri") AND mediatype:texts AND format:"DjVuTXT"',
    ]
    candidates = {}
    for q in queries:
        params = urllib.parse.urlencode({"q": q, "fl[]": ["identifier", "title", "creator", "year", "downloads"], "sort[]": "downloads desc", "rows": 10, "output": "json"}, doseq=True)
        try:
            data = json.loads(http_get_text(f"https://archive.org/advancedsearch.php?{params}", timeout=30))
            for doc in data.get("response", {}).get("docs", []):
                ident = doc.get("identifier")
                if ident and ident not in candidates:
                    candidates[ident] = doc
        except Exception:
            pass

    selected = sorted(candidates.values(), key=lambda d: int(d.get("downloads") or 0), reverse=True)[:35]

    def work(doc):
        ident = doc["identifier"]
        title = str(doc.get("title", ident))
        creator = doc.get("creator", "")
        if isinstance(creator, list):
            creator = "; ".join(str(c) for c in creator)
        year = str(doc.get("year", ""))
        out_file = txt_dir / f"ia_{slugify(ident, 40)}_{slugify(title, 40)}.txt"
        try:
            meta = json.loads(http_get_text(f"https://archive.org/metadata/{urllib.parse.quote(ident)}", timeout=30))
            files = meta.get("files", [])
            txt_files = [f for f in files if f.get("name", "").endswith("_djvu.txt")] or [f for f in files if f.get("name", "").endswith(".txt") and "meta" not in f.get("name", "").lower()]
            txt_files.sort(key=lambda f: int(f.get("size") or 0), reverse=True)
            chosen = next((tf for tf in txt_files if 2000 <= int(tf.get("size") or 0) <= 15_000_000), None)
            if not chosen:
                return {"identifier": ident, "title": title, "status": "no_txt"}
            dl_url = f"https://archive.org/download/{urllib.parse.quote(ident)}/{urllib.parse.quote(chosen['name'])}"
            body = http_get_text(dl_url, timeout=90)
            out_file.write_text(f"Title: {title}\nCreator: {creator}\nYear: {year}\nIdentifier: {ident}\nSource: https://archive.org/details/{ident}\n---\n\n" + body, encoding="utf-8")
            return {"identifier": ident, "title": title, "creator": creator, "year": year, "file": f"texts/{out_file.name}", "size_kb": round(out_file.stat().st_size / 1024), "status": "ok"}
        except Exception as e:
            return {"identifier": ident, "title": title, "status": f"err: {e}"}

    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        for r in ex.map(work, selected):
            results.append(r)

    ok = [r for r in results if r.get("status") == "ok"]
    (out_dir / "catalog.json").write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
    (out_dir / "README.md").write_text("# ARCHIVE_YOGA Local Archive\n\nCurated public-domain Yoga & Vedanta texts from `https://archive.org/`.\n", encoding="utf-8")
    lines = ["# ARCHIVE_YOGA — Curated Internet Archive Yoga & Vedānta Texts", "", f"- Selected: {len(results)} | Downloaded: {len(ok)}", "", "## Texts", ""]
    for r in ok:
        lines.append(f"- **{r['title']}** ({r.get('creator','')}; {r.get('year','')}) — `{r['file']}` ({r['size_kb']} KB)")
    (out_dir / "CATALOG.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"[archive_yoga] done: {len(ok)}/{len(results)} texts", flush=True)


def main():
    parser = argparse.ArgumentParser(description="Fetch curated Yoga/Vedanta/Advaita corpora into BUDDHA RESEARCH dir")
    default_root = Path(os.environ.get("BUDDHA_DIR", os.path.expanduser("~/.buddha"))) / "RESEARCH"
    parser.add_argument("--root", type=Path, default=default_root, help="Target RESEARCH root directory")
    parser.add_argument("--sources", default="joys,advaita_sharada,wisdomlib_yoga,archive_yoga", help="Comma-separated sources")
    parser.add_argument("--force", action="store_true", help="Re-download even if already present")
    args = parser.parse_args()

    args.root.mkdir(parents=True, exist_ok=True)
    handlers = {
        "joys": ("JOYS", fetch_joys),
        "advaita_sharada": ("ADVAITA_SHARADA", fetch_advaita_sharada),
        "wisdomlib_yoga": ("WISDOMLIB_YOGA", fetch_wisdomlib_yoga),
        "archive_yoga": ("ARCHIVE_YOGA", fetch_archive_yoga),
    }

    for src in [s.strip().lower() for s in args.sources.split(",") if s.strip()]:
        if src not in handlers:
            print(f"[warn] unknown source: {src}", file=sys.stderr)
            continue
        dirname, fn = handlers[src]
        try:
            fn(args.root / dirname, force=args.force)
        except Exception as e:
            print(f"[warn] {src} fetch failed: {e}", file=sys.stderr)


if __name__ == "__main__":
    main()
