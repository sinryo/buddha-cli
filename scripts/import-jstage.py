#!/usr/bin/env python3
"""手元の J-STAGE 論文 PDF から、buddha が検索できる本文を作る（通信はしない）。

  scripts/import-jstage.py --archive /Volumes/tank/docs --out /Volumes/tank/docs/_assets/JSTAGE
  ln -s /Volumes/tank/docs/_assets/JSTAGE ~/.buddha/RESEARCH/JSTAGE
  buddha index-rebuild --source research

`<archive>/jstage_articles.csv`（`jstage_archiver.py` の目録）を読み、一編を
`<out>/<雑誌コード>/<論文ID>.txt` に書く。頭に書誌、本文には `[p.114]` の行で印刷された頁の
変わり目を残す。PDF が無い論文も書誌だけは入れるので、題名と著者で見つかる。
PDF より新しい出力は作り直さない（`--force` で全部作り直す）。`pdftotext`（poppler）が要る。
"""

import argparse
import collections
import csv
import difflib
import math
import os
import re
import subprocess
import sys
import unicodedata
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

HAN = r"\u3005-\u3007\u3040-\u30ff\u3400-\u9fff\U00020000-\U0003ffff"
CJK = HAN + r"\u3001-\u3003\u3008-\u301f\u30fb\u30fc\uff01-\uff60\u2014\u2015\u2025\u2026"
SPACED = re.compile(rf"(?<=[{CJK}])[ \u3000\t]+(?=[{CJK}])")
LETTERS = re.compile(rf"[^{HAN}A-Za-z0-9]+")
PAGE_NUMBER = re.compile(r"[\W_]*(?:[0-9OolI]{1,4}|[〇一二三四五六七八九十百]{1,5}|[ivxl]{1,6})[\W_]*")
FRONT_MATTER = re.compile(
    r"(?:表紙|裏表紙|奥付|目次|英文目次|欧文目次|背表紙|中扉|扉|広告|contents|cover|colophon)[\W\d]*", re.I
)
# 頁ごとに刷り込まれた、配信元と学会の名。読み取りの崩れがあるので似た行も除く。
STAMPS = [
    "niielectroniclibraryservice",
    "electroniclibraryservice",
    "electroniclibrary",
    "thejapaneseassociationofindianandbuddhiststudies",
    "japaneseassociationofindianandbuddhiststudies",
    "chisankangakukai",
    "thenipponbuddhistresearchassociation",
    "theassociationofesotericbuddhiststudies",
]


def normalize(text):
    """縦書き用の句読点・部首の形・全角の英数字を、ふつうの字にそろえる。"""

    def one(ch):
        code = ord(ch)
        if 0x2E80 <= code <= 0x2FDF or 0xF900 <= code <= 0xFAFF or 0xFF61 <= code <= 0xFFEF:
            return unicodedata.normalize("NFKC", ch)
        if 0xFE10 <= code <= 0xFE4F:
            return {"(": "（", ")": "）"}.get(n := unicodedata.normalize("NFKC", ch), n)
        if 0xFF10 <= code <= 0xFF19 or 0xFF21 <= code <= 0xFF3A or 0xFF41 <= code <= 0xFF5A:
            return chr(code - 0xFEE0)
        if ch == "\ufffd" or (unicodedata.category(ch) == "Cc" and ch not in "\n\f\t"):
            return ""
        return ch

    table = {c: one(c) for c in set(text)}
    text = "".join(table[c] for c in text)
    return SPACED.sub("", unicodedata.normalize("NFC", text))


def is_stamp(line):
    if re.fullmatch(r"[N\W]*[工IＩ1l][工IＩ1l][\W一]*", line):
        return True
    letters = re.sub(r"[^a-z]", "", line.lower())
    if len(letters) < 10 or len(re.findall(rf"[{HAN}]", line)) > 6:
        return False
    return any(
        letters in s
        or (0.6 < len(letters) / len(s) < 1.6 and difflib.SequenceMatcher(None, letters, s).ratio() > 0.72)
        for s in STAMPS
    )


def join_single_characters(lines):
    """縦書きの頁は一字一行で出てくるので、文の形につなぐ。"""
    out, run = [], ""
    for line in lines:
        if len(line) <= 2 and not line.isascii():
            run += line
            if len(run) >= 60 or (len(run) >= 24 and line[-1] in "。」』"):
                out.append(run)
                run = ""
            continue
        if run:
            out.append(run)
            run = ""
        out.append(line)
    if run:
        out.append(run)
    return out


