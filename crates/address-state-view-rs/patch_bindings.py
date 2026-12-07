"""Gives the Python binding of freshness_metadata the original's keyword defaults.

Run after every `rust-anything refresh` and `python rust/harness/patch_unit_bindings.py` of this
crate (README.md, "Keyword defaults"):

    python rust/address-state-view-rs/patch_bindings.py

The generated pyo3 signature can only default the three keyword parameters to `None`, and pyo3
hands an explicit `None` to Rust as `None` too, so the port could not tell
`freshness_metadata(s, c, availability=None)` (the original keeps `None` as the availability)
from an omitted `availability` (the original's "available"). The package's wrapper below takes
the original's defaults (`is_stale=False, availability="available", maximum_age=600`) and always
passes all three on, so `None` reaching port::freshness_metadata is always a Python `None`. A
forgotten run makes every recorded call that omits a keyword differ in `diff`. Idempotent.
"""
import pathlib
import sys

INIT = pathlib.Path(__file__).resolve().parent / "python" / "address_state_view_rs" / "__init__.py"
GENERATED = "freshness_metadata = _native.freshness_metadata\n"
PATCHED = '''def freshness_metadata(state, last_checked_at, *, is_stale=False, availability="available",
                       maximum_age=600):
    """The original's keyword defaults; port::freshness_metadata gets every keyword (patch_bindings.py)."""
    return _native.freshness_metadata(state, last_checked_at, is_stale=is_stale,
                                      availability=availability, maximum_age=maximum_age)
'''

text = INIT.read_text(encoding="utf-8")
if PATCHED in text:
    print(f"{INIT}: already patched")
    sys.exit(0)
if text.count(GENERATED) != 1:
    sys.exit(f"{INIT}: the generated freshness_metadata binding was not found; update patch_bindings.py")
patched = text.replace(GENERATED, PATCHED)
INIT.write_text(patched, encoding="utf-8", newline="\n")
print(f"{INIT}: freshness_metadata takes the original's keyword defaults")
