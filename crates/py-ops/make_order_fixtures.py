"""Writes tests/fixtures/order.json: what CPython 3.13 gives for `a < b` and `sorted(values)`
(src/order.rs). Run from the crate folder: `python make_order_fixtures.py`.

Values are JSON-shaped, in the bindings' encoding (NaN and infinities as `{"$num": ...}`, ints
beyond i64 as `{"$int": "..."}`), and every NaN is `json.decoder.NaN`, as json.loads gives it.
`lt` holds `[i, j, result]` for VALUES[i] < VALUES[j]: true/false, or for CPython's TypeError
"'<' not supported between instances of 'X' and 'Y'" the pair ["X", "Y"]. `sorted`
holds lists of indexes into VALUES with what `sorted()` of those values gives: the sorted indexes
(only when no NaN is involved, as Python's order around NaN depends on its merge steps), "ok"
(NaN), or the error class plus, when exactly two types are involved, the two type names in
alphabetical order (which pair the message names depends on the order Python compares them in).
"""
import json
import pathlib
import random
from json.decoder import NaN

INF = float("inf")
SCALARS = [None, True, False, 0, 1, -1, 1.0, -0.0, 0.5, 1.5, -2.5, 2**53, 2**53 + 1, float(2**53), 2**63 - 1,
           2**63, -(2**63), 2**70, -(2**70), 10**30 + 0.0, 10**30, 1e300, INF, -INF, NaN, "", "a", "ab", "b",
           "B", "Я", "\U0001F600", "￿", "1", "10", "9"]
LISTS = [[], [1], [1, "a"], [1, "b"], ["a"], [NaN], [1.0, None], [None], [None, 1], [[1], 2], [[1], "x"], [{}],
         [{"a": 1}], [True, 2**70]]
VALUES = SCALARS + LISTS + [{}, {"a": 1}]


def enc(value):
    if isinstance(value, float) and (value != value or value in (INF, -INF)):
        return {"$num": "NaN" if value != value else ("Infinity" if value > 0 else "-Infinity")}
    if isinstance(value, float) and value == 0 and str(value).startswith("-"):
        return {"$num": "-0"}
    if isinstance(value, int) and not isinstance(value, bool) and abs(value) >= 2**63 - 1:
        return {"$int": str(value)}
    if isinstance(value, list):
        return [enc(v) for v in value]
    if isinstance(value, dict):
        return {k: enc(v) for k, v in value.items()}
    return value


def outcome(fn):
    try:
        return fn()
    except TypeError as e:
        prefix, quote = "'<' not supported between instances of '", "' and '"
        text = str(e)
        assert text.startswith(prefix) and text.endswith("'"), text
        return text[len(prefix):-1].split(quote)


lt = [[i, j, outcome(lambda: a < b)] for i, a in enumerate(VALUES) for j, b in enumerate(VALUES)]


def has_nan(value):
    return (isinstance(value, float) and value != value) or (isinstance(value, list) and any(map(has_nan, value)))


rng = random.Random(20261123)
scalar_ids = list(range(len(SCALARS)))
pools = [scalar_ids, [i for i in scalar_ids if isinstance(SCALARS[i], str)],
         [i for i in scalar_ids if not isinstance(SCALARS[i], (str, type(None)))],
         [i for i in scalar_ids if isinstance(SCALARS[i], (int, float)) and SCALARS[i] == SCALARS[i]],
         list(range(len(SCALARS), len(SCALARS) + len(LISTS)))]
sorts = []
for n in range(300):
    pool = pools[n % len(pools)]
    ids = [rng.choice(pool) for _ in range(rng.randrange(0, 16))]
    if n % 7 == 0:  # a set's distinct items, as the units sort them
        ids = list(dict.fromkeys(ids))
    values = [VALUES[i] for i in ids]
    try:
        order = sorted(range(len(ids)), key=lambda k: values[k])
        result = "ok" if any(map(has_nan, values)) else [ids[k] for k in order]
    except TypeError:
        names = sorted({type(v).__name__ for v in values})
        result = {"error": "TypeError", "types": names if len(names) == 2 else None}
    sorts.append([ids, result])
# Thirty mixed keys, shuffled: the shape that made a comparator without a total order panic.
for n in range(40):
    ids = [SCALARS.index("a"), SCALARS.index("b"), SCALARS.index("1"), 3, 4, 5] * 5
    rng.shuffle(ids)
    values = [VALUES[i] for i in ids]
    try:
        sorted(values)
        result = "ok"
    except TypeError:
        result = {"error": "TypeError", "types": sorted({type(v).__name__ for v in values})}
    sorts.append([ids, result])

out = pathlib.Path(__file__).with_name("tests") / "fixtures" / "order.json"
text = json.dumps({"values": enc(VALUES), "lt": lt, "sorted": sorts}, ensure_ascii=True)
out.write_text(text, encoding="ascii", newline="\n")
print(len(VALUES), "values,", len(lt), "comparisons,", len(sorts), "sorts")