def join_hyphens(lines):
    out = []
    for line in lines:
        if out and re.search(r"[a-zāīūṛṃṇṭḍśṣñṅḥ]{2}-$", out[-1]) and re.match(r"[a-zāīūṛṃṇṭḍśṣñṅḥ]", line):
            head, _, rest = line.partition(" ")
            out[-1] = out[-1][:-1] + head
            line = rest
        if line:
            out.append(line)
    return out


def pages_of(text, title, author, journal):
    """頁ごとの行。柱（題名・著者・誌名）とノンブルは、頁をまたぐ文を切るので除く。"""
    title, author, journal = (LETTERS.sub("", h) for h in (title, author, journal))
    alike = lambda a, b: difflib.SequenceMatcher(None, a, b).ratio() > 0.66

    def is_head(line):
        t = re.sub(r"^\d+|\d+$", "", LETTERS.sub("", line))
        if not t or len(t) > 45:
            return not t
        if len(journal) >= 4 and (alike(t[: len(journal)], journal) and len(t) < len(journal) + 16):
            return True
        if author and t != author and t.endswith(author):
            t = t[: -len(author)]
        return alike(t, author) or (len(t) >= 4 and t in title) or alike(t, title)

    pages = []
    for number, page in enumerate(text.split("\f")):
        lines = [l.strip() for l in page.split("\n")]
        lines = [l for l in lines if l and not is_stamp(l)]
        lines = join_single_characters(lines)
        for edge in (0, -1):
            for _ in range(3):
                if lines and (PAGE_NUMBER.fullmatch(lines[edge]) or (number and is_head(lines[edge]))):
                    lines.pop(edge)
        pages.append(join_hyphens(lines))
    while pages and not pages[-1]:
        pages.pop()
    return pages


def page_numbers(row, count):
    """PDF の各頁に当たる、印刷された頁。数が合わなければ、分からないものとして `None`。"""
    ends = [re.fullmatch(r"[-_]?([A-Z]?)(\d+)-?(?:,(\d+))?", row[k].strip()) for k in ("start_page", "end_page")]
    if not all(ends) or ends[0][1] != ends[1][1]:
        return None
    start, end = (int(m[2]) for m in ends)
    # 「239-242,1207」のように、離れた頁の英文要旨が末尾に付くことがある。
    apart = [ends[1][3]] if ends[1][3] else []
    if abs(end - start) + 1 + len(apart) != count:
        return None
    step = 1 if end >= start else -1
    return [f"{ends[0][1]}{n}" for n in range(start, end + step, step)] + apart


class Fluency:
    """字の並びの自然さ。PDF に埋め込まれた本文と OCR の、どちらが読めるかを比べる。"""

    def __init__(self, texts):
        self.one, self.two = collections.Counter(), collections.Counter()
        for t in texts:
            t = LETTERS.sub("", t)
            self.one.update(t)
            self.two.update(zip(t, t[1:]))
        self.total = sum(self.one.values()) or 1

    def score(self, text):
        t = LETTERS.sub("", text)[:12000]
        if len(t) < 200:
            return -99.0
        one, two = self.one, self.two
        likely = (
            0.8 * two.get((a, b), 0) / (one.get(a, 0) or 1) + 0.19 * one.get(b, 0) / self.total + 5e-7
            for a, b in zip(t, t[1:])
        )
        return sum(map(math.log2, likely)) / len(t)


def clean(s):
    return re.sub(r"\s+", " ", re.sub(r"<[^>]+>", "", normalize(s or ""))).strip()


def pdf_text(path):
    r = subprocess.run(["pdftotext", "-raw", "-enc", "UTF-8", path, "-"], capture_output=True)
    return r.stdout.decode("utf-8", errors="replace") if r.returncode == 0 else ""


def header(row):
    title, english, author = clean(row["title_ja"]), clean(row["title_en"]), clean(row["author"])
    title = title or english
    journal = clean(row["journal_ja"] or row["journal_name"] or row["journal_en"])
    volume, number = row["vol"].strip(), row["num"].strip()
    issue = volume + (f"({number})" if number not in ("", "0", volume) else "")
    pages = "-".join(p.strip("-_ ") for p in dict.fromkeys((row["start_page"], row["end_page"])) if p.strip("-_ "))
    cite = f"{author}「{title}」『{journal}』{issue}、{row['pubyear']}年"
    lines = [f"# {title}"]
    if english and english != title:
        lines.append(english)
    lines += [f"author: {author}", f"citation: {cite}"]
    if pages:
        lines.append(f"pages: {pages}")
    if row["doi"]:
        lines.append(f"doi: https://doi.org/{row['doi']}")
    return "\n".join(lines) + "\n\n", (title, author, journal)


