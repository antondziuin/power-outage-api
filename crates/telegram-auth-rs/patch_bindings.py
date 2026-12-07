"""Makes the generated binding of validate_init_data convert init_data with port::InitData.

Run after every `rust-anything refresh` and `python rust/harness/patch_unit_bindings.py` of this
crate, then `cargo fmt` (README.md, "Lone surrogates"):

    python rust/telegram-auth-rs/patch_bindings.py

`refresh` converts a parameter of a type it does not know with `crate::pyconv::arg`, which goes
through `pyconv::from_py`. That fails with UnicodeEncodeError on a Python str holding a lone
surrogate (a Rust String cannot hold one), before port.rs is reached. The original refuses such
an init_data as TelegramAuthError("Некоректні дані Telegram") (app/telegram_auth.py:84-87), so
the binding must hand the value to port::InitData's FromPy, which turns that str into
InitData::Unencodable. Without this patch the crate does not compile (InitData is not
Deserialize), so a forgotten run cannot pass unnoticed. Idempotent.
"""
import pathlib
import sys

LIB = pathlib.Path(__file__).resolve().parent / "src" / "lib.rs"
GENERATED = "let init_data = crate::pyconv::arg(&init_data)?;"
PATCHED = "let init_data: crate::port::InitData = crate::pyconv::FromPy::from_py(&init_data)?;"

text = LIB.read_text(encoding="utf-8")
if PATCHED in text:
    print(f"{LIB}: already patched")
    sys.exit(0)
if text.count(GENERATED) != 1:
    sys.exit(f"{LIB}: the generated init_data conversion was not found; update patch_bindings.py")
patched = text.replace(GENERATED, PATCHED + " // patch_bindings.py")
LIB.write_text(patched, encoding="utf-8", newline="\n")
print(f"{LIB}: init_data converted with port::InitData")
