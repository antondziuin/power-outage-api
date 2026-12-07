"""Write src/port/api/sql.rs: the schema statements and the feed's column list of
app/integration_db.py, copied byte for byte (the CREATE texts reach sqlite_master).

Reads the module's source with `ast`; nothing of app/ is imported. Run from the crate:

    python make_sql.py
"""
import ast
import os

HERE = os.path.dirname(os.path.abspath(__file__))
SOURCE = os.path.join(HERE, "..", "..", "app", "integration_db.py")
TARGET = os.path.join(HERE, "src", "port", "api", "sql.rs")
BACKSLASH = chr(92)
NAMES = {"_SCHEMA": "SCHEMA", "_FEED_SCHEMA": "FEED_SCHEMA", "_FEED_COLUMNS": "FEED_COLUMNS"}


def literal(text):
    out = []
    for char in text:
        if char == BACKSLASH:
            out.append(BACKSLASH * 2)
        elif char == '"':
            out.append(BACKSLASH + '"')
        elif char == "\n":
            out.append(BACKSLASH + "n")
        else:
            out.append(char)
    return '"' + "".join(out) + '"'


def main():
    with open(SOURCE, encoding="utf-8") as handle:
        tree = ast.parse(handle.read())
    found = {}
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            name = node.targets[0].id
            if name in NAMES:
                found[name] = ast.literal_eval(node.value)
    if set(found) != set(NAMES):
        raise SystemExit(f"missing constants: {sorted(set(NAMES) - set(found))}")
    lines = [
        "//! The schema statements and the feed's column list of `app/integration_db.py`, copied byte",
        "//! for byte by `make_sql.py` (the CREATE texts reach `sqlite_master`). Do not edit.",
        "",
    ]
    for name, rust in NAMES.items():
        value = found[name]
        if isinstance(value, tuple):
            lines.append(f"pub const {rust}: [&str; {len(value)}] = [")
            for item in value:
                lines.append(f"    {literal(item)},")
            lines.append("];")
        else:
            lines.append(f"pub const {rust}: &str = {literal(value)};")
    text = "\n".join(lines) + "\n"
    with open(TARGET, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(text)


if __name__ == "__main__":
    main()
