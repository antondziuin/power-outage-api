"""Writes tests/fixtures/numbers.json: CPython's json.loads with parse_int=str, parse_float=str
and a parse_constant that raises ValueError, as app/bot_api.py's telegram_compat calls it.

Run from the crate folder with the CPython the recordings use: `python make_number_fixtures.py`.
json.loads is called from plain Python code, as the recorder and the app call the units. Each
nested case is `"[" * n + mid + "]" * n`; the result is "ok: <canonical json>" or
"Class: message".
"""
import json

BACKSLASH = chr(92)


def invalid_constant(value):
    raise ValueError("Not a JSON number")


def outcome(text):
    try:
        value = json.loads(text, parse_int=str, parse_float=str, parse_constant=invalid_constant)
        return "ok: " + json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    except (ValueError, RecursionError) as exc:
        return f"{type(exc).__name__}: {exc}"


MIDS = {
    "int": "1", "negative_zero": "-0", "float": "1.50", "exponent": "1E+05", "big_int": "1" * 5000,
    "nan": "NaN", "infinity": "Infinity", "negative_infinity": "-Infinity", "empty": "",
    "bad_value": "x", "object": '{"a":2.0}', "constant_in_object": '{"a":NaN}',
}
cases = []
for name, mid in MIDS.items():
    for n in range(2990, 3001):
        text = "[" * n + mid + "]" * n
        result = outcome(text)
        # Long successful results are only checked for success.
        cases.append({"mid": name, "n": n, "result": result if not result.startswith("ok") else "ok"})
TEXTS = [
    "1", "-0", "0.0", "1.00", "-1.5e-3", "1e400", "1" * 4301, "-" + "1" * 5000, "2.", "1e", "01", "-",
    "NaN", "Infinity", "-Infinity", "[1, NaN]", '{"a": -Infinity}', "nan", "-NaN",
    '{"result": true, "data": {"1": {"type": 1.00}}}', '{"type": [1, 2.5, true, null, "x"]}',
    '{"a": 1, "a": 2}', "[1,]", '"' + BACKSLASH + 'u0041"', chr(0xFEFF) + "1", "[1 2]", "true", "null",
]
messages = [{"text": text, "result": outcome(text)} for text in TEXTS]
with open("tests/fixtures/numbers.json", "w", encoding="utf-8", newline="\n") as out:
    json.dump({"mids": MIDS, "cases": cases, "messages": messages}, out, ensure_ascii=False, indent=0)
print(len(cases), "cases,", len(messages), "messages")
