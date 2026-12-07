"""Write src/port/api/original.rs: the SQL texts and messages of app/service_auth.py, copied byte
for byte from its source (rust/notes/unit-playbook.md: messages in mixed scripts are copied by a
script, never retyped). Run from anywhere: python make_sql.py. It reads the source only; it
imports nothing from app/.
"""
import ast
import pathlib

HERE = pathlib.Path(__file__).resolve().parent
SOURCE = HERE.parents[1] / "app" / "service_auth.py"
# WindowLimiter and PRIVATE_HEADERS live in app/client_api.py.
LIMITER_SOURCE = HERE.parents[1] / "app" / "client_api.py"
OUT = HERE / "src" / "port" / "api" / "original.rs"

# Rust name -> the start of the original's string constant (each must match exactly one).
WANTED = [
    ("SCHEMA", "CREATE TABLE IF NOT EXISTS integration_clients"),
    ("BOT_ROWS", "SELECT id,allowed_sources FROM integration_clients\n"),
    ("INSERT", "INSERT INTO integration_clients\n"),
    ("NAME", "Назва інтеграції"),
    ("SCOPES_INVALID", "Оберіть унікальні дозволи"),
    ("SOURCES_INVALID", "Потрібен явний список"),
    ("WATCHES_INVALID", "Ліміт вулиць інтеграції"),
    ("PAGE_INVALID", "Некоректна сторінка інтеграцій"),
    ("NAME_TAKEN", "Інтеграція з такою назвою"),
    ("FIELDS_INVALID", "Некоректні поля інтеграції"),
    ("ENABLED_INVALID", "Стан інтеграції"),
    ("TOKEN_REQUIRED", "Потрібен службовий токен"),
    ("SCOPE_MISSING", "Інтеграція не має потрібного дозволу"),
]
LIMITER_WANTED = [("TOO_MANY", "Забагато запитів. Спробуйте трохи")]


def rust_str(text):
    out = []
    for char in text:
        if char == chr(92):
            out.append(chr(92) * 2)
        elif char == '"':
            out.append(chr(92) + '"')
        elif char == "\n":
            out.append(chr(92) + "n")
        elif ord(char) < 32:
            out.append(chr(92) + "u{%x}" % ord(char))
        else:
            out.append(char)
    return '"' + "".join(out) + '"'


def constants(path):
    tree = ast.parse(path.read_text(encoding="utf-8"))
    return {node.value for node in ast.walk(tree)
            if isinstance(node, ast.Constant) and isinstance(node.value, str)}


def main():
    lines = ["//! The SQL texts and messages of `app/service_auth.py` (and the limiter's of",
             "//! `app/client_api.py`), written by `make_sql.py` from the original's source (do not edit).", ""]
    for path, wanted in ((SOURCE, WANTED), (LIMITER_SOURCE, LIMITER_WANTED)):
        lines += entries(constants(path), wanted)
    content = "\n".join(lines) + "\n"
    OUT.write_text(content, encoding="utf-8", newline="\n")


def entries(texts, wanted):
    lines = []
    for name, start in wanted:
        found = sorted(text for text in texts if text.startswith(start))
        if len(found) != 1:
            raise SystemExit(f"{name}: {len(found)} constants start with {start!r}")
        lines.append("#[rustfmt::skip]")
        lines.append(f"pub const {name}: &str = {rust_str(found[0])};")
    return lines


if __name__ == "__main__":
    main()
