"""Writes tables/*.txt from this CPython (3.13), read by src/lib.rs with include_str!.

Run from the crate folder: `python make_tables.py`.

* html5.txt: html.entities.html5, the named references html.unescape replaces.
* charrefs.txt: html._invalid_charrefs (numeric references html.unescape replaces) and, with an
  empty value, html._invalid_codepoints (numeric references it drops).

Each line is `<key>\t<hex code points of the value, space separated>`; charrefs keys are hex.
"""
import html
import pathlib
import sys
from html.entities import html5

assert sys.version_info[:2] == (3, 13), sys.version
out = pathlib.Path(__file__).with_name("tables")
out.mkdir(exist_ok=True)


def hexes(text):
    return " ".join(f"{ord(c):X}" for c in text)


def write(name, rows):
    text = "".join(f"{key}\t{value}\n" for key, value in rows)
    (out / name).write_text(text, encoding="ascii", newline="\n")
    print(name, len(rows))


write("html5.txt", [(name, hexes(value)) for name, value in sorted(html5.items())])
write("charrefs.txt", [(f"{n:X}", hexes(v)) for n, v in sorted(html._invalid_charrefs.items())]
      + [(f"{n:X}", "") for n in sorted(html._invalid_codepoints)])
