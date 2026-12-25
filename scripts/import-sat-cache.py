#!/usr/bin/env python3
"""これまでに引いた SAT の応答から、大正蔵56〜84巻（CBETA に無い日本撰述部）の本文を作る。

  scripts/import-sat-cache.py
  buddha index-rebuild --source cbeta

通信はしない。`~/.buddha/cache/sat` に残っている応答だけを読み、典籍ごとに
`~/.buddha/SAT/T/T59/T59n2216.xml` を作る。形は CBETA の XML に合わせてあり、buddha は
これを `cbeta` の続きとして扱う。SAT を引くたびに応答は増えるので、ときどき動かすと
収録が広がる。

題名は `~/.buddha/SAT/titles.tsv`（典籍番号、タブ、SAT の目次の題名）があればそれを使い、
無い典籍は巻名から作る。SAT は再配布を禁じているので、この一覧はリポジトリに入れない。

行ごとの番号が分からない巻は `<lb n="0002b~0011a"/>` のように、巻の範囲だけを記す。
"""

import argparse
import bisect
import collections
import json
import os
import re
from pathlib import Path
from xml.sax.saxutils import escape

LINE_ID = re.compile(r"T(\d{4}[A-Z]?)[_.]?\.?(\d\d)\.(\d{4}[a-c])(\d\d):")
DOC_ID = re.compile(r"(\d{4}[A-Za-z]?)_?[.,]+(\d\d)[.,]+(\d{4}[a-c])(\d\d)")
NUMERALS = "〇一二三四五六七八九十百廿卅"
COUNT = rf"(?:[{NUMERALS}]+|[上中下本末])"
FASCICLE = re.compile(
    rf"(?:\s*(?:第?{COUNT}卷(?:之.*|[幷并]序)?|(?:卷|第)?第?{COUNT}(?:[之幷并]{COUNT})*[本末]?(?:分|卷|[幷并]序)?|一帖|[幷并]序))+$"
)
WIDTH = 60


