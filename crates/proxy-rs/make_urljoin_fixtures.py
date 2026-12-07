"""Writes tests/fixtures/urljoin.json for proxy-rs: urllib.parse.urljoin(base, url) of CPython
3.13 on hand-picked and random pairs. tests/urljoin.rs checks port::api::urljoin against it.

No app module is imported and nothing touches the network. Pairs for which urljoin raises
ValueError are left out: the port's urljoin does not check what urlsplit refuses (callers run
py_net::urlsplit::urlsplit for that).

Run from the repository root: python rust/proxy-rs/make_urljoin_fixtures.py
"""
import json
import random
import sys
from pathlib import Path
from urllib.parse import urljoin

assert sys.version_info[:2] == (3, 13), sys.version
HERE = Path(__file__).resolve().parent
TAB, LF, CR, NUL, US = chr(9), chr(10), chr(13), chr(0), chr(31)

BASES = ["https://hoe.com.ua/", "https://hoe.com.ua/page/pogodinni-vidkljuchennja", "https://dtek.test/a/b;p?x=1",
         "https://dtek.test/a/b/c", "http://h/a/b;p/c;q?y#f", "HTTPS://Host.test/a", "", "/rel/path", "a/b",
         "ftp://f.test/x/", "mailto:a@b", "gopher://g/1/2", "svn+ssh://s/x;y", "tel:123;ext=1", " " + TAB + "https://x/a"]
URLS = ["/Content/a.xlsx", "/Content/a" + LF + ".xlsx", "/Content/a" + TAB + ".xlsx", "/Content/a" + CR + ".xlsx",
        TAB + "/Content/a.xlsx", LF + "/Content/a.xlsx", " /Content/a.xlsx", NUL + US + " /x", "HTTPS://hoe.com.ua/Content/a.xlsx",
        "Https://hoe.com.ua", ";?.xlsx", ".;[::ffff:1.2.3.4].xlsx", ";x", ";", "a;b/c;d", "../a;p?q", "./;", "..;",
        "?q=2", "#f", "", "//cdn.test/a", "//cdn.test", "g;x?y#s", "g", "./g", "g/", "/g", "?y", "g?y", "g#s",
        ".", "./", "..", "../", "../g", "../..", "../../", "../../g", "../../../g", "/./g", "/../g", "g.", ".g",
        "g..", "..g", "./../g", "./g/.", "g/./h", "g/../h", "g;x=1/./y", "g;x=1/../y", "http:g", "https:g",
        "https:", "https://", "ftp://other/x", "mailto:x", "1abc:x", "a+b:c", " https://x/", "h" + TAB + "ttps://x/y",
        "https" + LF + "://z/", "x:y", "//[::1]/a", "/a b", "a" + CR + LF + "b", "%41;%42", "/;a;b/;c"]
FRAGMENTS = ["/", "//", ";", "?", "#", ".", "..", "a", "B", "x;y", ":", "https:", "HTTP:", "ftp:", "[", "]", " ", TAB,
             LF, CR, NUL, "%2f", "@", "h.test", "g", "=", "&"]


def pair(base, url, out, seen):
    try:
        expected = urljoin(base, url)
    except ValueError:
        return
    if (base, url) not in seen:
        seen.add((base, url))
        out.append({"base": base, "url": url, "expected": expected})


def main():
    out, seen = [], set()
    for base in BASES:
        for url in URLS:
            pair(base, url, out, seen)
    rnd = random.Random(7)
    for _ in range(1500):
        base = rnd.choice(BASES[:6]) if rnd.random() < 0.6 else "".join(rnd.choice(FRAGMENTS) for _ in range(rnd.randint(1, 8)))
        url = "".join(rnd.choice(FRAGMENTS) for _ in range(rnd.randint(1, 8)))
        pair(base, url, out, seen)
    text = json.dumps(out, ensure_ascii=True, indent=0)
    (HERE / "tests" / "fixtures" / "urljoin.json").write_text(text + "\n", encoding="utf-8")
    print(len(out), "pairs")


if __name__ == "__main__":
    main()
