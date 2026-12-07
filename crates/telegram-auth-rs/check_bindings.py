"""Checks the built Python module on what the recorded cases cannot carry: a real Python str
holding a lone surrogate as validate_init_data's init_data (README.md, "Lone surrogates").

The recorder's Python driver hands the record codec {"$utf16": [...]} to the module as a dict, so
`rust-anything diff` never passes the bindings such a str; this script does, and compares the
exception class and message with app.telegram_auth. Run from the repository root after
`rust-anything build rust/telegram-auth-rs`:

    python rust/telegram-auth-rs/check_bindings.py
"""
import pathlib
import sys

CRATE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(CRATE.parents[1]), str(CRATE / "python")]

from app import telegram_auth as original  # noqa: E402
import telegram_auth_rs as port  # noqa: E402

TOKEN = "123456:test-bot-secret"
HIGH, LOW = chr(0xD800), chr(0xDC00)
CASES = [
    ("a=" + HIGH, TOKEN), (HIGH, TOKEN), ("a=1&b=" + LOW + "x", TOKEN), (HIGH + LOW, TOKEN),
    ("a=" + "b" * 9000 + HIGH, TOKEN), ("a=%GG" + HIGH, TOKEN), ("a=" + HIGH, ""), ("a=" + HIGH, None),
    ("a=" + HIGH, [TOKEN, "222222:staging"]), ("a=" + HIGH, (" ;, ",)),
]


def outcome(module, init_data, bot_token):
    try:
        return "ok", module.validate_init_data(init_data, bot_token, now=1792000000)
    except Exception as e:  # noqa: BLE001
        return type(e).__name__, str(e)


failed = 0
for init_data, bot_token in CASES:
    want, got = outcome(original, init_data, bot_token), outcome(port, init_data, bot_token)
    if want != got:
        failed += 1
        print("MISMATCH", ascii(init_data[:40]), ascii(bot_token), ascii(want), ascii(got))
print(f"{len(CASES) - failed}/{len(CASES)} lone-surrogate init_data cases match")
sys.exit(1 if failed else 0)
