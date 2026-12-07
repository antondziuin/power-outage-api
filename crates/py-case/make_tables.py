"""Writes tables/*.txt from this CPython (3.13, Unicode 15.1), read by src/lib.rs with include_str!.

Run from the crate folder: `python make_tables.py`.

* casefold.txt: every code point whose str.casefold() differs from itself.
* lower.txt: every code point whose str.lower() differs from itself (U+03A3, the capital sigma,
  is decided by its context in src/lib.rs).

Each line is `<hex code point>\t<hex code points of the value, space separated>`.
"""
import pathlib
import sys

assert sys.version_info[:2] == (3, 13), sys.version
out = pathlib.Path(__file__).with_name("tables")
out.mkdir(exist_ok=True)


def hexes(text):
    return " ".join(f"{ord(c):X}" for c in text)


def write(name, rows):
    text = "".join(f"{key}\t{value}\n" for key, value in rows)
    (out / name).write_text(text, encoding="ascii", newline="\n")
    print(name, len(rows))


chars = [chr(i) for i in range(0x110000) if not 0xD800 <= i <= 0xDFFF]
write("casefold.txt", [(f"{ord(c):X}", hexes(c.casefold())) for c in chars if c.casefold() != c])
write("lower.txt", [(f"{ord(c):X}", hexes(c.lower())) for c in chars if c.lower() != c])