def text_of(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        return f.read()


def column(page):
    return int(page[:4]) * 3 + "abc".index(page[4])


def spell(n):
    return f"{n // 3:04d}{'abc'[n % 3]}"


def clean(line):
    """脚注の番号（算用数字）と、SAT の画面のボタンの文字を外す。本文の数は漢数字なので混ざらない。"""
    line = line.replace("次のページへ", "")
    if re.match(r"\s*No\.", line):
        return " ".join(line.split())
    line = re.sub(r"\s*\b\d{1,3}[a-z]?\b\s*|\d{1,3}\s*", "", line)
    return re.sub(r"[ \t]+", "", line).strip("\u3000")


def read_cache(root):
    """典籍ごとの、行番号つきの本文・巻の全文・番号の分からない本文。"""
    lined = collections.defaultdict(lambda: collections.defaultdict(dict))
    parts, loose = collections.defaultdict(dict), collections.defaultdict(list)
    for name in sorted(os.listdir(root)):
        text = text_of(root / name)
        if text.lstrip()[:1] == "{":
            try:
                found = json.loads(text)
            except ValueError:
                continue
            for d in (found.get("response") or found).get("docs", []):
                start, end = DOC_ID.match(d.get("startid", "")), DOC_ID.match(d.get("endid", ""))
                if start and end and d.get("body"):
                    key = (start[2], start[1].upper())
                    held = parts[key].get(d["startid"])
                    if not held or len(held["body"]) < len(d["body"]):
                        parts[key][d["startid"]] = d
            continue
        pieces = LINE_ID.split(text)
        if len(pieces) > 1:
            for number, volume, page, line, body in zip(*(pieces[i::5] for i in range(1, 6))):
                lined[volume, number][column(page)][int(line)] = clean(body.replace("\n", ""))
        elif number := re.search(r"No\.\s*(\d{4})\s*([A-Z]?)\b", text[:200]):
            loose[number[1] + number[2]].append(text)
    return lined, parts, loose


def han(text):
    """漢字だけの並び。行番号つきの本文と全文では、句読点・仮名・訓点の付き方が違う。"""
    return re.sub(r"[^\u3400-\u9fff\U00020000-\U0003ffff]", "", text)


def titles(fascicles, lines):
    """典籍の題名と著者。巻名から「卷上」「第一」を外した、いちばん多いもの。"""
    names, authors = collections.Counter(), collections.Counter()
    for d in fascicles:
        name = re.sub(r"^[a-zA-Z](?=\W|[^\x00-\x7f])", "", d["fascnm"]).split("\u3000")[0]
        name = re.sub(r"[\s\u200b]+", "", name)
        names[FASCICLE.sub("", name) or name] += 1
        authors["・".join(d.get("au") or d.get("tr") or [])] += 1
    if names:
        return names.most_common(1)[0][0], authors.most_common(1)[0][0]
    for i, line in enumerate(lines):
        if line.startswith("No."):
            rest = [l for l in lines[i + 1 : i + 8] if l]
            if rest:
                return FASCICLE.sub("", rest[0]) or rest[0], ""
    return "", ""


def official_titles(path):
    """SAT の目次の題名。典籍番号から引く。"""
    if not path.exists():
        return {}
    return dict(line.split("\t", 1) for line in text_of(path).splitlines() if "\t" in line)


def write(out, volume, number, lined, fascicles, loose, official):
    body, columns = [], sorted(lined)
    # 行番号つきの本文がほとんど（九割の字を）覆っている巻は、全文のほうは使わない。
    rest = []
    for d in sorted(fascicles, key=lambda d: d["startid"]):
        first, last = (column(DOC_ID.match(d[k])[3]) for k in ("startid", "endid"))
        whole = han(d["body"])
        here = columns[bisect.bisect_left(columns, first) : bisect.bisect_right(columns, last)]
        inside = [
            (c, i) for c in here for i, text in lined[c].items() if first < c < last or han(text) in whole
        ]
        if sum(len(han(lined[c][i])) for c, i in inside) >= 0.9 * len(whole):
            continue
        rest.append((first, last, d))
        # 全文に含まれる行は、二度書かない。両端の段には、前後の巻の行も入っている。
        for c, i in inside:
            del lined[c][i]
    blocks = [(c, c, None) for c in columns if lined[c]] + rest
    for first, last, d in sorted(blocks, key=lambda b: (b[0], b[2] is not None)):
        if d is None:
            body += [(f"{spell(first)}{i:02d}", text) for i, text in sorted(lined[first].items())]
        else:
            text = re.sub(r"\s+", "", d["body"])
            at = f"{spell(first)}~{spell(last)}"
            body += [(at, text[i : i + WIDTH]) for i in range(0, len(text), WIDTH)]
    if not blocks:
        body = [("", clean(l)) for text in loose for l in text.split("\n") if l.strip()]
    title, author = titles(fascicles, [text for _, text in body])
    title = official.get(number) or title or f"No. {number}"
    lines = "\n".join(
        (f'<lb n="{at}" ed="T"/>' if at else "") + escape(text) for at, text in body if text
    )
    path = out / "T" / f"T{volume}" / f"T{volume}n{number}.xml"
    path.parent.mkdir(parents=True, exist_ok=True)
    part = path.with_suffix(".part")
    part.write_text(
        f"""<?xml version="1.0" encoding="UTF-8"?>
<TEI xmlns="http://www.tei-c.org/ns/1.0" xml:id="T{volume}n{number}">
<teiHeader><fileDesc>
<titleStmt>
<title level="m" xml:lang="zh-Hant">{escape(title)}</title>
<author>{escape(f"日本 {author}".strip())}</author>
</titleStmt>
<sourceDesc><bibl>大正新脩大藏經</bibl><p>SAT大正新脩大藏經テキストデータベースの応答から作成</p></sourceDesc>
</fileDesc></teiHeader>
<text><body><p>
{lines}
</p></body></text>
</TEI>
""",
        encoding="utf-8",
    )
    part.replace(path)
    return sum(len(text) for _, text in body)


def main():
    home = Path(os.environ.get("BUDDHA_DIR") or Path.home() / ".buddha")
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--cache", type=Path, default=home / "cache/sat")
    p.add_argument("--out", type=Path, default=home / "SAT")
    a = p.parse_args()
    lined, parts, loose = read_cache(a.cache)
    japanese = lambda key: 56 <= int(key[0]) <= 84
    works = {k for k in [*lined, *parts] if japanese(k)}
    # 巻が分からない本文は、ほかに何も無い典籍だけに使う。巻は前後の番号から分かる。
    known = sorted((int(n[:4]), v) for v, n in works)
    numbers = {n for _, n in works}
    for number in loose:
        n = int(number[:4])
        if 2185 <= n <= 2731 and number not in numbers and known:
            i = bisect.bisect_left(known, (n, ""))
            around = {known[max(i - 1, 0)][1], known[min(i, len(known) - 1)][1]}
            if len(around) == 1:
                works.add((around.pop(), number))
    official = official_titles(a.out / "titles.tsv")
    total = sum(
        write(a.out, v, n, lined.get((v, n), {}), list(parts.get((v, n), {}).values()), loose.get(n, []), official)
        for v, n in sorted(works)
    )
    print(f"{len(works)} works, {total} characters -> {a.out}")


if __name__ == "__main__":
    main()