FLUENCY = None
# これより低いのは、字の対応表が壊れた PDF や、段の混ざった読み取り。検索の邪魔になるので入れない。
READABLE = -9.7


def convert(job):
    row, pdf, out = job
    head, heads = header(row)
    body, state, score = "[本文は手元に無い。上の DOI から読める]\n", "no-pdf", None
    if pdf:
        text = normalize(pdf_text(pdf))
        score = FLUENCY.score(text)
        beside = os.path.splitext(pdf)[0] + ".txt"
        if os.path.exists(beside):
            with open(beside, encoding="utf-8", errors="replace") as f:
                other = normalize(f.read())
            # 頁の変わり目が分かるほうを、少しの差では手放さない。
            if (better := FLUENCY.score(other)) > score + 0.25:
                text, score = other, better
        body, state = "[手元の PDF から本文を読み取れない。上の DOI から読める]\n", "unreadable"
        if score > READABLE:
            pages = pages_of(text, *heads)
            numbers = page_numbers(row, len(text.rstrip("\f\n ").split("\f"))) or [None] * len(pages)
            body, state = "", "text" if any(numbers) else "text-without-pages"
            for lines, number in zip(pages, numbers):
                if number is not None:
                    body += f"[p.{number}]\n"
                body += "\n".join(lines) + "\n"
    out.parent.mkdir(parents=True, exist_ok=True)
    part = out.with_suffix(".part")
    part.write_text(head + body, encoding="utf-8")
    part.replace(out)
    return f"{out.parent.name}/{out.stem}", state, score, pdf or ""


def init(fluency):
    global FLUENCY
    FLUENCY = fluency


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--archive", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--jobs", type=int, default=max(1, (os.cpu_count() or 4) - 4))
    p.add_argument("--limit", type=int, default=0, help="試しに、この編数ごとに一編だけ作る")
    p.add_argument("--force", action="store_true")
    a = p.parse_args()
    with open(a.archive / "jstage_articles.csv", encoding="utf-8", newline="") as f:
        rows = [r for r in csv.DictReader(f) if r["article_id"] and r["journal_code"]]
    jobs, used = [], set()
    for row in rows:
        if FRONT_MATTER.fullmatch(clean(row["title_ja"] or row["title_en"])):
            continue
        name = re.sub(r"[^\w.\-]", "_", row["article_id"])
        while (row["journal_code"], name) in used:
            name += "x"
        used.add((row["journal_code"], name))
        out = a.out / row["journal_code"] / f"{name}.txt"
        pdf = a.archive / row["pdf_path"] if row["pdf_path"] else None
        pdf = str(pdf) if pdf and pdf.is_file() else None
        jobs.append((row, pdf, out))
    if a.limit:
        jobs = jobs[:: a.limit]
    if not a.force:
        fresh = lambda j: j[2].exists() and (not j[1] or j[2].stat().st_mtime > os.path.getmtime(j[1]))
        jobs = [j for j in jobs if not fresh(j)]
    if not jobs:
        print("nothing to do")
        return
    recent = [r for r in rows if r["journal_code"] == "ibk" and r["pdf_path"] and int(r["pubyear"] or 0) >= 2006]
    with ProcessPoolExecutor(a.jobs) as pool:
        sample = [str(a.archive / r["pdf_path"]) for r in recent[:: max(1, len(recent) // 600)]]
        fluency = Fluency(map(normalize, pool.map(pdf_text, sample, chunksize=8)))
    # 手本が足りないと、読める論文まで「読み取れない」と書き換えてしまう。
    if fluency.total < 1_000_000:
        sys.exit("印度學佛教學研究（ibk、2006年以後）の PDF が足りず、本文の読みやすさを判定できない。何も書き換えていない。")
    done, report = collections.Counter(), []
    with ProcessPoolExecutor(a.jobs, initializer=init, initargs=(fluency,)) as pool:
        for i, line in enumerate(pool.map(convert, jobs, chunksize=16), 1):
            done[line[1]] += 1
            report.append("\t".join("" if v is None else str(v) for v in line))
            if i % 2000 == 0:
                print(f"{i}/{len(jobs)}", file=sys.stderr, flush=True)
    # 読み取れなかった論文を、あとで OCR にかけるための一覧。
    with open(a.out / "report.tsv", "w" if a.force else "a", encoding="utf-8") as f:
        f.writelines(line + "\n" for line in report)
    print(f"{len(jobs)} articles: " + ", ".join(f"{k} {v}" for k, v in done.most_common()))


if __name__ == "__main__":
    main()
