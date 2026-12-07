"""Writes src/port/api/original.rs: the SQL texts of app/grouped_integration_api.py, copied from the
source through `ast` (each found by a unique prefix; the f-string's `{predicate}` splits the address
query into a head and a tail). Run from the crate folder: `python make_sql.py`. Reads app/ only;
imports nothing of it."""
import ast
from pathlib import Path

CRATE = Path(__file__).resolve().parent
SOURCE = CRATE.parent.parent / "app" / "grouped_integration_api.py"
OUT = CRATE / "src" / "port" / "api" / "original.rs"
NAMES = {
    "FEED_META": "SELECT name,value FROM integration_meta",
    "BOUNDARY": "SELECT cursor FROM integration_events\n        WHERE source_id=? AND cursor>? AND cursor<=? ORDER BY cursor LIMIT 1",
    "ADDRESS_EVENTS": "SELECT cursor,event_id,address_id,kind",
    "LATEST_SNAPSHOT": "SELECT id FROM snapshots WHERE source_id=?",
    "PREDICATE": "AND (a.settlement, a.street, a.building)",
}


def strings(tree):
    found = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            found.append((node.lineno, node.col_offset, node.value))
        if isinstance(node, ast.JoinedStr):
            parts = []
            for value in node.values:
                if isinstance(value, ast.Constant):
                    parts.append(value.value)
                else:
                    parts.append(None)
            found.append((node.lineno, node.col_offset, parts))
    return sorted(found, key=lambda item: (item[0], item[1]))


def rust(text):
    out = []
    for char in text:
        if char == "\\":
            out.append("\\\\")
        elif char == '"':
            out.append('\\"')
        elif char == "\n":
            out.append("\\n")
        else:
            out.append(char)
    return '"' + "".join(out) + '"'


def main():
    tree = ast.parse(SOURCE.read_text(encoding="utf-8"))
    found = strings(tree)
    lines = ["//! The SQL texts of app/grouped_integration_api.py, written by make_sql.py (do not edit).", ""]
    for name, prefix in NAMES.items():
        matches = [value for _, _, value in found if isinstance(value, str) and value.startswith(prefix)]
        if len(matches) != 1:
            raise SystemExit(f"{name}: {len(matches)} matches for {prefix!r}")
        lines.append(f"pub const {name}: &str = {rust(matches[0])};")
    joined = [value for _, _, value in found if isinstance(value, list)
              and isinstance(value[0], str) and value[0].startswith("SELECT a.address_id")]
    if len(joined) != 1 or len(joined[0]) != 3 or joined[0][1] is not None:
        raise SystemExit("the address query: not one f-string with one field")
    lines.append(f"pub const ADDRESSES_HEAD: &str = {rust(joined[0][0])};")
    lines.append(f"pub const ADDRESSES_TAIL: &str = {rust(joined[0][2])};")
    OUT.write_bytes(("\n".join(lines) + "\n").encode("utf-8"))
    print(f"{len(NAMES) + 2} texts -> {OUT}")


if __name__ == "__main__":
    main()
