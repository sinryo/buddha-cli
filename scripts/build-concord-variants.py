#!/usr/bin/env python3
"""concord の異体字表（buddha-core/src/concord/variants.tsv）を作る。

入力:
  --cbeta  CBETA xml-p5 のルート。外字表の「normalized form」と、本文の字の頻度に使う。
  --icu    `字<TAB>字<TAB>TS|ST` の表。macOS の Hant-Hans / Hans-Hant 変換から作る。
左の字を右の字へ一方向に畳む。簡体字は、それ自体が漢籍でふつうに使われる字（云・里・后など）
なら畳まない。別の語が同じになってしまうため。
"""
import argparse
import collections
import glob
import json
import os
import re
from concurrent.futures import ProcessPoolExecutor

# 仏典で通用する書き換え。意味の違いより、同じ語の表記の揺れとして現れるもの。
EXTRA = """
花華 毗毘 荼茶 秘祕 着著 沉沈 惟唯 于於 坐座 徧遍 皈歸 閒間 恒恆 呪咒 刹剎 蹟跡 迹跡 无無 旡無
裡裏 脩修 鈎鉤 尔爾 儞爾 碍礙 歎嘆 灯燈 刼劫 彩綵 徃往 讃讚 啓啟 慾欲 鍼針 稜棱 舘館 猨猿 凈淨
囉羅 囉羅 嚩縛 嚕魯 唎利 哩里 嚧盧 嚂覽 𤙖吽 抳尼 儜寧 曩曩 惠慧 漫曼 寳寶 珎珍 恠怪 冝宜 㝹兔
畧略 峯峰 羣群 竝並 并並 甞嘗 甞嘗 槃盤 輭軟 蘓蘇 眤昵 牀床 穪稱 甎磚 隣鄰 裟裟 煑煮 皷鼓 祇祇
"""


def headers(path):
    raw = open(path, encoding="utf-8", errors="ignore").read()
    i = raw.find("<text")
    out = []
    for m in re.finditer(r"<char xml:id=\"[^\"]+\">(.*?)</char>", raw[:i], re.S):
        n = re.search(r"<localName>normalized form</localName>\s*<value>([^<]+)</value>", m[1])
        u = re.search(r"<mapping type=\"unicode\">U\+([0-9A-F]+)</mapping>", m[1])
        if n and u and len(n[1]) == 1 and chr(int(u[1], 16)) != n[1]:
            out.append((chr(int(u[1], 16)), n[1]))
    return out, collections.Counter(re.sub(r"<[^>]+>", "", raw[max(i, 0):]))


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--cbeta", required=True)
    ap.add_argument("--icu", required=True)
    ap.add_argument("--freq", help="字の頻度の JSON（あれば数え直さない）")
    ap.add_argument("--out", default="buddha-core/src/concord/variants.tsv")
    a = ap.parse_args()
    gaiji, freq = {}, collections.Counter()
    paths = sorted(glob.glob(os.path.join(a.cbeta, "*", "**", "*.xml"), recursive=True))
    with ProcessPoolExecutor() as ex:
        for pairs, counts in ex.map(headers, paths, chunksize=20):
            gaiji.update(pairs)
            if not a.freq:
                freq.update(counts)
    if a.freq:
        freq.update(json.load(open(a.freq)))
    out = {}
    simplified = collections.defaultdict(set)
    for line in open(a.icu, encoding="utf-8"):
        cols = line.rstrip("\n").split("\t")
        if len(cols) == 3:
            trad, simp = (cols[0], cols[1]) if cols[2] == "TS" else (cols[1], cols[0])
            simplified[simp].add(trad)
    for simp, trads in simplified.items():
        best = max(sorted(trads), key=lambda t: freq[t])
        if simp not in trads and freq[simp] < 300 and freq[simp] * 20 < freq[best] + 20:
            out[simp] = best
    out.update({u: n for u, n in gaiji.items() if freq[u] * 2 < freq[n]})
    for pair in EXTRA.split():
        if pair[0] != pair[1]:
            out[pair[0]] = pair[1]
    with open(a.out, "w", encoding="utf-8") as f:
        f.write("# scripts/build-concord-variants.py が作る。手で直さない。\n")
        for k in sorted(out):
            f.write(f"{k}\t{out[k]}\n")
    print(f"{len(out)} pairs -> {a.out}")


if __name__ == "__main__":
    main()
